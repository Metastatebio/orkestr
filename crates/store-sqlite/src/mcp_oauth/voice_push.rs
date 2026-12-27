//! What a voice device has not heard yet: late answers to its questions, and
//! what a chat answered to its note. An answer is a post of the voice chat;
//! `delivered_ms` says that the device got it or a push about it.
use super::{
    bridge_tools::{sent_state_on, ToolResult, FAILED, SEND_KEY},
    grant_row,
    voice::{keep, reachable, voice_of, VoiceKey, Who},
    voice_context::clean,
    GRANT_COLUMNS,
};
use crate::Store;
use sqlx::SqliteConnection;

/// How long a chat's answer to a note is waited for.
const NOTE_MS: i64 = 24 * 3_600_000;
/// An answer is young enough for a push, and old enough that no request of the
/// device is about to give it.
const PUSH_MS: std::ops::Range<i64> = 5_000..3_600_000;

/// The live voice keys whose chat is open.
async fn devices(conn: &mut SqliteConnection) -> ToolResult<Vec<VoiceKey>> {
    let rows = sqlx::query(&format!(
        "SELECT {GRANT_COLUMNS} FROM delegated_agent_grants g
          WHERE g.revoked_at_ms IS NULL AND EXISTS(SELECT 1 FROM mcp_oauth_tokens t
                 WHERE t.grant_id=g.grant_id AND t.status='active' AND t.resource LIKE '%/mcp/voice')"
    ))
    .fetch_all(&mut *conn)
    .await
    .map_err(|_| FAILED)?;
    let mut devices = Vec::new();
    for row in &rows {
        match voice_of(conn, grant_row(row)).await {
            Ok(voice) => devices.push(voice),
            Err(FAILED) => return Err(FAILED),
            Err(_) => (),
        }
    }
    Ok(devices)
}

/// The device's notes without a kept answer: input, chat and the chat's name.
async fn open_notes(
    conn: &mut SqliteConnection,
    voice: &VoiceKey,
    now_ms: i64,
) -> ToolResult<Vec<(String, String, String)>> {
    let prefix = format!("{SEND_KEY}{}:", voice.grant.agent_id);
    let since = jiff::Timestamp::from_millisecond(now_ms - NOTE_MS)
        .map(|at| format!("{at:.3}"))
        .map_err(|_| FAILED)?;
    // One step into the unique index of messages for each chat.
    let notes: Vec<(String, String)> = sqlx::query_as(
        "SELECT m.id,m.conversation_id FROM conversations c CROSS JOIN messages m
             ON m.owner_id=c.owner_id AND m.conversation_id=c.id
            AND m.request_key>=?2 AND m.request_key<?2||'~'
           JOIN events e ON e.message_id=m.id AND e.kind='message_accepted' AND e.occurred_at>?4
          WHERE c.owner_id=?1 AND NOT EXISTS(SELECT 1 FROM conversation_posts p
                WHERE p.owner_id=?1 AND p.conversation_id=?3 AND p.request_key='voice-a:note:'||m.id)",
    )
    .bind(&voice.grant.owner_id)
    .bind(prefix)
    .bind(&voice.conversation)
    .bind(since)
    .fetch_all(&mut *conn)
    .await
    .map_err(|_| FAILED)?;
    if notes.is_empty() {
        return Ok(Vec::new());
    }
    let chats = reachable(conn, &voice.grant.owner_id).await?;
    let named = |(id, chat): (String, String)| {
        let at = chats.iter().find(|c| c.conversation_id == chat)?;
        Some((id, chat, clean(&at.name, 80)))
    };
    Ok(notes.into_iter().filter_map(named).collect())
}

impl Store {
    /// Keeps what chats answered to notes as answers in the voice chats.
    pub async fn mcp_voice_replies(&self, now_ms: i64) -> ToolResult<()> {
        let mut found = Vec::new();
        {
            let mut tx = self.pool.begin().await.map_err(|_| FAILED)?;
            for voice in devices(&mut tx).await? {
                for (id, chat, name) in open_notes(&mut tx, &voice, now_ms).await? {
                    let (owner, agent) = (&voice.grant.owner_id, &voice.grant.agent_id);
                    let state = sent_state_on(&mut tx, owner, agent, &chat, &id).await?;
                    let text = match state["status"].as_str() {
                        Some("answered") => state["reply"]["text"].as_str().unwrap_or_default(),
                        Some("failed") => "The note was not finished.",
                        Some("completed_without_reply") => "The note is done.",
                        _ => continue,
                    };
                    let text = clean(text, 1500);
                    found.push((voice.clone(), id, format!("{name}: {text}")));
                }
            }
        }
        for (voice, id, text) in found {
            let begun = self.pool.begin_with("BEGIN IMMEDIATE").await;
            let mut tx = begun.map_err(|_| FAILED)?;
            // Disconnected or closed since it was read.
            let current = devices(&mut tx).await?;
            if current
                .iter()
                .any(|v| v.grant.grant_id == voice.grant.grant_id)
            {
                let key = format!("voice-a:note:{id}");
                keep(&mut tx, &voice, key, Who::Chat, &text, now_ms).await?;
                tx.commit().await.map_err(|_| FAILED)?;
            }
        }
        Ok(())
    }

    /// The grants of all live voice keys, and the answers to push: grant and
    /// answer id.
    pub async fn mcp_voice_unheard(
        &self,
        now_ms: i64,
    ) -> ToolResult<(Vec<String>, Vec<(String, String)>)> {
        let mut tx = self.pool.begin().await.map_err(|_| FAILED)?;
        let (mut grants, mut unheard) = (Vec::new(), Vec::new());
        for voice in devices(&mut tx).await? {
            let answers: Vec<String> = sqlx::query_scalar(
                "SELECT id FROM conversation_posts
                  WHERE owner_id=? AND conversation_id=? AND delivered_ms IS NULL
                    AND created_ms>? AND created_ms<=? AND request_key GLOB 'voice-a:*'
                  ORDER BY created_ms,rowid LIMIT 4",
            )
            .bind(&voice.grant.owner_id)
            .bind(&voice.conversation)
            .bind(now_ms - PUSH_MS.end)
            .bind(now_ms - PUSH_MS.start)
            .fetch_all(&mut *tx)
            .await
            .map_err(|_| FAILED)?;
            let grant = voice.grant.grant_id;
            unheard.extend(answers.into_iter().map(|id| (grant.clone(), id)));
            grants.push(grant);
        }
        Ok((grants, unheard))
    }

    /// The device got this answer, or a push about it.
    pub async fn mcp_voice_heard(&self, answer: &str, now_ms: i64) -> ToolResult<()> {
        sqlx::query(
            "UPDATE conversation_posts SET delivered_ms=?
              WHERE id=? AND delivered_ms IS NULL AND request_key GLOB 'voice-a:*'",
        )
        .bind(now_ms)
        .bind(answer)
        .execute(&self.pool)
        .await
        .map(drop)
        .map_err(|_| FAILED)
    }
}
