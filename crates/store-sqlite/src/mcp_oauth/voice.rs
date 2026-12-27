//! Voice keys: the bearer of one phone or watch, and what is said with it.
//!
//! A key is an access token without an end date, for its own resource. It has
//! a voice chat of its own, where questions and answers are kept as posts, and
//! may read and leave notes in the owner's listed, unrestricted chats. The
//! owner ends it like any connection. Every call checks key and chat inside
//! its own transaction.
use super::{
    bridge_tools::{
        admit_on, send_key, send_room, unrestricted, SendError, ToolResult, FAILED, THREAD_MISSING,
    },
    listed_conversations_on, principal_on, random_secret, scopes_json, secret_hash, upsert_grant,
    BridgeConversation, FilePermission, Grant, Permission, NO_END_MS,
};
use crate::{
    conversation_posts::{insert_operator_or_coordinator_post, PostReceipt, VOICE_PREFIX},
    conversation_resources::ResourceError,
    db, Store,
};
use orkestr_v2_application::{Result, StoreError};
use orkestr_v2_contracts::{
    ConversationId, ConversationPostAuthor, ConversationPostRequest, OwnerId,
};
use sqlx::SqliteConnection;
use uuid::Uuid;

/// Live keys one owner can have.
const MAX_KEYS: i64 = 16;
/// Questions and notes of one key in an hour.
const QUESTIONS: i64 = 60;
const NOTES: i64 = 10;
/// The longest text of a note, short enough to be read out whole.
const NOTE_LENGTH: usize = 400;

/// A live key: its grant, its device and its own chat.
pub struct VoiceKey {
    pub(super) grant: Grant,
    pub conversation: String,
    device: String,
}

/// A question as it is stored.
pub struct Asked {
    pub id: String,
    /// The same question has the same key.
    pub key: String,
    pub created: bool,
}

pub fn question_key(request_id: &str) -> String {
    format!("{VOICE_PREFIX}q:{}", &secret_hash(request_id)[..32])
}

fn answer_key(question: &str) -> String {
    format!("{VOICE_PREFIX}a:{question}")
}

pub(super) async fn voice_on(
    conn: &mut SqliteConnection,
    key: &str,
    resource: &str,
    now_ms: i64,
) -> ToolResult<VoiceKey> {
    if !resource.ends_with("/mcp/voice") {
        return Err("bridge_grant_revoked");
    }
    let grant = principal_on(&mut *conn, key, resource, now_ms, now_ms)
        .await
        .map_err(|_| FAILED)?
        .ok_or("bridge_grant_revoked")?
        .grant;
    let conversation = match &grant.observe {
        Permission::Threads(ids) if ids.len() == 1 => ids[0].clone(),
        _ => return Err(THREAD_MISSING),
    };
    listed_conversations_on(&mut *conn, &grant.owner_id)
        .await
        .map_err(|_| FAILED)?
        .into_iter()
        .find(|chat| chat.conversation_id == conversation)
        .ok_or(THREAD_MISSING)?;
    unrestricted(conn, &conversation).await?;
    let device = grant.client_name.trim_end_matches(" voice key").to_owned();
    Ok(VoiceKey {
        grant,
        conversation,
        device,
    })
}

/// The listed, unrestricted chats of the owner, without the voice chat itself.
pub(super) async fn reachable(
    conn: &mut SqliteConnection,
    voice: &VoiceKey,
) -> ToolResult<Vec<BridgeConversation>> {
    let restricted: Vec<String> = sqlx::query_scalar(
        "SELECT conversation_id FROM restricted_threads WHERE owner_id=? AND enabled=1",
    )
    .bind(&voice.grant.owner_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(|_| FAILED)?;
    let mut chats = listed_conversations_on(conn, &voice.grant.owner_id)
        .await
        .map_err(|_| FAILED)?;
    chats.retain(|chat| {
        chat.conversation_id != voice.conversation && !restricted.contains(&chat.conversation_id)
    });
    Ok(chats)
}

/// The only reachable chat called `name`, first exactly, then in any case.
pub(super) async fn named(
    conn: &mut SqliteConnection,
    voice: &VoiceKey,
    name: &str,
) -> ToolResult<BridgeConversation> {
    let chats = reachable(conn, voice).await?;
    let small = name.trim().to_lowercase();
    for same in [
        (|chat: &str, name: &str, _: &str| chat == name) as fn(&str, &str, &str) -> bool,
        |chat, _, small| chat.to_lowercase() == small,
    ] {
        let mut found = chats
            .iter()
            .filter(|chat| same(chat.name.trim(), name.trim(), &small));
        match (found.next(), found.next()) {
            (Some(chat), None) => return Ok(chat.clone()),
            (Some(_), Some(_)) => return Err("several_chats_have_this_name"),
            _ => (),
        }
    }
    Err("no_chat_has_this_name")
}

/// Keeps one line of the voice chat. The app shows it as a post; nothing runs.
async fn keep(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    voice: &VoiceKey,
    key: String,
    model: Option<&str>,
    text: &str,
    now_ms: i64,
) -> ToolResult<PostReceipt> {
    let owner = OwnerId(Uuid::parse_str(&voice.grant.owner_id).map_err(|_| FAILED)?);
    let chat = ConversationId(Uuid::parse_str(&voice.conversation).map_err(|_| FAILED)?);
    let label = match model {
        Some(_) => "Voice assistant".to_owned(),
        None => format!("Spoken on {}", voice.device),
    };
    let post = ConversationPostRequest {
        request_key: key,
        author: ConversationPostAuthor::Operator,
        label: Some(label),
        provider: model.map(|_| "claude".into()),
        model: model.map(Into::into),
        text: text.into(),
        reasoning_effort: None,
        include_needs_you_footer: false,
        approval: None,
    };
    let post =
        crate::conversation_posts::normalized(&post).map_err(|_| "bridge_message_invalid")?;
    let kept = insert_operator_or_coordinator_post(tx, &owner, &chat, &post, now_ms)
        .await
        .map_err(|error| match error {
            ResourceError::Conflict("conversation_post_conflict") => "bridge_request_conflict",
            _ => FAILED,
        })?;
    // The device hears it; no adapter ever has to deliver it.
    sqlx::query(
        "UPDATE conversation_posts SET delivered_ms=created_ms WHERE id=? AND delivered_ms IS NULL",
    )
    .bind(kept.post.id.to_string())
    .execute(&mut **tx)
    .await
    .map_err(|_| FAILED)?;
    Ok(kept)
}

impl Store {
    /// The live key and its chat.
    pub async fn mcp_voice(&self, key: &str, resource: &str, now_ms: i64) -> ToolResult<VoiceKey> {
        let mut tx = self.pool.begin().await.map_err(|_| FAILED)?;
        voice_on(&mut tx, key, resource, now_ms).await
    }

    /// Keeps a question once. `room` says whether it can be worked on now.
    pub async fn mcp_voice_ask(
        &self,
        key: &str,
        resource: &str,
        request_id: &str,
        text: &str,
        room: bool,
        now_ms: i64,
    ) -> ToolResult<Asked> {
        let begun = self.pool.begin_with("BEGIN IMMEDIATE").await;
        let mut tx = begun.map_err(|_| FAILED)?;
        let voice = voice_on(&mut tx, key, resource, now_ms).await?;
        let text = text.trim();
        if !super::valid_bridge_id(request_id) || text.is_empty() || text.len() > 4000 {
            return Err("bridge_message_invalid");
        }
        let key = question_key(request_id);
        let kept = keep(&mut tx, &voice, key.clone(), None, text, now_ms).await?;
        if kept.created {
            if !room {
                return Err("busy");
            }
            let questions: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM conversation_posts
                  WHERE owner_id=? AND conversation_id=? AND created_ms>?
                    AND request_key GLOB 'voice-q:*'",
            )
            .bind(&voice.grant.owner_id)
            .bind(&voice.conversation)
            .bind(now_ms - 3_600_000)
            .fetch_one(&mut *tx)
            .await
            .map_err(|_| FAILED)?;
            if questions > QUESTIONS {
                return Err("too_many");
            }
        }
        tx.commit().await.map_err(|_| FAILED)?;
        Ok(Asked {
            id: kept.post.id.to_string(),
            key,
            created: kept.created,
        })
    }

    /// Keeps the answer to a question.
    pub async fn mcp_voice_answer(
        &self,
        key: &str,
        resource: &str,
        question: &str,
        model: &str,
        text: &str,
        now_ms: i64,
    ) -> ToolResult<()> {
        let begun = self.pool.begin_with("BEGIN IMMEDIATE").await;
        let mut tx = begun.map_err(|_| FAILED)?;
        let voice = voice_on(&mut tx, key, resource, now_ms).await?;
        let answer = answer_key(question);
        keep(&mut tx, &voice, answer, Some(model), text, now_ms).await?;
        tx.commit().await.map_err(|_| FAILED)
    }

    /// Puts a note into the chat called `name`, together with the answer that
    /// says so, or neither. `sentence` words that answer from the chat's name.
    #[allow(clippy::too_many_arguments)] // One closed request.
    pub async fn mcp_voice_note(
        &self,
        key: &str,
        resource: &str,
        question: &str,
        model: &str,
        (name, text): (&str, &str),
        sentence: impl FnOnce(&str) -> String,
        now_ms: i64,
    ) -> ToolResult<()> {
        let begun = self.pool.begin_with("BEGIN IMMEDIATE").await;
        let mut tx = begun.map_err(|_| FAILED)?;
        let voice = voice_on(&mut tx, key, resource, now_ms).await?;
        if text.is_empty()
            || text.chars().count() > NOTE_LENGTH
            || text.chars().any(char::is_control)
        {
            return Err("note_must_be_one_short_line");
        }
        let chat = named(&mut tx, &voice, name).await?;
        send_room(&mut tx, &voice.grant, &chat.conversation_id, now_ms, NOTES)
            .await
            .map_err(|error| match error {
                SendError::Code(code) => code,
                SendError::RateLimited { .. } => "note_limit_of_this_hour_reached",
            })?;
        let answer = sentence(&chat.name);
        let kept = keep(
            &mut tx,
            &voice,
            answer_key(question),
            Some(model),
            &answer,
            now_ms,
        );
        if !kept.await?.created {
            return Err(FAILED);
        }
        let conversation =
            ConversationId(Uuid::parse_str(&chat.conversation_id).map_err(|_| FAILED)?);
        let body = format!(
            "[Voice note from {}, passed on by the voice assistant, not typed by the owner. \
             It answers no request for approval.]\n> {text}",
            voice.device
        );
        // A colon is in no assistant's own request id.
        let id = send_key(&voice.grant.agent_id, &format!("note:{question}"), false);
        admit_on(
            &mut tx,
            &voice.grant,
            &chat.thread_id,
            &conversation,
            &id,
            body,
        )
        .await?;
        self.commit_inbox(tx, &conversation)
            .await
            .map_err(|_| FAILED)?;
        self.changes.wake_acceptance();
        self.changes.wake_window_intents();
        Ok(())
    }

    /// The key of a question of this device and its answer, if there is one.
    pub async fn mcp_voice_turn(
        &self,
        key: &str,
        resource: &str,
        question: &str,
        now_ms: i64,
    ) -> ToolResult<(String, Option<String>)> {
        let mut tx = self.pool.begin().await.map_err(|_| FAILED)?;
        let voice = voice_on(&mut tx, key, resource, now_ms).await?;
        sqlx::query_as(
            "SELECT q.request_key,a.text FROM conversation_posts q
               LEFT JOIN conversation_posts a ON a.owner_id=q.owner_id
                AND a.conversation_id=q.conversation_id AND a.request_key=?4
              WHERE q.owner_id=?1 AND q.conversation_id=?2 AND q.id=?3
                AND q.request_key GLOB 'voice-q:*'",
        )
        .bind(&voice.grant.owner_id)
        .bind(&voice.conversation)
        .bind(question)
        .bind(answer_key(question))
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| FAILED)?
        .ok_or("bridge_message_not_found")
    }

    /// Text and time of this device's newest answer.
    pub async fn mcp_voice_latest(
        &self,
        key: &str,
        resource: &str,
        now_ms: i64,
    ) -> ToolResult<Option<(String, i64)>> {
        let mut tx = self.pool.begin().await.map_err(|_| FAILED)?;
        let voice = voice_on(&mut tx, key, resource, now_ms).await?;
        sqlx::query_as(
            "SELECT text,created_ms FROM conversation_posts
              WHERE owner_id=? AND conversation_id=? AND request_key GLOB 'voice-a:*'
              ORDER BY created_ms DESC,rowid DESC LIMIT 1",
        )
        .bind(&voice.grant.owner_id)
        .bind(&voice.conversation)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| FAILED)
    }

    /// Create a key with its own voice chat and return it once. `Conflict` at
    /// [`MAX_KEYS`].
    pub async fn mcp_issue_voice_key(
        &self,
        owner_id: &str,
        device: &str,
        resource: &str,
        now_ms: i64,
    ) -> Result<String> {
        let device = device.trim();
        let plain = |c: char| c.is_control() || "[]<>".contains(c);
        if device.is_empty() || device.len() > 24 || device.contains(plain) {
            return Err(StoreError::Invalid);
        }
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let keys: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM delegated_agent_grants
              WHERE owner_id = ? AND revoked_at_ms IS NULL AND EXISTS (
                SELECT 1 FROM mcp_oauth_tokens t
                 WHERE t.grant_id = delegated_agent_grants.grant_id AND t.resource = ?)",
        )
        .bind(owner_id)
        .bind(resource)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        if keys >= MAX_KEYS {
            return Err(StoreError::Conflict);
        }
        let client = random_secret("voice")?;
        let chat = Uuid::new_v4().to_string();
        let name = format!("Voice {device}");
        sqlx::query("INSERT INTO conversations(id,owner_id,standalone) VALUES(?,?,1)")
            .bind(&chat)
            .bind(owner_id)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        sqlx::query(
            "UPDATE conversation_directory SET name=?,request_key=?,payload_digest=?
              WHERE conversation_id=? AND owner_id=?",
        )
        .bind(&name)
        .bind(&client)
        .bind(crate::digest(&name))
        .bind(&chat)
        .bind(owner_id)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        let grant = Grant {
            grant_id: super::grant_id_for_agent(&client),
            owner_id: owner_id.into(),
            agent_id: client.clone(),
            client_id: client,
            client_name: format!("{device} voice key"),
            observe: Permission::Threads(vec![chat]),
            reply: Permission::Threads(Vec::new()),
            message: Permission::Threads(Vec::new()),
            files: FilePermission::None,
            whatsapp_read: Vec::new(),
            created_at_ms: now_ms,
        };
        upsert_grant(&mut tx, &grant).await?;
        let key = random_secret("ovk")?;
        let hash = secret_hash(&key);
        sqlx::query(
            "INSERT INTO mcp_oauth_tokens
                (token_hash, kind, client_id, grant_id, resource, scopes, origin, expires_at_ms, family_id)
             VALUES (?1, 'access', ?2, ?3, ?4, ?5, 'issued', ?6, ?1)",
        )
        .bind(&hash)
        .bind(&grant.client_id)
        .bind(&grant.grant_id)
        .bind(resource)
        .bind(scopes_json(&["threads:read".into()])?)
        .bind(NO_END_MS)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(key)
    }
}

/// The last lines of the voice chat, oldest first.
pub(super) async fn earlier(
    conn: &mut SqliteConnection,
    voice: &VoiceKey,
    question: &str,
) -> ToolResult<Vec<(bool, String)>> {
    let mut lines: Vec<(bool, String)> = sqlx::query_as(
        "SELECT request_key GLOB 'voice-a:*',text FROM conversation_posts
          WHERE owner_id=? AND conversation_id=? AND id<>? AND request_key GLOB 'voice-*'
          ORDER BY created_ms DESC,rowid DESC LIMIT 6",
    )
    .bind(&voice.grant.owner_id)
    .bind(&voice.conversation)
    .bind(question)
    .fetch_all(conn)
    .await
    .map_err(|_| FAILED)?;
    lines.reverse();
    Ok(lines)
}
