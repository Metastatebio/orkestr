//! One-time import of the previous runtime's MCP OAuth state. Only hashes are
//! copied. Each token keeps its exact scopes, is bound to its existing grant
//! and client, and expires no later than that grant. Nothing is widened:
//! disabled, expired, foreign or non-OAuth grants, grants of another issuer
//! and grants whose agent id does not follow their client are left out, and a token whose grant, client, resource or scopes do not match is
//! refused.

use super::{
    agent_id_for_client, is_hash, scopes_json, AuthMethod, FilePermission, Permission, V1Journal,
    ISSUER, SCOPES,
};
use crate::{db, Store};
use orkestr_v2_application::{Result, StoreError};
use serde::Deserialize;
use std::collections::BTreeMap;

/// The OAuth method the previous runtime recorded on consented grants.
const OAUTH_METHOD: &str = "orkestr-oauth";

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct V1Client {
    pub client_id: String,
    #[serde(default)]
    pub client_name: String,
    #[serde(default)]
    pub redirect_uris: Vec<String>,
    pub auth_method: String,
    #[serde(default)]
    pub secret_hash: String,
    #[serde(default)]
    pub created_at: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct V1Token {
    pub client_id: String,
    pub user_id: String,
    pub grant_id: String,
    pub resource: String,
    pub scopes: Vec<String>,
    pub kind: String,
    pub hash: String,
    pub expires_at: String,
}

/// `mcp-oauth.json` of the previous runtime. Codes and consents are
/// short-lived and are not imported.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct V1OAuthState {
    #[serde(default)]
    pub clients: Vec<V1Client>,
    #[serde(default)]
    pub tokens: Vec<V1Token>,
    #[serde(skip)]
    pub journal: Option<V1Journal>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum V1Permission {
    Word(String),
    Threads(Vec<String>),
}

impl V1Permission {
    fn permission(&self) -> Permission {
        match self {
            Self::Word(word) if word == "all" => Permission::All,
            Self::Word(_) => Permission::Threads(Vec::new()),
            Self::Threads(ids) => Permission::Threads(ids.clone()),
        }
    }
}

/// Missing `files` explicitly meant unrestricted in V1. A present field
/// must be "all" or an array of V1 thread ids, where [] denies every thread.
#[derive(Clone, Debug)]
pub enum V1Files {
    Valid(FilePermission),
    Malformed,
}

impl Default for V1Files {
    fn default() -> Self {
        Self::Valid(FilePermission::All)
    }
}

impl<'de> Deserialize<'de> for V1Files {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        if value.as_str() == Some("all") {
            return Ok(Self::default());
        }
        Ok(
            match serde_json::from_value::<std::collections::BTreeSet<String>>(value) {
                Ok(ids) if ids.is_empty() => Self::Valid(FilePermission::None),
                Ok(ids) => Self::Valid(FilePermission::Threads(ids)),
                Err(_) => Self::Malformed,
            },
        )
    }
}

/// One entry of `thread-bridge-grants.json`.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct V1Grant {
    pub id: String,
    #[serde(default)]
    pub enabled: bool,
    pub owner_user_id: String,
    pub agent_id: String,
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub agent_name: String,
    #[serde(default)]
    pub issuer: String,
    #[serde(default)]
    pub auth_method: String,
    pub observe: Option<V1Permission>,
    pub reply: Option<V1Permission>,
    pub message: Option<V1Permission>,
    #[serde(default)]
    pub files: V1Files,
    #[serde(default)]
    pub whatsapp_read: Vec<String>,
    #[serde(default)]
    pub created_at: String,
    pub expires_at: String,
}

/// Counts only.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImportReport {
    pub clients: u32,
    pub grants: u32,
    pub tokens: u32,
    pub skipped_grants: u32,
    pub skipped_tokens: u32,
    pub journal_changes: u32,
}

fn millis(value: &str) -> Result<i64> {
    value
        .parse::<jiff::Timestamp>()
        .map(|t| t.as_millisecond())
        .map_err(|_| StoreError::Invalid)
}

fn permission_json(value: &Option<V1Permission>) -> Result<String> {
    value
        .as_ref()
        .map(V1Permission::permission)
        .unwrap_or(Permission::Threads(Vec::new()))
        .to_json()
}

impl Store {
    /// Import the previous runtime's grants, registered clients and live
    /// token hashes for the single owner `owner_id`. `v1_owner` is the owner's
    /// id in the previous runtime and `resource` the MCP resource URL the
    /// tokens were issued for. Idempotent: an identical re-run changes
    /// nothing; a differing existing row is a conflict.
    pub async fn mcp_import_v1(
        &self,
        state: &V1OAuthState,
        grants: &[V1Grant],
        owner_id: &str,
        v1_owner: &str,
        resource: &str,
        now_ms: i64,
    ) -> Result<ImportReport> {
        if grants
            .iter()
            .any(|grant| matches!(grant.files, V1Files::Malformed))
        {
            return Err(StoreError::Invalid);
        }
        let mut report = ImportReport::default();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let owner_exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM owners WHERE id = ?)")
                .bind(owner_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(db)?;
        if !owner_exists || v1_owner.is_empty() || resource.is_empty() {
            return Err(StoreError::Invalid);
        }

        for client in &state.clients {
            let method = AuthMethod::parse(&client.auth_method).ok_or(StoreError::Invalid)?;
            let secret = (!client.secret_hash.is_empty()).then(|| client.secret_hash.clone());
            if (method == AuthMethod::None) != secret.is_none()
                || !secret.as_deref().is_none_or(is_hash)
                || !(1..=5).contains(&client.redirect_uris.len())
            {
                return Err(StoreError::Invalid);
            }
            let created = if client.created_at.is_empty() {
                now_ms
            } else {
                millis(&client.created_at)?
            };
            let name = if client.client_name.is_empty() {
                "MCP client"
            } else {
                &client.client_name
            };
            let uris =
                serde_json::to_string(&client.redirect_uris).map_err(|_| StoreError::Invalid)?;
            let inserted = sqlx::query(
                "INSERT INTO mcp_oauth_clients
                    (client_id, client_name, redirect_uris, auth_method, secret_hash, origin, created_at_ms)
                 VALUES (?, ?, ?, ?, ?, 'v1_import', ?) ON CONFLICT DO NOTHING",
            )
            .bind(&client.client_id)
            .bind(name)
            .bind(&uris)
            .bind(method.as_str())
            .bind(&secret)
            .bind(created)
            .execute(&mut *tx)
            .await
            .map_err(|_| StoreError::Invalid)?;
            if inserted.rows_affected() == 1 {
                report.clients += 1;
                continue;
            }
            let same: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM mcp_oauth_clients WHERE client_id = ?
                   AND redirect_uris = ? AND auth_method = ? AND secret_hash IS ?)",
            )
            .bind(&client.client_id)
            .bind(&uris)
            .bind(method.as_str())
            .bind(&secret)
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
            if !same {
                return Err(StoreError::Conflict);
            }
        }

        // grant id -> (client id, expiry) of the grants that were imported.
        let mut imported: BTreeMap<String, (String, i64)> = BTreeMap::new();
        for grant in grants {
            let expires = millis(&grant.expires_at)?;
            if grant.auth_method != OAUTH_METHOD
                || grant.issuer != ISSUER
                || grant.agent_id != agent_id_for_client(&grant.client_id)
                || !grant.enabled
                || grant.owner_user_id != v1_owner
                || expires <= now_ms
            {
                report.skipped_grants += 1;
                continue;
            }
            let created = if grant.created_at.is_empty() {
                now_ms
            } else {
                millis(&grant.created_at)?
            };
            let name = if grant.agent_name.is_empty() {
                "MCP client"
            } else {
                &grant.agent_name
            };
            let V1Files::Valid(files) = &grant.files else {
                return Err(StoreError::Invalid);
            };
            let files = files.to_json()?;
            let row = (
                permission_json(&grant.observe)?,
                permission_json(&grant.reply)?,
                permission_json(&grant.message)?,
                serde_json::to_string(&grant.whatsapp_read).map_err(|_| StoreError::Invalid)?,
            );
            let inserted = sqlx::query(
                "INSERT INTO delegated_agent_grants
                    (grant_id, owner_id, agent_id, client_id, client_name, issuer, auth_method,
                     observe, reply, message, whatsapp_read, files, origin, created_at_ms, expires_at_ms)
                 VALUES (?, ?, ?, ?, ?, 'orkestr', 'orkestr-oauth', ?, ?, ?, ?, ?, 'v1_import', ?, ?)
                 ON CONFLICT DO NOTHING",
            )
            .bind(&grant.id)
            .bind(owner_id)
            .bind(&grant.agent_id)
            .bind(&grant.client_id)
            .bind(name)
            .bind(&row.0)
            .bind(&row.1)
            .bind(&row.2)
            .bind(&row.3)
            .bind(&files)
            .bind(created)
            .bind(expires)
            .execute(&mut *tx)
            .await
            .map_err(|_| StoreError::Invalid)?;
            if inserted.rows_affected() == 1 {
                report.grants += 1;
            } else {
                let same: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM delegated_agent_grants WHERE grant_id = ?
                       AND owner_id = ? AND agent_id = ? AND client_id = ? AND observe = ?
                       AND reply = ? AND message = ? AND whatsapp_read = ? AND files = ? AND expires_at_ms = ?
                       AND origin = 'v1_import')",
                )
                .bind(&grant.id)
                .bind(owner_id)
                .bind(&grant.agent_id)
                .bind(&grant.client_id)
                .bind(&row.0)
                .bind(&row.1)
                .bind(&row.2)
                .bind(&row.3)
                .bind(&files)
                .bind(expires)
                .fetch_one(&mut *tx)
                .await
                .map_err(db)?;
                if !same {
                    return Err(StoreError::Conflict);
                }
            }
            imported.insert(grant.id.clone(), (grant.client_id.clone(), expires));
        }

        for token in &state.tokens {
            if !matches!(token.kind.as_str(), "access" | "refresh") || !is_hash(&token.hash) {
                return Err(StoreError::Invalid);
            }
            let expires = millis(&token.expires_at)?;
            if token.user_id != v1_owner || expires <= now_ms {
                report.skipped_tokens += 1;
                continue;
            }
            let Some((client_id, grant_expiry)) = imported.get(&token.grant_id) else {
                report.skipped_tokens += 1;
                continue;
            };
            if token.client_id != *client_id
                || token.resource != resource
                || !token.scopes.iter().all(|s| SCOPES.contains(&s.as_str()))
            {
                return Err(StoreError::Invalid);
            }
            let scopes = scopes_json(&token.scopes)?;
            let bound = expires.min(*grant_expiry);
            // V1 has no family identifier. Keep imported tokens for each grant
            // in one family so reuse can revoke all of its imported descendants.
            let family_id = format!("v1:{}", token.grant_id);
            let inserted = sqlx::query(
                "INSERT INTO mcp_oauth_tokens
                    (token_hash, kind, client_id, grant_id, resource, scopes, origin, expires_at_ms, family_id, status)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'v1_import', ?7, ?8, CASE WHEN EXISTS (
                     SELECT 1 FROM delegated_agent_grants WHERE grant_id = ?4 AND revoked_at_ms IS NOT NULL
                 ) OR EXISTS (
                     SELECT 1 FROM mcp_oauth_tokens WHERE family_id = ?8 AND kind = 'refresh' AND status = 'revoked'
                 ) THEN 'revoked' ELSE 'active' END) ON CONFLICT DO NOTHING",
            )
            .bind(&token.hash)
            .bind(&token.kind)
            .bind(&token.client_id)
            .bind(&token.grant_id)
            .bind(resource)
            .bind(&scopes)
            .bind(bound)
            .bind(family_id)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
            if inserted.rows_affected() == 1 {
                report.tokens += 1;
                continue;
            }
            let same: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM mcp_oauth_tokens WHERE token_hash = ? AND kind = ?
                   AND client_id = ? AND grant_id = ? AND resource = ? AND scopes = ? AND expires_at_ms = ?
                   AND origin = 'v1_import')",
            )
            .bind(&token.hash)
            .bind(&token.kind)
            .bind(&token.client_id)
            .bind(&token.grant_id)
            .bind(resource)
            .bind(&scopes)
            .bind(bound)
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
            if !same {
                return Err(StoreError::Conflict);
            }
        }
        if let Some(journal) = &state.journal {
            report.journal_changes = super::journal::import(&mut tx, owner_id, journal).await?;
        }
        tx.commit().await.map_err(db)?;
        Ok(report)
    }
}
