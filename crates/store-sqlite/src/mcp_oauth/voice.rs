//! Voice keys: the bearer of a phone or watch for exactly one chat.
//!
//! A key is an access token without an end date, for its own resource, under a
//! grant that names one conversation. The owner ends it like any connection.
use super::{
    bounded, bridge_tools::unrestricted, listed_conversations_on, random_secret, scopes_json,
    secret_hash, upsert_grant, FilePermission, Grant, Permission, NO_END_MS,
};
use crate::{db, Store};
use orkestr_v2_application::{Result, StoreError};

const CLIENT: &str = "voice_";
/// Live keys one owner can have.
const MAX_KEYS: i64 = 16;

/// Whether a grant's agent is a voice key. No registered client gets this id.
pub(super) fn is_voice(agent_id: &str) -> bool {
    agent_id.starts_with(CLIENT)
}

impl Store {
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
              WHERE owner_id = ? AND revoked_at_ms IS NULL AND substr(agent_id, 1, ?) = ?",
        )
        .bind(owner_id)
        .bind(CLIENT.len() as i64)
        .bind(CLIENT)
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
