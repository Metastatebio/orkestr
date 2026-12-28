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
    grant_row, issue_code, listed_conversations_on, listed_on, principal_on, random_secret,
    scopes_json, secret_hash, upsert_grant,
    voice_context::{clean, safe},
    BridgeConversation, CodeRecord, FilePermission, Grant, Permission, GRANT_COLUMNS, NO_END_MS,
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
/// Kept in place of an answer with something like a password.
const LEFT_OUT: &str = "The answer may hold a password. Please look in the app.";

/// A live key: its grant, its device and its own chat.
#[derive(Clone)]
pub struct VoiceKey {
    pub(super) grant: Grant,
    pub conversation: String,
    device: String,
}

impl VoiceKey {
    pub fn grant_id(&self) -> &str {
        &self.grant.grant_id
    }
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
    voice_of(conn, grant).await
}

/// The device of a live grant, if its own chat is open.
pub(super) async fn voice_of(conn: &mut SqliteConnection, grant: Grant) -> ToolResult<VoiceKey> {
    let conversation = match &grant.observe {
        Permission::Threads(ids) if ids.len() == 1 => ids[0].clone(),
        _ => return Err(THREAD_MISSING),
    };
    open_chat(conn, &grant.owner_id, &conversation).await?;
    let device = grant.client_name.trim_end_matches(" voice key").to_owned();
    Ok(VoiceKey {
        grant,
        conversation,
        device,
    })
}

/// One listed, unrestricted chat.
pub(super) async fn open_chat(
    conn: &mut SqliteConnection,
    owner: &str,
    chat: &str,
) -> ToolResult<BridgeConversation> {
    let listed = listed_on(&mut *conn, owner, Some(chat)).await;
    let chat = listed.map_err(|_| FAILED)?.pop().ok_or(THREAD_MISSING)?;
    unrestricted(conn, &chat.conversation_id).await?;
    Ok(chat)
}

/// The listed, unrestricted chats of the owner, without any voice chat.
pub(super) async fn reachable(
    conn: &mut SqliteConnection,
    owner: &str,
) -> ToolResult<Vec<BridgeConversation>> {
    let closed: Vec<String> = sqlx::query_scalar(
        "SELECT conversation_id FROM restricted_threads WHERE owner_id=?1 AND enabled=1
         UNION SELECT conversation_id FROM conversation_directory
          WHERE owner_id=?1 AND request_key GLOB 'voice-chat:*'",
    )
    .bind(owner)
    .fetch_all(&mut *conn)
    .await
    .map_err(|_| FAILED)?;
    let mut chats = listed_conversations_on(conn, owner)
        .await
        .map_err(|_| FAILED)?;
    chats.retain(|chat| !closed.contains(&chat.conversation_id));
    Ok(chats)
}

/// `chat` as the model was told of it, if it is still reachable under its
/// name and no other chat sounds the same.
pub(super) async fn still(
    conn: &mut SqliteConnection,
    voice: &VoiceKey,
    chat: &BridgeConversation,
) -> ToolResult<()> {
    let chats = reachable(conn, &voice.grant.owner_id).await?;
    if !chats.contains(chat) {
        return Err("this_chat_changed");
    }
    let spoken = |name: &str| name.trim().to_lowercase();
    let same = chats
        .iter()
        .filter(|c| spoken(&c.name) == spoken(&chat.name));
    match same.count() {
        1 => Ok(()),
        _ => Err("several_chats_have_this_name_ask_which_one"),
    }
}

/// Whose words a line of the voice chat are.
#[derive(Clone, Copy)]
pub(super) enum Who<'a> {
    Device,
    Model(&'a str),
    Chat,
}

/// Keeps one line of the voice chat. The app shows it as a post; nothing runs.
pub(super) async fn keep(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    voice: &VoiceKey,
    key: String,
    who: Who<'_>,
    text: &str,
    now_ms: i64,
) -> ToolResult<PostReceipt> {
    let owner = OwnerId(Uuid::parse_str(&voice.grant.owner_id).map_err(|_| FAILED)?);
    let chat = ConversationId(Uuid::parse_str(&voice.conversation).map_err(|_| FAILED)?);
    let (label, model) = match who {
        Who::Device => (format!("Spoken on {}", voice.device), None),
        Who::Model(model) => ("Voice assistant".into(), Some(model)),
        Who::Chat => ("Answer to a note".into(), None),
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
    if !matches!(who, Who::Device) {
        // Until the device hears it (`voice_push`).
        return Ok(kept);
    }
    sqlx::query(
        "UPDATE conversation_posts SET delivered_ms=created_ms WHERE id=? AND delivered_ms IS NULL",
    )
    .bind(kept.post.id.to_string())
    .execute(&mut **tx)
    .await
    .map_err(|_| FAILED)?;
    Ok(kept)
}

/// The id of the question kept as `key`; for a new one, whether the key may
/// ask one more in this hour.
async fn known(
    conn: &mut SqliteConnection,
    voice: &VoiceKey,
    key: &str,
    text: &str,
    now_ms: i64,
) -> ToolResult<Option<String>> {
    let (id, kept, recent): (Option<String>, Option<String>, i64) = sqlx::query_as(
        "SELECT max(CASE WHEN request_key=?3 THEN id END),
                max(CASE WHEN request_key=?3 THEN text END),count(CASE WHEN created_ms>?4 THEN 1 END)
           FROM conversation_posts
          WHERE owner_id=?1 AND conversation_id=?2 AND request_key GLOB 'voice-q:*'",
    )
    .bind(&voice.grant.owner_id)
    .bind(&voice.conversation)
    .bind(key)
    .bind(now_ms - 3_600_000)
    .fetch_one(conn)
    .await
    .map_err(|_| FAILED)?;
    match kept {
        Some(kept) if kept != text => Err("bridge_request_conflict"),
        None if recent >= QUESTIONS => Err("too_many"),
        _ => Ok(id),
    }
}

impl Store {
    /// The live key and its chat.
    pub async fn mcp_voice(&self, key: &str, resource: &str, now_ms: i64) -> ToolResult<VoiceKey> {
        let mut tx = self.pool.begin().await.map_err(|_| FAILED)?;
        voice_on(&mut tx, key, resource, now_ms).await
    }

    /// Keeps a question once, and gives its id and whether it is new. `room`
    /// says whether it can be worked on now.
    pub async fn mcp_voice_ask(
        &self,
        key: &str,
        resource: &str,
        request_id: &str,
        text: &str,
        room: bool,
        now_ms: i64,
    ) -> ToolResult<(String, bool)> {
        let text = text.trim();
        if !super::valid_bridge_id(request_id) || text.is_empty() {
            return Err("bridge_message_invalid");
        }
        let long = text.len() > 4000;
        // Before the length: the app keeps the words of a question too long.
        let text = safe(text).ok_or("secret")?;
        if long {
            return Err("too_long");
        }
        let asked = question_key(request_id);
        // Repeats and refusals never take the writer.
        let mut tx = self.pool.begin().await.map_err(|_| FAILED)?;
        let voice = voice_on(&mut tx, key, resource, now_ms).await?;
        if let Some(id) = known(&mut tx, &voice, &asked, &text, now_ms).await? {
            return Ok((id, false));
        }
        if !room {
            return Err("busy");
        }
        drop(tx);
        let begun = self.pool.begin_with("BEGIN IMMEDIATE").await;
        let mut tx = begun.map_err(|_| FAILED)?;
        let voice = voice_on(&mut tx, key, resource, now_ms).await?;
        if let Some(id) = known(&mut tx, &voice, &asked, &text, now_ms).await? {
            return Ok((id, false));
        }
        let kept = keep(&mut tx, &voice, asked, Who::Device, &text, now_ms).await?;
        tx.commit().await.map_err(|_| FAILED)?;
        Ok((kept.post.id.to_string(), true))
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
        let text = safe(text).unwrap_or_else(|| LEFT_OUT.into());
        keep(&mut tx, &voice, answer, Who::Model(model), &text, now_ms).await?;
        tx.commit().await.map_err(|_| FAILED)
    }

    /// Puts a note into `chat`, together with the answer that
    /// says so, or neither. `sentence` words that answer from the chat's name.
    #[allow(clippy::too_many_arguments)] // One closed request.
    pub async fn mcp_voice_note(
        &self,
        key: &str,
        resource: &str,
        question: &str,
        model: &str,
        (chat, text): (&BridgeConversation, &str),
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
        if safe(text).is_none() {
            return Err("note_must_not_hold_a_secret");
        }
        still(&mut tx, &voice, chat).await?;
        send_room(&mut tx, &voice.grant, &chat.conversation_id, now_ms, NOTES)
            .await
            .map_err(|error| match error {
                SendError::Code(code) => code,
                SendError::RateLimited { .. } => "note_limit_of_this_hour_reached",
            })?;
        let answer = sentence(&clean(&chat.name, 80));
        let kept = keep(
            &mut tx,
            &voice,
            answer_key(question),
            Who::Model(model),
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

    /// The key of a question of this device and its answer, if there is one. The
    /// id of an answer, as in a push, gives that answer.
    pub async fn mcp_voice_turn(
        &self,
        key: &str,
        resource: &str,
        question: &str,
        now_ms: i64,
    ) -> ToolResult<(String, Option<String>)> {
        let mut tx = self.pool.begin().await.map_err(|_| FAILED)?;
        let voice = voice_on(&mut tx, key, resource, now_ms).await?;
        let turn: Option<(String, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT q.request_key,a.text,CASE WHEN a.delivered_ms IS NULL THEN a.id END FROM conversation_posts q
               LEFT JOIN conversation_posts a ON a.owner_id=q.owner_id
                AND a.conversation_id=q.conversation_id 
                AND (a.request_key=?4 OR a.id=q.id AND a.request_key GLOB 'voice-a:*')
              WHERE q.owner_id=?1 AND q.conversation_id=?2 AND q.id=?3
                AND q.request_key GLOB 'voice-*'",
        )
        .bind(&voice.grant.owner_id)
        .bind(&voice.conversation)
        .bind(question)
        .bind(answer_key(question))
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| FAILED)?;
        let (question, text, unheard) = turn.ok_or("bridge_message_not_found")?;
        drop(tx);
        if let Some(answer) = unheard {
            self.mcp_voice_heard(&answer, now_ms).await.ok();
        }
        Ok((question, text))
    }

    /// Text, time and id of this device's newest answer.
    pub async fn mcp_voice_latest(
        &self,
        key: &str,
        resource: &str,
        now_ms: i64,
    ) -> ToolResult<Option<(String, i64, String)>> {
        let mut tx = self.pool.begin().await.map_err(|_| FAILED)?;
        let voice = voice_on(&mut tx, key, resource, now_ms).await?;
        let newest: Option<(String, i64, String, Option<i64>)> = sqlx::query_as(
            "SELECT text,created_ms,id,delivered_ms FROM conversation_posts
              WHERE owner_id=? AND conversation_id=? AND request_key GLOB 'voice-a:*'
              ORDER BY created_ms DESC,rowid DESC LIMIT 1",
        )
        .bind(&voice.grant.owner_id)
        .bind(&voice.conversation)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| FAILED)?;
        drop(tx);
        if let Some((_, _, answer, None)) = &newest {
            self.mcp_voice_heard(answer, now_ms).await.ok();
        }
        Ok(newest.map(|(text, at, id, _)| (text, at, id)))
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
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let client = random_secret("voice")?;
        let grant = new_grant(&mut tx, owner_id, client, device, now_ms).await?;
        let key = new_key(&mut tx, &grant.grant_id, resource).await?;
        tx.commit().await.map_err(db)?;
        Ok(key)
    }

    /// The owner lets the app sign in on `device`. The same app keeps its
    /// device and chat; an earlier key works until the code is exchanged.
    pub async fn mcp_approve_voice(
        &self,
        owner_id: &str,
        app: &str,
        device: &str,
        mut asked: CodeRecord,
        now_ms: i64,
    ) -> Result<String> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let client = client_of(owner_id, app);
        let kept = sqlx::query(&format!(
            "SELECT {GRANT_COLUMNS} FROM delegated_agent_grants g WHERE g.grant_id = ?"
        ))
        .bind(super::grant_id_for_agent(&client))
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let kept = match kept {
            Some(row) => voice_of(&mut tx, grant_row(&row)).await,
            None => Err(THREAD_MISSING),
        };
        let grant = match kept {
            Ok(voice) => {
                let mut grant = voice.grant;
                grant.created_at_ms = now_ms;
                upsert_grant(&mut tx, &grant).await?;
                grant
            }
            Err(FAILED) => return Err(StoreError::Unavailable),
            Err(_) => new_grant(&mut tx, owner_id, client, device, now_ms).await?,
        };
        (asked.client_id, asked.grant_id) = (grant.client_id, grant.grant_id);
        let code = issue_code(&mut tx, &asked, now_ms).await?;
        tx.commit().await.map_err(db)?;
        Ok(code)
    }

    /// Exchanges the code of `app` for a key, which replaces the earlier one.
    /// `NotFound` if anything about the code is wrong; then it stays unused.
    pub async fn mcp_exchange_voice(
        &self,
        code: &str,
        app: &str,
        redirect_uri: &str,
        challenge: &str,
        resource: &str,
        now_ms: i64,
    ) -> Result<String> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let hash = secret_hash(code);
        let found: Option<(String, String, String)> = sqlx::query_as(
            "SELECT c.client_id, c.grant_id, g.owner_id FROM mcp_oauth_codes c
               JOIN delegated_agent_grants g ON g.grant_id = c.grant_id
              WHERE c.code_hash = ? AND c.redirect_uri = ? AND c.code_challenge = ?
                AND c.resource = ? AND c.expires_at_ms > ? AND g.revoked_at_ms IS NULL",
        )
        .bind(&hash)
        .bind(redirect_uri)
        .bind(challenge)
        .bind(resource)
        .bind(now_ms)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let (_, grant, _) = found
            .filter(|(client, _, owner)| *client == client_of(owner, app))
            .ok_or(StoreError::NotFound)?;
        for change in [
            "DELETE FROM mcp_oauth_codes WHERE grant_id = ?",
            "UPDATE mcp_oauth_tokens SET status = 'revoked' WHERE grant_id = ?",
        ] {
            let done = sqlx::query(change).bind(&grant).execute(&mut *tx).await;
            done.map_err(db)?;
        }
        let key = new_key(&mut tx, &grant, resource).await?;
        tx.commit().await.map_err(db)?;
        Ok(key)
    }
}

/// The client id of the device an owner signed in with one of the fixed apps.
fn client_of(owner_id: &str, app: &str) -> String {
    format!("voice_{}", &secret_hash(&format!("{owner_id}:{app}"))[..40])
}

/// A device with its own voice chat. It has no key yet.
async fn new_grant(
    tx: &mut SqliteConnection,
    owner_id: &str,
    client: String,
    device: &str,
    now_ms: i64,
) -> Result<Grant> {
    let device = device.trim();
    let plain = |c: char| c.is_control() || "[]<>".contains(c);
    if device.is_empty() || device.len() > 24 || device.contains(plain) || safe(device).is_none() {
        return Err(StoreError::Invalid);
    }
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
    .bind(format!("voice-chat:{chat}"))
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
    upsert_grant(tx, &grant).await?;
    Ok(grant)
}

/// The key of a live device; only its hash is kept. `Conflict` if the owner
/// has [`MAX_KEYS`] other live ones.
async fn new_key(tx: &mut SqliteConnection, grant_id: &str, resource: &str) -> Result<String> {
    let others: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM delegated_agent_grants g
          WHERE g.owner_id = (SELECT owner_id FROM delegated_agent_grants WHERE grant_id = ?1)
            AND g.grant_id <> ?1 AND g.revoked_at_ms IS NULL AND EXISTS (
                SELECT 1 FROM mcp_oauth_tokens t
                 WHERE t.grant_id = g.grant_id AND t.resource = ?2 AND t.status = 'active')",
    )
    .bind(grant_id)
    .bind(resource)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    if others >= MAX_KEYS {
        return Err(StoreError::Conflict);
    }
    let key = random_secret("ovk")?;
    let made = sqlx::query(
        "INSERT INTO mcp_oauth_tokens
            (token_hash, kind, client_id, grant_id, resource, scopes, origin, expires_at_ms, family_id)
         SELECT ?1, 'access', client_id, grant_id, ?3, ?4, 'issued', ?5, ?1
           FROM delegated_agent_grants WHERE grant_id = ?2 AND revoked_at_ms IS NULL",
    )
    .bind(secret_hash(&key))
    .bind(grant_id)
    .bind(resource)
    .bind(scopes_json(&["threads:read".into()])?)
    .bind(NO_END_MS)
    .execute(tx)
    .await
    .map_err(db)?;
    if made.rows_affected() != 1 {
        return Err(StoreError::NotFound);
    }
    Ok(key)
}

/// The last lines of the voice chat, oldest first. What chats answered to a
/// note stays out: words of a chat never lead to a note.
pub(super) async fn earlier(
    conn: &mut SqliteConnection,
    voice: &VoiceKey,
    question: &str,
) -> ToolResult<Vec<(bool, String)>> {
    let mut lines: Vec<(bool, String)> = sqlx::query_as(
        "SELECT request_key GLOB 'voice-a:*',text FROM conversation_posts
          WHERE owner_id=? AND conversation_id=? AND id<>? AND request_key GLOB 'voice-*'
            AND request_key NOT GLOB 'voice-a:note:*'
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
