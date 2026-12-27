//! What a voice device has not heard yet: late answers to its questions, and
//! what a chat answered to its note. An answer is a post of the voice chat;
//! `delivered_ms` says that the device got it or a push about it. Only devices
//! with a push address are looked at.
use super::{
    bridge_tools::{sent_state_on, ToolResult, FAILED, SEND_KEY, THREAD_MISSING},
    grant_row,
    voice::{keep, open_chat, voice_of, VoiceKey, Who},
    voice_context::clean,
    GRANT_COLUMNS,
};
use crate::Store;
use sqlx::SqliteConnection;

/// How long a chat's answer to a note is waited for.
const NOTE_MS: i64 = 24 * 3_600_000;
/// Answers to notes that are kept in one pass.
const PASS: usize = 4;
/// An answer is young enough for a push, and old enough that no request of the
/// device is about to give it.
const PUSH_MS: std::ops::Range<i64> = 5_000..3_600_000;

/// The device of `grant`, if its key is live and its chat is open.
async fn device(conn: &mut SqliteConnection, grant: &str) -> ToolResult<Option<VoiceKey>> {
    let row = sqlx::query(&format!(
        "SELECT {GRANT_COLUMNS} FROM delegated_agent_grants g
          WHERE g.grant_id=? AND g.revoked_at_ms IS NULL AND EXISTS(SELECT 1 FROM mcp_oauth_tokens t
                 WHERE t.grant_id=g.grant_id AND t.status='active' AND t.resource LIKE '%/mcp/voice')"
    ))
    .bind(grant)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|_| FAILED)?;
    let Some(row) = row else {
        return Ok(None);
    };
    match voice_of(conn, grant_row(&row)).await {
        Ok(voice) => Ok(Some(voice)),
        Err(FAILED) => Err(FAILED),
        Err(_) => Ok(None),
    }
}

/// The device's notes without a kept answer: input and chat.
async fn open_notes(
    conn: &mut SqliteConnection,
    voice: &VoiceKey,
    now_ms: i64,
) -> ToolResult<Vec<(String, String)>> {
    let prefix = format!("{SEND_KEY}{}:", voice.grant.agent_id);
    let since = jiff::Timestamp::from_millisecond(now_ms - NOTE_MS)
        .map(|at| format!("{at:.3}"))
        .map_err(|_| FAILED)?;
    // One step into the unique index of messages for each chat.
    sqlx::query_as(
        "SELECT m.id,m.conversation_id FROM conversations c CROSS JOIN messages m
             ON m.owner_id=c.owner_id AND m.conversation_id=c.id
            AND m.request_key>=?2 AND m.request_key<?2||'~'
           JOIN events e ON e.message_id=m.id AND e.kind='message_accepted' AND e.occurred_at>?4
          WHERE c.owner_id=?1 AND NOT EXISTS(SELECT 1 FROM conversation_posts p
                WHERE p.owner_id=?1 AND p.conversation_id=?3 AND p.request_key='voice-a:note:'||m.id)
          ORDER BY e.occurred_at",
    )
    .bind(&voice.grant.owner_id)
    .bind(prefix)
    .bind(&voice.conversation)
    .bind(since)
    .fetch_all(&mut *conn)
    .await
    .map_err(|_| FAILED)
}

/// The answer to a note and when its run ended, once there is one.
async fn answer(
    conn: &mut SqliteConnection,
    voice: &VoiceKey,
    note: &str,
    chat: &str,
    now_ms: i64,
) -> ToolResult<Option<(String, i64)>> {
    let (owner, agent) = (&voice.grant.owner_id, &voice.grant.agent_id);
    let state = sent_state_on(conn, owner, agent, chat, note).await?;
    let text = match state["status"].as_str() {
        Some("answered") => state["reply"]["text"].as_str().unwrap_or_default(),
        Some("failed") => "The note was not finished.",
        Some("completed_without_reply") => "The note is done.",
        _ => return Ok(None),
    };
    let chat = match open_chat(conn, owner, chat).await {
        Err(THREAD_MISSING) => return Ok(None),
        chat => chat?,
    };
    let ended: Option<String> = sqlx::query_scalar(
        "SELECT max(e.occurred_at) FROM production_runs r
           JOIN production_observations o ON o.run_id=r.id JOIN events e ON e.id=o.event_id
          WHERE r.message_id=? AND r.role='deep'",
    )
    .bind(note)
    .fetch_one(conn)
    .await
    .map_err(|_| FAILED)?;
    let ended = ended.and_then(|at| at.parse::<jiff::Timestamp>().ok());
    let ended = ended.map_or(now_ms, |at| at.as_millisecond().min(now_ms));
    let text = format!("{}: {}", clean(&chat.name, 80), clean(text, 1500));
    Ok(Some((text, ended)))
}

impl Store {
    /// Keeps what chats answered to notes of these devices as answers in their
    /// voice chats, with the time of the answer itself.
    pub async fn mcp_voice_replies(&self, grants: &[String], now_ms: i64) -> ToolResult<()> {
        let mut found = Vec::new();
        {
            let mut tx = self.pool.begin().await.map_err(|_| FAILED)?;
            'pass: for grant in grants {
                let Some(voice) = device(&mut tx, grant).await? else {
                    continue;
                };
                for (note, chat) in open_notes(&mut tx, &voice, now_ms).await? {
                    let answer = answer(&mut tx, &voice, &note, &chat, now_ms).await?;
                    let Some((text, ended)) = answer else {
                        continue;
                    };
                    found.push((voice.clone(), format!("voice-a:note:{note}"), text, ended));
                    if found.len() == PASS {
                        break 'pass;
                    }
                }
            }
        }
        for (voice, key, text, ended) in found {
            let begun = self.pool.begin_with("BEGIN IMMEDIATE").await;
            let mut tx = begun.map_err(|_| FAILED)?;
            keep(&mut tx, &voice, key, Who::Chat, &text, ended).await?;
            tx.commit().await.map_err(|_| FAILED)?;
        }
        Ok(())
    }

    /// The answers of a device to push, oldest first; `None` if its key ended.
    pub async fn mcp_voice_unheard(
        &self,
        grant: &str,
        now_ms: i64,
    ) -> ToolResult<Option<Vec<String>>> {
        let mut tx = self.pool.begin().await.map_err(|_| FAILED)?;
        let Some(voice) = device(&mut tx, grant).await? else {
            return Ok(None);
        };
        sqlx::query_scalar(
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
        .map(Some)
        .map_err(|_| FAILED)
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
