//! Core-owned OAuth 2.1 state for remote MCP clients: registered clients,
//! delegated-agent grants, single-use authorization codes, access and refresh
//! tokens, and owner consents. Codes, tokens, consent ids, client secrets and
//! owner sessions are stored only as lowercase SHA-256 hex. A token is valid
//! only while its grant is enabled, unrevoked and unexpired, and never past
//! the grant's expiry.

mod bridge_tools;
mod comments;
mod import;
pub(crate) mod journal;
#[cfg(test)]
pub(crate) mod tests;

use crate::{db, sidebar_visibility::UNLISTED_CONVERSATIONS, Store};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use orkestr_v2_application::{Result, StoreError};
use ring::rand::{SecureRandom, SystemRandom};
use sha2::{Digest, Sha256};
use sqlx::{sqlite::SqliteRow, Row};
use subtle::ConstantTimeEq;

pub(crate) use bridge_tools::js_trim;
pub use bridge_tools::{
    identifier as valid_bridge_id, History, SendError, SendRequest, Sent, ThreadSummary,
};
pub use comments::{Comment, CommentError, CommentReceipt, CommentRequest};
pub use import::{ImportReport, V1Client, V1Files, V1Grant, V1OAuthState, V1Permission, V1Token};
pub use journal::{ChangeKind, JournalChange, JournalEvent, JournalPage, V1Journal};

/// Scopes a remote MCP client can hold, in the order they are offered.
pub const SCOPES: [&str; 3] = ["threads:read", "threads:comment", "threads:message"];
pub const CODE_TTL_MS: i64 = 5 * 60 * 1000;
pub const ACCESS_TTL_MS: i64 = 60 * 60 * 1000;
pub const REFRESH_TTL_MS: i64 = 30 * 24 * 60 * 60 * 1000;
pub const GRANT_TTL_MS: i64 = 90 * 24 * 60 * 60 * 1000;
pub const CONSENT_TTL_MS: i64 = 10 * 60 * 1000;
/// Registered clients beyond this count are evicted oldest first.
pub const MAX_CLIENTS: i64 = 200;
/// Issuer and auth method every delegated-agent grant carries, as in V1.
pub const ISSUER: &str = "orkestr";
pub const AUTH_METHOD: &str = "orkestr-oauth";

/// Lowercase SHA-256 hex, the only stored form of a secret value.
pub fn secret_hash(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}

/// The PKCE S256 challenge of a code verifier (RFC 7636).
pub fn pkce_s256(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// Client id and secret of an HTTP Basic `Authorization` value. Both parts are
/// form-encoded (RFC 6749 section 2.3.1).
pub fn basic_credentials(value: &str) -> Option<(String, String)> {
    use base64::engine::general_purpose::STANDARD;
    let encoded = value
        .strip_prefix("Basic ")
        .or_else(|| value.strip_prefix("basic "))?;
    let decoded = String::from_utf8(STANDARD.decode(encoded.trim()).ok()?).ok()?;
    let (id, secret) = decoded.split_once(':').unwrap_or((&decoded, ""));
    let form = |text: &str| -> Option<String> {
        let text = text.replace('+', " ");
        let bytes = text.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] == b'%' {
                let hex = std::str::from_utf8(bytes.get(index + 1..index + 3)?).ok()?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                index += 3;
            } else {
                out.push(bytes[index]);
                index += 1;
            }
        }
        String::from_utf8(out).ok()
    };
    Some((form(id)?, form(secret)?))
}

fn is_hash(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `<prefix>_<43 base64url characters>` from 32 random bytes.
pub fn random_secret(prefix: &str) -> Result<String> {
    let mut bytes = [0u8; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| StoreError::Unavailable)?;
    Ok(format!("{prefix}_{}", URL_SAFE_NO_PAD.encode(bytes)))
}

fn bounded(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}

fn scopes_json(scopes: &[String]) -> Result<String> {
    let mut seen = Vec::new();
    for scope in scopes {
        if !SCOPES.contains(&scope.as_str()) || seen.contains(scope) {
            return Err(StoreError::Invalid);
        }
        seen.push(scope.clone());
    }
    if seen.is_empty() {
        return Err(StoreError::Invalid);
    }
    serde_json::to_string(&seen).map_err(|_| StoreError::Invalid)
}

fn json_strings(raw: &str) -> Vec<String> {
    serde_json::from_str(raw).unwrap_or_default()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthMethod {
    None,
    ClientSecretBasic,
    ClientSecretPost,
}

impl AuthMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::ClientSecretBasic => "client_secret_basic",
            Self::ClientSecretPost => "client_secret_post",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "none" => Some(Self::None),
            "client_secret_basic" => Some(Self::ClientSecretBasic),
            "client_secret_post" => Some(Self::ClientSecretPost),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Client {
    pub client_id: String,
    pub client_name: String,
    pub redirect_uris: Vec<String>,
    pub auth_method: AuthMethod,
    /// SHA-256 of the client secret; `None` for public clients.
    pub secret_hash: Option<String>,
}

/// A thread permission of a grant: every thread of the owner, or named ones.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Permission {
    All,
    Threads(Vec<String>),
}

impl Permission {
    fn to_json(&self) -> Result<String> {
        match self {
            Self::All => Ok("\"all\"".into()),
            Self::Threads(ids) if ids.iter().all(|id| bounded(id, 128)) => {
                serde_json::to_string(ids).map_err(|_| StoreError::Invalid)
            }
            Self::Threads(_) => Err(StoreError::Invalid),
        }
    }

    fn from_json(raw: &str) -> Self {
        if raw == "\"all\"" {
            Self::All
        } else {
            Self::Threads(json_strings(raw))
        }
    }

    pub fn allows(&self, thread: &str) -> bool {
        match self {
            Self::All => true,
            Self::Threads(ids) => ids.iter().any(|id| id == thread),
        }
    }
}

/// File authority is additional to the grant's message or observe permission.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum FilePermission {
    All,
    Threads(std::collections::BTreeSet<String>),
    #[default]
    None,
}

impl FilePermission {
    fn to_json(&self) -> Result<String> {
        match self {
            Self::All => Ok(r#""all""#.into()),
            Self::None => Ok("[]".into()),
            Self::Threads(ids) => serde_json::to_string(ids).map_err(|_| StoreError::Invalid),
        }
    }

    fn from_json(raw: &str) -> Self {
        if raw == r#""all""# {
            return Self::All;
        }
        match serde_json::from_str::<std::collections::BTreeSet<String>>(raw) {
            Ok(ids) if !ids.is_empty() => Self::Threads(ids),
            _ => Self::None,
        }
    }

    pub fn allows(&self, thread_id: &str) -> bool {
        match self {
            Self::All => true,
            Self::Threads(ids) => ids.contains(thread_id),
            Self::None => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grant {
    pub grant_id: String,
    pub owner_id: String,
    pub agent_id: String,
    pub client_id: String,
    pub client_name: String,
    pub observe: Permission,
    pub reply: Permission,
    pub message: Permission,
    pub files: FilePermission,
    pub whatsapp_read: Vec<String>,
    pub created_at_ms: i64,
    pub expires_at_ms: i64,
}

impl Grant {
    fn valid(&self) -> bool {
        self.agent_id == agent_id_for_client(&self.client_id)
            && self.grant_id == grant_id_for_agent(&self.agent_id)
            && bounded(&self.grant_id, 160)
            && bounded(&self.owner_id, 256)
            && bounded(&self.agent_id, 100)
            && bounded(&self.client_id, 2048)
            && bounded(&self.client_name, 80)
            && self.whatsapp_read.iter().all(|a| bounded(a, 64))
            && self.expires_at_ms > self.created_at_ms
    }
}

/// Grant ids and agent ids follow the client id; a metadata-document client
/// (an HTTPS URL) maps to a stable hash.
pub fn agent_id_for_client(client_id: &str) -> String {
    let plain = (1..=100).contains(&client_id.len())
        && client_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    if plain {
        client_id.to_owned()
    } else {
        format!("mcpdoc_{}", &secret_hash(client_id)[..24])
    }
}

pub fn grant_id_for_agent(agent_id: &str) -> String {
    format!("grant_{agent_id}")
}

/// What an authorization code was issued for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeRecord {
    pub client_id: String,
    pub grant_id: String,
    pub redirect_uri: String,
    pub code_challenge: String,
    pub resource: String,
    pub scopes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsentRecord {
    pub request: String,
    pub whatsapp_read: Vec<String>,
}

/// Raw token values returned once to the client; only their hashes persist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenPair {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_in_s: i64,
    pub scopes: Vec<String>,
}

/// The delegated-agent identity behind a valid access token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Principal {
    pub client_id: String,
    pub scopes: Vec<String>,
    pub grant: Grant,
}

/// Which grant permission a thread operation uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Observe,
    Reply,
    Message,
}

/// A conversation a grant reaches, with the thread id assistants know it by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BridgeConversation {
    pub conversation_id: String,
    pub thread_id: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Connection {
    pub grant_id: String,
    pub agent_id: String,
    pub client_name: String,
    pub created_at_ms: i64,
    pub expires_at_ms: i64,
}

/// What became of a renewal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Renewal {
    /// The end of the connection's access before and after.
    Renewed {
        previous_expires_at_ms: i64,
        expires_at_ms: i64,
    },
    /// Expired, revoked, unknown or replaced by a later approval.
    Ended,
    /// The client has no live refresh token: only a new sign-in helps.
    SignInNeeded,
}

fn grant_row(row: &SqliteRow) -> Grant {
    Grant {
        grant_id: row.get("grant_id"),
        owner_id: row.get("owner_id"),
        agent_id: row.get("agent_id"),
        client_id: row.get("client_id"),
        client_name: row.get("client_name"),
        observe: Permission::from_json(row.get("observe")),
        reply: Permission::from_json(row.get("reply")),
        message: Permission::from_json(row.get("message")),
        files: FilePermission::from_json(row.get("files")),
        whatsapp_read: json_strings(row.get("whatsapp_read")),
        created_at_ms: row.get("created_at_ms"),
        expires_at_ms: row.get("expires_at_ms"),
    }
}

const GRANT_COLUMNS: &str = "g.grant_id, g.owner_id, g.agent_id, g.client_id, g.client_name,
    g.observe, g.reply, g.message, g.whatsapp_read, g.files, g.created_at_ms, g.expires_at_ms";

async fn upsert_grant(tx: &mut sqlx::SqliteConnection, grant: &Grant) -> Result<()> {
    if !grant.valid() {
        return Err(StoreError::Invalid);
    }
    sqlx::query(
        "INSERT INTO delegated_agent_grants
            (grant_id, owner_id, agent_id, client_id, client_name, issuer, auth_method,
             observe, reply, message, whatsapp_read, files, origin, created_at_ms, expires_at_ms,
             revoked_at_ms)
         VALUES (?, ?, ?, ?, ?, 'orkestr', 'orkestr-oauth', ?, ?, ?, ?, ?, 'consent', ?, ?, NULL)
         ON CONFLICT (grant_id) DO UPDATE SET
            owner_id = excluded.owner_id, agent_id = excluded.agent_id,
            client_id = excluded.client_id, client_name = excluded.client_name,
            observe = excluded.observe, reply = excluded.reply, message = excluded.message,
            whatsapp_read = excluded.whatsapp_read, files = excluded.files, origin = 'consent',
            created_at_ms = excluded.created_at_ms, expires_at_ms = excluded.expires_at_ms,
            revoked_at_ms = NULL",
    )
    .bind(&grant.grant_id)
    .bind(&grant.owner_id)
    .bind(&grant.agent_id)
    .bind(&grant.client_id)
    .bind(&grant.client_name)
    .bind(grant.observe.to_json()?)
    .bind(grant.reply.to_json()?)
    .bind(grant.message.to_json()?)
    .bind(serde_json::to_string(&grant.whatsapp_read).map_err(|_| StoreError::Invalid)?)
    .bind(grant.files.to_json()?)
    .bind(grant.created_at_ms)
    .bind(grant.expires_at_ms)
    .execute(&mut *tx)
    .await
    .map_err(|_| StoreError::Conflict)?;
    Ok(())
}

async fn issue_code(
    tx: &mut sqlx::SqliteConnection,
    record: &CodeRecord,
    now_ms: i64,
) -> Result<String> {
    let scopes = scopes_json(&record.scopes)?;
    if !bounded(&record.redirect_uri, 2048)
        || !(43..=128).contains(&record.code_challenge.len())
        || !bounded(&record.resource, 2048)
    {
        return Err(StoreError::Invalid);
    }
    let code = random_secret("mca")?;
    sqlx::query("DELETE FROM mcp_oauth_codes WHERE expires_at_ms <= ?")
        .bind(now_ms)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    let inserted = sqlx::query(
        "INSERT INTO mcp_oauth_codes
            (code_hash, client_id, grant_id, redirect_uri, code_challenge, resource, scopes, expires_at_ms)
         SELECT ?, ?, g.grant_id, ?, ?, ?, ?, ?
           FROM delegated_agent_grants g
          WHERE g.grant_id = ? AND g.client_id = ? AND g.revoked_at_ms IS NULL
            AND g.expires_at_ms > ?",
    )
    .bind(secret_hash(&code))
    .bind(&record.client_id)
    .bind(&record.redirect_uri)
    .bind(&record.code_challenge)
    .bind(&record.resource)
    .bind(scopes)
    .bind(now_ms + CODE_TTL_MS)
    .bind(&record.grant_id)
    .bind(&record.client_id)
    .bind(now_ms)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    if inserted.rows_affected() != 1 {
        return Err(StoreError::NotFound);
    }
    Ok(code)
}

impl Store {
    /// When Core's WhatsApp record of `account` begins, in Unix milliseconds:
    /// its newest cut from the previous transport. `None` without a cut, and
    /// while Core does not own the route or has no session that intake accepts:
    /// a rollback keeps the cut, but new messages no longer reach Core. The
    /// oldest stored message is no substitute, because an earlier cut that was
    /// rolled back leaves messages before a gap.
    pub async fn mcp_whatsapp_records_since(&self, account: &str) -> Result<Option<i64>> {
        sqlx::query_scalar(
            "SELECT max(c.cut_generation) FROM whatsapp_export_cuts c
             JOIN whatsapp_sender_accounts s USING(account_id)
             JOIN whatsapp_transport_accounts t USING(account_id)
             WHERE c.account_id=? AND s.owner_kind='core' AND t.enabled=1 AND t.session_active=1",
        )
        .bind(account)
        .fetch_one(&self.pool)
        .await
        .map_err(db)
    }

    /// The installation's owner; `owners` holds at most one row.
    pub async fn mcp_single_owner(&self) -> Result<Option<String>> {
        sqlx::query_scalar("SELECT id FROM owners LIMIT 1")
            .fetch_optional(&self.pool)
            .await
            .map_err(db)
    }

    /// Register a dynamic client. Evicts the oldest registered clients beyond
    /// [`MAX_CLIENTS`].
    pub async fn mcp_register_client(&self, client: &Client, now_ms: i64) -> Result<()> {
        let uris = &client.redirect_uris;
        if !bounded(&client.client_id, 100)
            || !bounded(&client.client_name, 80)
            || !(1..=5).contains(&uris.len())
            || !uris.iter().all(|uri| bounded(uri, 2048))
            || (client.auth_method == AuthMethod::None) != client.secret_hash.is_none()
            || !client.secret_hash.as_deref().is_none_or(is_hash)
        {
            return Err(StoreError::Invalid);
        }
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        sqlx::query(
            "INSERT INTO mcp_oauth_clients
                (client_id, client_name, redirect_uris, auth_method, secret_hash, origin, created_at_ms)
             VALUES (?, ?, ?, ?, ?, 'registered', ?)",
        )
        .bind(&client.client_id)
        .bind(&client.client_name)
        .bind(serde_json::to_string(uris).map_err(|_| StoreError::Invalid)?)
        .bind(client.auth_method.as_str())
        .bind(&client.secret_hash)
        .bind(now_ms)
        .execute(&mut *tx)
        .await
        .map_err(|_| StoreError::Conflict)?;
        sqlx::query(
            "DELETE FROM mcp_oauth_clients WHERE client_id IN (
                SELECT client_id FROM mcp_oauth_clients
                 ORDER BY created_at_ms DESC, rowid DESC LIMIT -1 OFFSET ?)",
        )
        .bind(MAX_CLIENTS)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)
    }

    pub async fn mcp_client(&self, client_id: &str) -> Result<Option<Client>> {
        let row = sqlx::query(
            "SELECT client_id, client_name, redirect_uris, auth_method, secret_hash
               FROM mcp_oauth_clients WHERE client_id = ?",
        )
        .bind(client_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        Ok(row.map(|row| Client {
            client_id: row.get("client_id"),
            client_name: row.get("client_name"),
            redirect_uris: json_strings(row.get("redirect_uris")),
            auth_method: AuthMethod::parse(row.get("auth_method")).unwrap_or(AuthMethod::None),
            secret_hash: row.get("secret_hash"),
        }))
    }

    /// Store a consent shown to the signed-in owner; the id is single use and
    /// bound to that owner session.
    pub async fn mcp_save_consent(
        &self,
        consent_id: &str,
        owner_id: &str,
        session: &str,
        request: &str,
        whatsapp_read: &[String],
        now_ms: i64,
    ) -> Result<()> {
        if consent_id.is_empty() || session.is_empty() || request.len() > 8192 {
            return Err(StoreError::Invalid);
        }
        sqlx::query("DELETE FROM mcp_oauth_consents WHERE expires_at_ms <= ?")
            .bind(now_ms)
            .execute(&self.pool)
            .await
            .map_err(db)?;
        sqlx::query(
            "INSERT INTO mcp_oauth_consents
                (consent_hash, owner_id, session_hash, request, whatsapp_read, expires_at_ms)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(secret_hash(consent_id))
        .bind(owner_id)
        .bind(secret_hash(session))
        .bind(request)
        .bind(serde_json::to_string(whatsapp_read).map_err(|_| StoreError::Invalid)?)
        .bind(now_ms + CONSENT_TTL_MS)
        .execute(&self.pool)
        .await
        .map_err(|_| StoreError::Invalid)?;
        Ok(())
    }

    /// Consume a consent id. It is removed whether or not it matches, so it
    /// can be decided once only. Deciding one also removes the owner's other
    /// open consents for that client: an older page cannot undo the decision.
    pub async fn mcp_take_consent(
        &self,
        consent_id: &str,
        owner_id: &str,
        session: &str,
        now_ms: i64,
    ) -> Result<Option<ConsentRecord>> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let row = sqlx::query(
            "DELETE FROM mcp_oauth_consents WHERE consent_hash = ?
             RETURNING owner_id, session_hash, request, whatsapp_read, expires_at_ms",
        )
        .bind(secret_hash(consent_id))
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let record = row
            .filter(|row| {
                row.get::<&str, _>("owner_id") == owner_id
                    && bool::from(
                        row.get::<&str, _>("session_hash")
                            .as_bytes()
                            .ct_eq(secret_hash(session).as_bytes()),
                    )
                    && row.get::<i64, _>("expires_at_ms") > now_ms
            })
            .map(|row| ConsentRecord {
                request: row.get("request"),
                whatsapp_read: json_strings(row.get("whatsapp_read")),
            });
        if let Some(record) = &record {
            sqlx::query(
                "DELETE FROM mcp_oauth_consents WHERE owner_id = ?
                    AND json_extract(request, '$.client_id') = json_extract(?, '$.client_id')",
            )
            .bind(owner_id)
            .bind(&record.request)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        }
        tx.commit().await.map_err(db)?;
        Ok(record)
    }

    /// Store the approved grant and its authorization code together: without
    /// a code the earlier grant stays as it was. Returns the raw code.
    pub async fn mcp_approve(
        &self,
        grant: &Grant,
        record: &CodeRecord,
        now_ms: i64,
    ) -> Result<String> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        upsert_grant(&mut tx, grant).await?;
        let code = issue_code(&mut tx, record, now_ms).await?;
        tx.commit().await.map_err(db)?;
        Ok(code)
    }

    /// Create or replace the owner's grant for one agent after consent. The
    /// grant id is stable per agent, so earlier tokens follow the new expiry.
    pub async fn mcp_upsert_grant(&self, grant: &Grant) -> Result<()> {
        let mut conn = self.pool.acquire().await.map_err(db)?;
        upsert_grant(&mut conn, grant).await
    }

    /// Store an authorization code for a live grant. Returns the raw code.
    pub async fn mcp_issue_code(&self, record: &CodeRecord, now_ms: i64) -> Result<String> {
        let mut conn = self.pool.acquire().await.map_err(db)?;
        issue_code(&mut conn, record, now_ms).await
    }

    /// Consume an authorization code. It is removed on first presentation;
    /// an expired code returns nothing.
    pub async fn mcp_take_code(&self, code: &str, now_ms: i64) -> Result<Option<CodeRecord>> {
        let row = sqlx::query(
            "DELETE FROM mcp_oauth_codes WHERE code_hash = ?
             RETURNING client_id, grant_id, redirect_uri, code_challenge, resource, scopes, expires_at_ms",
        )
        .bind(secret_hash(code))
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        Ok(row
            .filter(|row| row.get::<i64, _>("expires_at_ms") > now_ms)
            .map(|row| CodeRecord {
                client_id: row.get("client_id"),
                grant_id: row.get("grant_id"),
                redirect_uri: row.get("redirect_uri"),
                code_challenge: row.get("code_challenge"),
                resource: row.get("resource"),
                scopes: json_strings(row.get("scopes")),
            }))
    }

    /// Issue an access and refresh token for a live grant. Both expire no
    /// later than the grant.
    pub async fn mcp_issue_tokens(
        &self,
        client_id: &str,
        grant_id: &str,
        resource: &str,
        scopes: &[String],
        now_ms: i64,
    ) -> Result<TokenPair> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let pair = issue_pair(&mut tx, client_id, grant_id, resource, scopes, now_ms, None).await?;
        tx.commit().await.map_err(db)?;
        Ok(pair)
    }

    /// Rotate a refresh token and retain its spent hash. Reuse by the same
    /// client revokes the family, including tokens issued by a later rotation.
    pub async fn mcp_refresh(
        &self,
        refresh_token: &str,
        client_id: &str,
        now_ms: i64,
    ) -> Result<Option<TokenPair>> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let hash = secret_hash(refresh_token);
        let row = sqlx::query(
            "SELECT grant_id, resource, scopes, family_id, status, expires_at_ms
               FROM mcp_oauth_tokens
              WHERE token_hash = ? AND client_id = ? AND kind = 'refresh'",
        )
        .bind(&hash)
        .bind(client_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let Some(row) = row else {
            return Ok(None);
        };
        let family = row.get::<&str, _>("family_id");
        match row.get::<&str, _>("status") {
            "spent" => {
                revoke_family(&mut tx, family).await?;
                tx.commit().await.map_err(db)?;
                return Ok(None);
            }
            "active" if row.get::<i64, _>("expires_at_ms") > now_ms => {}
            _ => return Ok(None),
        }
        sqlx::query("UPDATE mcp_oauth_tokens SET status = 'spent' WHERE token_hash = ?")
            .bind(hash)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        let scopes = json_strings(row.get("scopes"));
        let pair = match issue_pair(
            &mut tx,
            client_id,
            row.get("grant_id"),
            row.get("resource"),
            &scopes,
            now_ms,
            Some(family),
        )
        .await
        {
            Ok(pair) => pair,
            Err(StoreError::NotFound) => {
                // The grant is gone: the presented token stays consumed.
                tx.commit().await.map_err(db)?;
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        tx.commit().await.map_err(db)?;
        Ok(Some(pair))
    }

    /// Revoke a token issued to the authenticated client. An unknown token
    /// and a token issued to another client get the same response.
    pub async fn mcp_revoke_token(&self, token: &str, client_id: &str) -> Result<()> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let hash = secret_hash(token);
        let row = sqlx::query(
            "SELECT kind, family_id FROM mcp_oauth_tokens WHERE token_hash = ? AND client_id = ?",
        )
        .bind(&hash)
        .bind(client_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        if let Some(row) = row {
            if row.get::<&str, _>("kind") == "refresh" {
                revoke_family(&mut tx, row.get("family_id")).await?;
            } else {
                sqlx::query("UPDATE mcp_oauth_tokens SET status = 'revoked' WHERE token_hash = ?")
                    .bind(hash)
                    .execute(&mut *tx)
                    .await
                    .map_err(db)?;
            }
        }
        tx.commit().await.map_err(db)
    }

    /// Resolve a bearer for `resource`. Nothing is cached: a revoked, expired
    /// or replaced grant takes effect on the next request.
    pub async fn mcp_principal(
        &self,
        access_token: &str,
        resource: &str,
        now_ms: i64,
    ) -> Result<Option<Principal>> {
        let mut conn = self.pool.acquire().await.map_err(db)?;
        principal_on(&mut conn, access_token, resource, now_ms).await
    }

    /// The conversations a grant reaches for one permission: only the grant
    /// owner's conversations that are neither hidden nor archived. `all` means
    /// all of that set, a list means the listed threads within it.
    pub async fn mcp_bridge_conversations(
        &self,
        grant: &Grant,
        access: Access,
    ) -> Result<Vec<BridgeConversation>> {
        let mut conn = self.pool.acquire().await.map_err(db)?;
        bridge_conversations_on(&mut conn, grant, access).await
    }

    /// The thread id of the conversation `id` names, else `id` as given. An id
    /// that is a thread id stays that thread's. It checks no permission.
    pub async fn mcp_thread_id(&self, owner_id: &str, id: &str) -> Result<String> {
        let thread: Option<String> = sqlx::query_scalar(&format!(
            "SELECT thread_id FROM {THREADS}
              WHERE owner_id = ?1 AND (thread_id = ?2 OR conversation_id = ?2)
              ORDER BY thread_id <> ?2 LIMIT 1"
        ))
        .bind(owner_id)
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        Ok(thread.unwrap_or_else(|| id.to_owned()))
    }

    /// One conversation of [`Store::mcp_bridge_conversations`], named by its
    /// thread id or its conversation id.
    pub async fn mcp_bridge_conversation(
        &self,
        grant: &Grant,
        access: Access,
        thread: &str,
    ) -> Result<Option<BridgeConversation>> {
        let mut listed = self.mcp_bridge_conversations(grant, access).await?;
        let index = listed
            .iter()
            .position(|c| c.thread_id == thread)
            .or_else(|| listed.iter().position(|c| c.conversation_id == thread));
        Ok(index.map(|index| listed.swap_remove(index)))
    }

    /// The owner's live connections, newest first.
    pub async fn mcp_connections(&self, owner_id: &str, now_ms: i64) -> Result<Vec<Connection>> {
        let rows = sqlx::query(
            "SELECT grant_id, agent_id, client_name, created_at_ms, expires_at_ms
               FROM delegated_agent_grants
              WHERE owner_id = ? AND revoked_at_ms IS NULL AND expires_at_ms > ?
              ORDER BY created_at_ms DESC, grant_id",
        )
        .bind(owner_id)
        .bind(now_ms)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(rows
            .iter()
            .map(|row| Connection {
                grant_id: row.get("grant_id"),
                agent_id: row.get("agent_id"),
                client_name: row.get("client_name"),
                created_at_ms: row.get("created_at_ms"),
                expires_at_ms: row.get("expires_at_ms"),
            })
            .collect())
    }

    /// Give one of the owner's live connections the full grant lifetime from
    /// now. Its permissions, tokens and origin stay as they are. Its live
    /// refresh tokens get their full lifetime too; without one the client
    /// could not stay connected, so nothing changes. `created_at_ms` names the
    /// approval the owner saw: a reconnect keeps the grant id. The clock is
    /// read under the write lock, so a grant that ends while this waits for
    /// the lock is not revived.
    pub async fn mcp_renew_connection(
        &self,
        owner_id: &str,
        grant_id: &str,
        created_at_ms: i64,
        clock: impl FnOnce() -> i64,
    ) -> Result<Renewal> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let now_ms = clock();
        let old: Option<i64> = sqlx::query_scalar(
            "SELECT expires_at_ms FROM delegated_agent_grants
              WHERE grant_id = ? AND owner_id = ? AND created_at_ms = ?
                AND revoked_at_ms IS NULL AND expires_at_ms > ?",
        )
        .bind(grant_id)
        .bind(owner_id)
        .bind(created_at_ms)
        .bind(now_ms)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let Some(old) = old else {
            return Ok(Renewal::Ended);
        };
        let expires = old.max(now_ms + GRANT_TTL_MS);
        let refresh_tokens = sqlx::query(
            "UPDATE mcp_oauth_tokens SET expires_at_ms = max(expires_at_ms, ?)
              WHERE grant_id = ? AND kind = 'refresh' AND status = 'active' AND expires_at_ms > ?",
        )
        .bind(now_ms + REFRESH_TTL_MS)
        .bind(grant_id)
        .bind(now_ms)
        .execute(&mut *tx)
        .await
        .map_err(db)?
        .rows_affected();
        if refresh_tokens == 0 {
            return Ok(Renewal::SignInNeeded);
        }
        sqlx::query("UPDATE delegated_agent_grants SET expires_at_ms = ? WHERE grant_id = ?")
            .bind(expires)
            .bind(grant_id)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(Renewal::Renewed {
            previous_expires_at_ms: old,
            expires_at_ms: expires,
        })
    }

    /// Revoke one of the owner's connections: the grant is marked revoked and
    /// its codes are removed and its tokens tombstoned in the same transaction.
    pub async fn mcp_revoke_connection(
        &self,
        owner_id: &str,
        grant_id: &str,
        now_ms: i64,
    ) -> Result<bool> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let revoked = sqlx::query(
            "UPDATE delegated_agent_grants SET revoked_at_ms = ?
              WHERE grant_id = ? AND owner_id = ? AND revoked_at_ms IS NULL",
        )
        .bind(now_ms)
        .bind(grant_id)
        .bind(owner_id)
        .execute(&mut *tx)
        .await
        .map_err(db)?
        .rows_affected()
            == 1;
        if revoked {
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
        tx.commit().await.map_err(db)?;
        Ok(revoked)
    }
}

async fn principal_on(
    conn: &mut sqlx::SqliteConnection,
    access_token: &str,
    resource: &str,
    now_ms: i64,
) -> Result<Option<Principal>> {
    let row = sqlx::query(&format!(
            "SELECT t.client_id AS token_client, t.scopes, {GRANT_COLUMNS}
               FROM mcp_oauth_tokens t
               JOIN delegated_agent_grants g ON g.grant_id = t.grant_id
               JOIN owners o ON o.id = g.owner_id
              WHERE t.token_hash = ? AND t.kind = 'access' AND t.resource = ?
                AND t.status = 'active' AND t.expires_at_ms > ? AND g.revoked_at_ms IS NULL AND g.expires_at_ms > ?
                AND g.client_id = t.client_id AND g.issuer = 'orkestr'
                AND g.auth_method = 'orkestr-oauth'"
        ))
        .bind(secret_hash(access_token))
        .bind(resource)
        .bind(now_ms)
        .bind(now_ms)
        .fetch_optional(conn)
        .await
        .map_err(db)?;
    // As in V1, the principal's agent id must be the grant's.
    Ok(row
        .map(|row| Principal {
            client_id: row.get("token_client"),
            scopes: json_strings(row.get("scopes")),
            grant: grant_row(&row),
        })
        .filter(|p| p.grant.agent_id == agent_id_for_client(&p.client_id)))
}

/// Every conversation with the thread id assistants know it by, to use as
/// `FROM {THREADS} l`: its V1 thread (from lineage, or from the provision of a
/// WhatsApp chat created for one), else its own id. A chat created on Core has
/// no V1 thread; its provision names the WhatsApp binding (`whatsapp-core:`).
/// A chat whose WhatsApp group now belongs to another conversation is only the
/// leftover of its setup and stays out.
const THREADS: &str = "(
    SELECT d.owner_id, d.conversation_id, o.source_parent_thread_id,
           coalesce(o.source_thread_id,
                    CASE WHEN p.v1_thread_id NOT LIKE 'whatsapp-core:%' THEN p.v1_thread_id END,
                    d.conversation_id) AS thread_id
      FROM conversation_directory d
      LEFT JOIN conversation_lineage o
        ON o.owner_id = d.owner_id AND o.conversation_id = d.conversation_id
      LEFT JOIN whatsapp_chat_provisions p
        ON p.owner_id = d.owner_id AND p.conversation_id = d.conversation_id
     WHERE o.conversation_id IS NOT NULL
        OR NOT EXISTS (SELECT 1 FROM whatsapp_ingress_bindings b
                        WHERE b.owner_id = d.owner_id AND b.chat_id = p.chat_id
                          AND b.conversation_id <> d.conversation_id AND b.state <> 'revoked'))";

async fn bridge_conversations_on(
    conn: &mut sqlx::SqliteConnection,
    grant: &Grant,
    access: Access,
) -> Result<Vec<BridgeConversation>> {
    let rows = sqlx::query(&format!(
        "{UNLISTED_CONVERSATIONS}
             SELECT d.conversation_id, l.thread_id, d.name
               FROM conversation_directory d
               JOIN {THREADS} l
                 ON l.owner_id = d.owner_id AND l.conversation_id = d.conversation_id
              WHERE d.owner_id = ?1
                AND NOT EXISTS (SELECT 1 FROM unlisted WHERE id = d.conversation_id)
              ORDER BY d.row_sequence",
    ))
    .bind(&grant.owner_id)
    .fetch_all(conn)
    .await
    .map_err(db)?;
    let permission = match access {
        Access::Observe => &grant.observe,
        Access::Reply => &grant.reply,
        Access::Message => &grant.message,
    };
    Ok(rows
        .iter()
        .map(|row| BridgeConversation {
            conversation_id: row.get("conversation_id"),
            thread_id: row.get("thread_id"),
            name: row.get("name"),
        })
        .filter(|c| permission.allows(&c.thread_id) || permission.allows(&c.conversation_id))
        .collect())
}

async fn revoke_family(tx: &mut sqlx::SqliteConnection, family_id: &str) -> Result<()> {
    sqlx::query("UPDATE mcp_oauth_tokens SET status = 'revoked' WHERE family_id = ?")
        .bind(family_id)
        .execute(tx)
        .await
        .map_err(db)?;
    Ok(())
}

async fn issue_pair(
    tx: &mut sqlx::SqliteConnection,
    client_id: &str,
    grant_id: &str,
    resource: &str,
    scopes: &[String],
    now_ms: i64,
    family_id: Option<&str>,
) -> Result<TokenPair> {
    let scopes_value = scopes_json(scopes)?;
    if !bounded(client_id, 2048) || !bounded(resource, 2048) {
        return Err(StoreError::Invalid);
    }
    let grant_expiry: Option<i64> = sqlx::query_scalar(
        "SELECT expires_at_ms FROM delegated_agent_grants
          WHERE grant_id = ? AND client_id = ? AND revoked_at_ms IS NULL AND expires_at_ms > ?",
    )
    .bind(grant_id)
    .bind(client_id)
    .bind(now_ms)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    let Some(grant_expiry) = grant_expiry else {
        return Err(StoreError::NotFound);
    };
    let access = random_secret("mat")?;
    let refresh = random_secret("mrt")?;
    let refresh_hash = secret_hash(&refresh);
    let family_id = family_id.unwrap_or(&refresh_hash);
    let access_expiry = (now_ms + ACCESS_TTL_MS).min(grant_expiry);
    for (kind, token, expiry) in [
        ("access", &access, access_expiry),
        (
            "refresh",
            &refresh,
            (now_ms + REFRESH_TTL_MS).min(grant_expiry),
        ),
    ] {
        sqlx::query(
            "INSERT INTO mcp_oauth_tokens
                (token_hash, kind, client_id, grant_id, resource, scopes, origin, expires_at_ms, family_id)
             VALUES (?, ?, ?, ?, ?, ?, 'issued', ?, ?)",
        )
        .bind(secret_hash(token))
        .bind(kind)
        .bind(client_id)
        .bind(grant_id)
        .bind(resource)
        .bind(&scopes_value)
        .bind(expiry)
        .bind(family_id)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    }
    Ok(TokenPair {
        access_token: access,
        refresh_token: refresh,
        expires_in_s: (access_expiry - now_ms) / 1000,
        scopes: scopes.to_vec(),
    })
}
