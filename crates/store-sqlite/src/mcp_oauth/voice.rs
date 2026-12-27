//! Voice keys: the bearer of a phone or watch for exactly one chat.
//!
//! A key is an access token without an end date, for its own resource, under a
//! grant that names one conversation. The owner ends it like any connection.
use super::{
    bounded,
    bridge_tools::{unrestricted, ToolResult, FAILED, THREAD_MISSING},
    listed_conversations_on, principal_on, random_secret, scopes_json, secret_hash,
    timeline::Timeline,
    upsert_grant, Access, BridgeConversation, FilePermission, Grant, Permission, Principal,
    NO_END_MS, THREADS,
};
use crate::{db, sidebar_visibility::UNLISTED_CONVERSATIONS, Store};
use orkestr_v2_application::{Result, StoreError};
use sqlx::SqliteConnection;

/// Live keys one owner can have.
const MAX_KEYS: i64 = 16;

/// Whether a token for `resource` is a voice key. No other token gets it.
pub(super) fn is_voice(resource: &str) -> bool {
    resource.ends_with("/mcp/voice")
}

/// The chat `id` of a voice key: only by its conversation id, since the V1
/// thread id of an imported chat can be the same, and only while listed and
/// not restricted.
pub(super) async fn target(
    conn: &mut SqliteConnection,
    principal: &Principal,
    access: Access,
    id: &str,
) -> ToolResult<BridgeConversation> {
    let grant = &principal.grant;
    let permission = match access {
        Access::Observe => &grant.observe,
        Access::Reply => &grant.reply,
        Access::Message => &grant.message,
    };
    let chat = listed_conversations_on(conn, &grant.owner_id)
        .await
        .map_err(|_| FAILED)?
        .into_iter()
        .find(|chat| chat.conversation_id == id && permission.allows(id))
        .ok_or(THREAD_MISSING)?;
    unrestricted(conn, id).await?;
    Ok(chat)
}

impl Store {
    /// The live principal of a voice key and the conversation id of its chat.
    pub async fn mcp_voice_chat(
        &self,
        key: &str,
        resource: &str,
        now_ms: i64,
    ) -> ToolResult<(Principal, String)> {
        let mut tx = self.pool.begin().await.map_err(|_| FAILED)?;
        let principal = principal_on(&mut tx, key, resource, now_ms, now_ms)
            .await
            .map_err(|_| FAILED)?
            .filter(|principal| principal.voice)
            .ok_or("bridge_grant_revoked")?;
        let chat = match &principal.grant.observe {
            Permission::Threads(ids) if ids.len() == 1 => ids[0].clone(),
            _ => return Err(THREAD_MISSING),
        };
        target(&mut tx, &principal, Access::Observe, &chat).await?;
        Ok((principal, chat))
    }

    /// Whether the key is live and still reads its chat, asked at once: the
    /// last check before an answer goes out.
    pub async fn mcp_voice_live(
        &self,
        owner: &str,
        key: &str,
        resource: &str,
        conversation: &str,
        now_ms: i64,
    ) -> ToolResult<bool> {
        sqlx::query_scalar(&format!(
            "{UNLISTED_CONVERSATIONS}
             SELECT EXISTS(SELECT 1 FROM mcp_oauth_tokens t
               JOIN delegated_agent_grants g ON g.grant_id=t.grant_id AND g.owner_id=?1
               JOIN {THREADS} l ON l.owner_id=g.owner_id AND l.conversation_id=?4
              WHERE t.token_hash=?2 AND t.kind='access' AND t.resource=?3 AND t.status='active'
                AND t.expires_at_ms>?5 AND g.revoked_at_ms IS NULL AND g.expires_at_ms>?5
                AND EXISTS(SELECT 1 FROM json_each(g.observe) WHERE value=?4)
                AND NOT EXISTS(SELECT 1 FROM unlisted WHERE id=?4)
                AND NOT EXISTS(SELECT 1 FROM restricted_threads WHERE conversation_id=?4 AND enabled=1))"
        ))
        .bind(owner)
        .bind(secret_hash(key))
        .bind(resource)
        .bind(conversation)
        .bind(now_ms)
        .fetch_one(&self.pool)
        .await
        .map_err(|_| FAILED)
    }

    /// Text and time of the newest answer in a voice key's chat.
    pub async fn mcp_voice_answer(
        &self,
        principal: &Principal,
        conversation: &str,
    ) -> ToolResult<Option<(String, String)>> {
        let mut tx = self.pool.begin().await.map_err(|_| FAILED)?;
        let chat = target(&mut tx, principal, Access::Observe, conversation).await?;
        let timeline = Timeline {
            owner: &principal.grant.owner_id,
            conversation: &chat.conversation_id,
            archive: None,
            for_chat: false,
        };
        let answer = timeline.last_answer(&mut tx).await?;
        Ok(answer.map(|entry| (entry.text, entry.stamp)))
    }

    /// Create a key for `conversation` and return it once. `NotFound` for a
    /// chat that assistants cannot use, `Conflict` at [`MAX_KEYS`].
    pub async fn mcp_issue_voice_key(
        &self,
        owner_id: &str,
        conversation: &str,
        device: &str,
        resource: &str,
        now_ms: i64,
    ) -> Result<String> {
        if device.trim().is_empty() || device.chars().count() > 24 || !bounded(resource, 2048) {
            return Err(StoreError::Invalid);
        }
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let chat = listed_conversations_on(&mut tx, owner_id)
            .await?
            .into_iter()
            .find(|chat| chat.conversation_id == conversation)
            .ok_or(StoreError::NotFound)?;
        unrestricted(&mut tx, conversation)
            .await
            .map_err(|_| StoreError::NotFound)?;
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
        let only = Permission::Threads(vec![chat.conversation_id]);
        let name: String = format!("{} voice key for {}", device.trim(), chat.name)
            .chars()
            .take(80)
            .collect();
        let grant = Grant {
            grant_id: super::grant_id_for_agent(&client),
            owner_id: owner_id.into(),
            agent_id: client.clone(),
            client_id: client,
            client_name: name,
            observe: only.clone(),
            reply: Permission::Threads(Vec::new()),
            message: only,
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
        .bind(scopes_json(&["threads:read".into(), "threads:message".into()])?)
        .bind(NO_END_MS)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(key)
    }
}
