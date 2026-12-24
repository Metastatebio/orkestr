//! One-time import of the previous runtime's MCP OAuth state. Only hashes are
//! copied. Each token keeps its exact scopes, is bound to its existing grant
//! and client, and expires no later than that grant. Nothing is widened:
//! disabled, expired, foreign or non-OAuth grants, grants of another issuer
//! and grants whose agent id does not follow their client are left out, and a token whose grant, client, resource or scopes do not match is
//! refused. A record with a field outside the previous runtime's schema is
//! refused as a whole, so no field that could narrow access is dropped.
//!
//! A repeated import (after an aborted cut or a rollback) carries the previous
//! runtime's current state, and nothing it no longer carries stays usable.
//! Each grant is decided on its own, so one changed grant never stops the
//! retirement of the others:
//! - an imported grant Core never used (no token issued, spent or revoked, no
//!   code, no comment) is only a copy: it takes the input's values, wider ones
//!   too, and what the input no longer carries is deleted. A late duplicate of
//!   a refresh token the previous runtime rotated is then unknown here, as it
//!   is there, and cannot revoke the family of its successor. The points below
//!   are for grants Core used or the owner revoked;
//! - an imported grant handed over again with the same or narrower
//!   permissions takes the new values and expiry, and its tokens are capped
//!   at that expiry again;
//! - an imported grant handed over with wider permissions, or for another
//!   client, is refused: it is revoked like a dropped grant, and its tokens in
//!   the input are withheld;
//! - a grant the owner consented to on Core (`origin='consent'`) stays Core's:
//!   the previous runtime's copy and its tokens are withheld, and imported
//!   tokens left under it are retired;
//! - an imported grant the input no longer hands over is revoked with all its
//!   tokens, the ones Core issued included (fail-safe: a revocation on the
//!   previous runtime reaches every token of that grant);
//! - imported tokens of handed-over grants that are missing from the input
//!   are retired. A missing refresh token is marked spent, as Core marks its
//!   own rotations, so presenting it again revokes its family; a missing
//!   access token is revoked. Tokens Core issued under a grant that is still
//!   handed over are kept.

use super::{
    agent_id_for_client, is_hash, scopes_json, AuthMethod, FilePermission, Permission, V1Journal,
    ISSUER, SCOPES,
};
use crate::{db, Store};
use orkestr_v2_application::{Result, StoreError};
use serde::Deserialize;
use sqlx::Row;
use std::collections::{BTreeMap, BTreeSet};

/// The OAuth method the previous runtime recorded on consented grants.
const OAUTH_METHOD: &str = "orkestr-oauth";

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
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
#[serde(rename_all = "camelCase", deny_unknown_fields)]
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

/// The clients and tokens of the previous runtime's `mcp-oauth.json`, as the
/// handoff exporter writes them. Codes and consents are short-lived and are
/// not part of the handoff.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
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
#[serde(rename_all = "camelCase", deny_unknown_fields)]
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
    /// Live tokens of this input that Core already held unchanged.
    pub kept_tokens: u32,
    /// Live tokens of this input not imported because their grant was
    /// refused or is held by a Core consent.
    pub withheld_tokens: u32,
    /// Imported grants that took this input's narrower or equal values.
    pub updated_grants: u32,
    /// Imported grants this input widened or moved to another client.
    pub refused_grants: u32,
    /// Grants this input hands over that the owner consented to on Core.
    pub core_grants: u32,
    /// Imported tokens that this input no longer carries.
    pub superseded_tokens: u32,
    /// Imported grants that this input no longer hands over (refused included).
    pub revoked_grants: u32,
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
    /// nothing. A later input is decided grant by grant (see the module
    /// documentation) and retires what it no longer carries. A client or
    /// token that differs from its existing row is a conflict.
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

        let unused = unused_grants(&mut tx, owner_id).await?;
        // grant id -> (client id, expiry) of the grants that were imported.
        let mut imported: BTreeMap<String, (String, i64)> = BTreeMap::new();
        // Grants whose tokens in this input are not imported.
        let mut withheld: BTreeSet<&str> = BTreeSet::new();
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
            let existing = sqlx::query(
                "SELECT origin, owner_id, agent_id, client_id, observe, reply, message, whatsapp_read,
                        files, expires_at_ms, revoked_at_ms
                   FROM delegated_agent_grants WHERE grant_id = ?",
            )
            .bind(&grant.id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
            if let Some(old) = existing {
                if old.get::<&str, _>("origin") == "consent" {
                    // The owner reconnected on Core: that grant is Core's now.
                    report.core_grants += 1;
                    withheld.insert(grant.id.as_str());
                    continue;
                }
                let same_client = old.get::<&str, _>("owner_id") == owner_id
                    && old.get::<&str, _>("agent_id") == grant.agent_id
                    && old.get::<&str, _>("client_id") == grant.client_id;
                let unchanged = same_client
                    && old.get::<&str, _>("observe") == row.0
                    && old.get::<&str, _>("reply") == row.1
                    && old.get::<&str, _>("message") == row.2
                    && old.get::<&str, _>("whatsapp_read") == row.3
                    && old.get::<&str, _>("files") == files
                    && old.get::<i64, _>("expires_at_ms") == expires;
                let revoked = old.get::<Option<i64>, _>("revoked_at_ms").is_some();
                if !unchanged && !revoked {
                    if !same_client || (!unused.contains(&grant.id) && widens(&old, &row, &files)) {
                        // Revoked below with the grants this input no longer hands over.
                        report.refused_grants += 1;
                        withheld.insert(grant.id.as_str());
                        continue;
                    }
                    sqlx::query(
                        "UPDATE delegated_agent_grants SET client_name = ?, observe = ?, reply = ?,
                                message = ?, whatsapp_read = ?, files = ?, expires_at_ms = ?
                          WHERE grant_id = ?",
                    )
                    .bind(name)
                    .bind(&row.0)
                    .bind(&row.1)
                    .bind(&row.2)
                    .bind(&row.3)
                    .bind(&files)
                    .bind(expires)
                    .bind(&grant.id)
                    .execute(&mut *tx)
                    .await
                    .map_err(|_| StoreError::Invalid)?;
                    // No token of the grant outlives it, whatever its origin.
                    sqlx::query(
                        "UPDATE mcp_oauth_tokens SET expires_at_ms = ?
                          WHERE grant_id = ? AND expires_at_ms > ?",
                    )
                    .bind(expires)
                    .bind(&grant.id)
                    .bind(expires)
                    .execute(&mut *tx)
                    .await
                    .map_err(db)?;
                    report.updated_grants += 1;
                }
                // A grant Core revoked stays revoked; its tokens are stored revoked.
            } else {
                sqlx::query(
                    "INSERT INTO delegated_agent_grants
                        (grant_id, owner_id, agent_id, client_id, client_name, issuer, auth_method,
                         observe, reply, message, whatsapp_read, files, origin, created_at_ms, expires_at_ms)
                     VALUES (?, ?, ?, ?, ?, 'orkestr', 'orkestr-oauth', ?, ?, ?, ?, ?, 'v1_import', ?, ?)",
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
                report.grants += 1;
            }
            imported.insert(grant.id.clone(), (grant.client_id.clone(), expires));
        }

        // Hashes this input hands over for its imported grants.
        let mut handed: BTreeSet<&str> = BTreeSet::new();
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
                if withheld.contains(token.grant_id.as_str()) {
                    report.withheld_tokens += 1;
                } else {
                    report.skipped_tokens += 1;
                }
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
            handed.insert(&token.hash);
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
            // The same token again: only its cap may follow a changed grant expiry.
            let same = sqlx::query(
                "UPDATE mcp_oauth_tokens SET expires_at_ms = ? WHERE token_hash = ? AND kind = ?
                   AND client_id = ? AND grant_id = ? AND resource = ? AND scopes = ?
                   AND origin = 'v1_import'",
            )
            .bind(bound)
            .bind(&token.hash)
            .bind(&token.kind)
            .bind(&token.client_id)
            .bind(&token.grant_id)
            .bind(resource)
            .bind(&scopes)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
            if same.rows_affected() != 1 {
                return Err(StoreError::Conflict);
            }
            report.kept_tokens += 1;
        }
        (report.revoked_grants, report.superseded_tokens) =
            retire_missing(&mut tx, owner_id, &imported, &handed, &unused, now_ms).await?;
        if let Some(journal) = &state.journal {
            report.journal_changes = super::journal::import(&mut tx, owner_id, journal).await?;
        }
        tx.commit().await.map_err(db)?;
        Ok(report)
    }
}

/// Live imported grants that nothing on Core has used yet.
async fn unused_grants(
    tx: &mut sqlx::SqliteConnection,
    owner_id: &str,
) -> Result<BTreeSet<String>> {
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT grant_id FROM delegated_agent_grants g
          WHERE owner_id = ? AND origin = 'v1_import' AND revoked_at_ms IS NULL
            AND NOT EXISTS (SELECT 1 FROM mcp_oauth_tokens t WHERE t.grant_id = g.grant_id
                              AND (t.origin <> 'v1_import' OR t.status <> 'active'))
            AND NOT EXISTS (SELECT 1 FROM mcp_oauth_codes c WHERE c.grant_id = g.grant_id)
            AND NOT EXISTS (SELECT 1 FROM mcp_bridge_comments m WHERE m.grant_id = g.grant_id)",
    )
    .bind(owner_id)
    .fetch_all(tx)
    .await
    .map_err(db)?;
    Ok(ids.into_iter().collect())
}

/// Retire what an earlier import brought in and this input no longer carries.
/// New rows are inserted first, so a retired refresh token is never taken as
/// a revoked family by a token of the same input. Returns (grants, tokens).
async fn retire_missing(
    tx: &mut sqlx::SqliteConnection,
    owner_id: &str,
    imported: &BTreeMap<String, (String, i64)>,
    handed: &BTreeSet<&str>,
    unused: &BTreeSet<String>,
    now_ms: i64,
) -> Result<(u32, u32)> {
    let mut revoked_grants = 0;
    let earlier: Vec<String> = sqlx::query_scalar(
        "SELECT grant_id FROM delegated_agent_grants
          WHERE owner_id = ? AND origin = 'v1_import' AND revoked_at_ms IS NULL",
    )
    .bind(owner_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(db)?;
    for grant_id in earlier.iter().filter(|id| !imported.contains_key(*id)) {
        // The previous runtime revoked, disabled or let this grant expire.
        revoked_grants += 1;
        if unused.contains(grant_id) {
            for delete in [
                "DELETE FROM mcp_oauth_tokens WHERE grant_id = ?",
                "DELETE FROM delegated_agent_grants WHERE grant_id = ?",
            ] {
                sqlx::query(delete)
                    .bind(grant_id)
                    .execute(&mut *tx)
                    .await
                    .map_err(db)?;
            }
            continue;
        }
        sqlx::query("UPDATE delegated_agent_grants SET revoked_at_ms = ? WHERE grant_id = ?")
            .bind(now_ms)
            .bind(grant_id)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        sqlx::query("DELETE FROM mcp_oauth_codes WHERE grant_id = ?")
            .bind(grant_id)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        sqlx::query("UPDATE mcp_oauth_tokens SET status = 'revoked' WHERE grant_id = ?")
            .bind(grant_id)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
    }
    let mut superseded = 0;
    // Imported tokens left under a grant the owner consented to on Core.
    let consented: Vec<String> = sqlx::query_scalar(
        "SELECT grant_id FROM delegated_agent_grants WHERE owner_id = ? AND origin = 'consent'",
    )
    .bind(owner_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(db)?;
    for grant_id in imported.keys().chain(consented.iter()) {
        let rows = sqlx::query(
            "SELECT token_hash, kind FROM mcp_oauth_tokens
              WHERE grant_id = ? AND origin = 'v1_import' AND status = 'active'",
        )
        .bind(grant_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        for row in rows {
            let hash: &str = row.get("token_hash");
            if imported.contains_key(grant_id) && handed.contains(hash) {
                continue;
            }
            superseded += 1;
            if unused.contains(grant_id) {
                sqlx::query("DELETE FROM mcp_oauth_tokens WHERE token_hash = ?")
                    .bind(hash)
                    .execute(&mut *tx)
                    .await
                    .map_err(db)?;
                continue;
            }
            // Rotated or revoked by the previous runtime since the last import.
            let status = if row.get::<&str, _>("kind") == "refresh" {
                "spent"
            } else {
                "revoked"
            };
            sqlx::query("UPDATE mcp_oauth_tokens SET status = ? WHERE token_hash = ?")
                .bind(status)
                .bind(hash)
                .execute(&mut *tx)
                .await
                .map_err(db)?;
        }
    }
    Ok((revoked_grants, superseded))
}

/// Whether the new values grant more than the stored row: a permission or
/// file list that reaches a thread the old one did not, or WhatsApp accounts
/// the old row did not read.
fn widens(
    old: &sqlx::sqlite::SqliteRow,
    new: &(String, String, String, String),
    files: &str,
) -> bool {
    let thread_wider = |column: &str, value: &str| match (
        Permission::from_json(old.get::<&str, _>(column)),
        Permission::from_json(value),
    ) {
        (Permission::All, _) => false,
        (Permission::Threads(_), Permission::All) => true,
        (Permission::Threads(was), Permission::Threads(now)) => {
            now.iter().any(|id| !was.contains(id))
        }
    };
    let files_wider = match (
        FilePermission::from_json(old.get::<&str, _>("files")),
        FilePermission::from_json(files),
    ) {
        (FilePermission::All, _) | (_, FilePermission::None) => false,
        (FilePermission::None, _) | (FilePermission::Threads(_), FilePermission::All) => true,
        (FilePermission::Threads(was), FilePermission::Threads(now)) => !now.is_subset(&was),
    };
    let accounts = |raw: &str| serde_json::from_str::<BTreeSet<String>>(raw).unwrap_or_default();
    thread_wider("observe", &new.0)
        || thread_wider("reply", &new.1)
        || thread_wider("message", &new.2)
        || !accounts(&new.3).is_subset(&accounts(old.get::<&str, _>("whatsapp_read")))
        || files_wider
}
