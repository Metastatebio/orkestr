//! Core-owned OAuth 2.1 authorization server for remote MCP clients.
//!
//! Off until `mcp-oauth.json` exists in the Core home; every route answers 404
//! while off. Routes:
//!
//! - [`AS_METADATA`] and [`RESOURCE_METADATA`]: RFC 8414 and RFC 9728 metadata.
//! - [`REGISTER`]: dynamic client registration (RFC 7591).
//! - [`AUTHORIZE`]: sends the browser to [`CONSENT`], where the owner session
//!   cookie applies. The consent page carries a one-time consent id bound to
//!   that session; [`DECIDE`] uses it, creates or replaces the grant and answers
//!   the client's redirect with a single-use code and `iss`.
//! - [`TOKEN`]: PKCE (S256) code exchange and refresh-token rotation.
//! - [`REVOKE`]: RFC 7009 revocation.
//! - [`CONNECTIONS`]: the owner's connections and their revocation, as JSON
//!   for API callers or, for a browser asking for HTML, as an owner page whose
//!   Disconnect buttons post to [`REVOKE_FORM`]. There the owner also makes a
//!   voice key for one device, through [`VOICE_KEY_FORM`].
//!
//! Clients are registered ones or Client ID Metadata Documents (public PKCE
//! clients only). Redirect URIs must be HTTPS on the configured hosts. Codes,
//! tokens, secrets, consent ids and sessions are stored only as hashes, and
//! every token ends with its grant.
pub(crate) mod bridge;
mod client_metadata;
pub(crate) mod counters;
#[cfg(test)]
mod tests;

use crate::{AppState, Error};
use axum::{
    body::Bytes,
    extract::{Path, RawQuery, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use client_metadata::{ClientMetadata, PublicFetch};
use orkestr_v2_application::StoreError;
use orkestr_v2_store_sqlite::mcp_oauth::{
    self as oauth, agent_id_for_client, grant_id_for_agent, AuthMethod, Client, CodeRecord,
    FilePermission, Grant, Permission,
};
use percent_encoding::{percent_decode_str, utf8_percent_encode, NON_ALPHANUMERIC};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(crate) const AS_METADATA: &str = "/.well-known/oauth-authorization-server";
pub(crate) const RESOURCE_METADATA: &str = "/.well-known/oauth-protected-resource";
pub(crate) const RESOURCE_METADATA_MCP: &str = "/.well-known/oauth-protected-resource/mcp";
pub(crate) const REGISTER: &str = "/mcp-oauth/register";
pub(crate) const AUTHORIZE: &str = "/mcp-oauth/authorize";
pub(crate) const CONSENT: &str = "/api/v2/mcp-oauth/authorize";
pub(crate) const DECIDE: &str = "/api/v2/mcp-oauth/decide";
pub(crate) const TOKEN: &str = "/mcp-oauth/token";
pub(crate) const REVOKE: &str = "/mcp-oauth/revoke";
pub(crate) const CONNECTIONS: &str = "/api/v2/mcp-oauth/connections";
const REVOKE_CONNECTION: &str = "/api/v2/mcp-oauth/connections/{grant}/revoke";
pub(crate) const REVOKE_FORM: &str = "/api/v2/mcp-oauth/connections/revoke";
pub(crate) const VOICE_KEY_FORM: &str = "/api/v2/mcp-oauth/voice-key";

pub(crate) fn disabled_route(state: &AppState, request: &axum::extract::Request) -> bool {
    runtime(state).is_none()
        && request
            .extensions()
            .get::<axum::extract::MatchedPath>()
            .is_some_and(|path| {
                matches!(
                    path.as_str(),
                    bridge::PATH
                        | bridge::UPLOAD
                        | bridge::UPLOADS
                        | bridge::DOWNLOAD
                        | bridge::DOWNLOADS
                        | AS_METADATA
                        | RESOURCE_METADATA
                        | RESOURCE_METADATA_MCP
                        | REGISTER
                        | AUTHORIZE
                        | CONSENT
                        | DECIDE
                        | TOKEN
                        | REVOKE
                        | CONNECTIONS
                        | REVOKE_CONNECTION
                        | REVOKE_FORM
                        | VOICE_KEY_FORM
                        | bridge::VOICE_TURN
                        | bridge::VOICE_ANSWER
                        | bridge::VOICE_LATEST
                        | bridge::VOICE_PUSH
                        | bridge::VOICE_TODAY
                )
            })
}
/// The voice app signs in as one of these two: client id and device.
const VOICE_CLIENTS: [(&str, &str); 2] = [
    ("orkestr-voice-iphone", "iPhone"),
    ("orkestr-voice-watch", "Apple Watch"),
];
/// The app's own address. Another app that takes it lacks the PKCE verifier.
const VOICE_RETURN: &str = "com.orkestr.hush:/signed-in";
const TOO_MANY_KEYS: &str = "You have 16 voice keys. Disconnect one first.";
const VOICE_RIGHTS: &str = "It reads your chats, except restricted and archived ones, and the \
Inbox entries that need you, and can leave notes in the chats for you. It approves nothing.";

fn voice_device(client_id: &str) -> Option<&'static str> {
    let mut clients = VOICE_CLIENTS.iter();
    Some(clients.find(|(id, _)| *id == client_id)?.1)
}

const CONFIG_FILE: &str = "mcp-oauth.json";
const MAX_QUERY: usize = 8 * 1024;
const METADATA_TTL: Duration = Duration::from_secs(60 * 60);
const SUPPORTED_AUTH: [&str; 3] = ["none", "client_secret_basic", "client_secret_post"];
const PAGE_POLICY: &str =
    "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'; base-uri 'none'";

pub(crate) fn router() -> Router<AppState> {
    Router::new()
        .route(AS_METADATA, get(as_metadata))
        .route(RESOURCE_METADATA, get(resource_metadata))
        .route(RESOURCE_METADATA_MCP, get(resource_metadata))
        .route(REGISTER, post(register))
        .route(AUTHORIZE, get(authorize))
        .route(CONSENT, get(consent))
        .route(DECIDE, post(decide))
        .route(TOKEN, post(token))
        .route(REVOKE, post(revoke))
        .route(CONNECTIONS, get(connections))
        .route(REVOKE_CONNECTION, post(revoke_connection))
        .route(REVOKE_FORM, post(revoke_form))
        .route(VOICE_KEY_FORM, post(voice_key_form))
        .merge(bridge::router())
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    /// External HTTPS issuer and resource origin when the edge terminates TLS
    /// under a different host from Core's configured browser origin.
    #[serde(default)]
    pub public_origin: Option<String>,
    /// Hosts (and their subdomains) redirect URIs may use over HTTPS.
    #[serde(default = "default_hosts")]
    pub redirect_hosts: Vec<String>,
    /// Admit `http://127.0.0.1` and `http://localhost` redirects (any port).
    #[serde(default)]
    pub allow_loopback: bool,
    /// Hosts a file parameter's download URL may name: `*.name` for the hosts
    /// below a name, else one exact host.
    #[serde(default = "default_file_hosts")]
    pub file_hosts: Vec<String>,
    /// Not used any more. The Host's config tool may still write it.
    #[serde(default)]
    pub connector_files_socket: Option<std::path::PathBuf>,
    /// Grants name this account only as `orkestr`. Before changing it,
    /// disconnect every assistant with WhatsApp access.
    #[serde(default)]
    pub whatsapp_account_id: Option<String>,
    #[serde(default)]
    pub whatsapp_ref_key: Option<String>,
    #[serde(default)]
    pub german_whatsapp: Option<bridge::GermanConfig>,
}

fn default_hosts() -> Vec<String> {
    vec!["chatgpt.com".into(), "chat.openai.com".into()]
}

/// Where ChatGPT keeps the files of a conversation (OpenAI help 9247338), and
/// the Azure storage it names in tool calls. That name carries the region.
fn default_file_hosts() -> Vec<String> {
    [
        "files.openai.com",
        "*.oaiusercontent.com",
        "*.blob.core.windows.net",
    ]
    .map(Into::into)
    .into()
}

pub struct McpOAuth {
    config: Config,
    links: bridge::Links<bridge::Upload>,
    downloads: bridge::Links<bridge::Download>,
    metadata: Arc<dyn ClientMetadata>,
    documents: Mutex<HashMap<String, (Client, Instant)>>,
}

impl McpOAuth {
    pub(crate) fn new(config: Config, metadata: Arc<dyn ClientMetadata>) -> Self {
        Self {
            config,
            links: Default::default(),
            downloads: Default::default(),
            metadata,
            documents: Mutex::default(),
        }
    }
}

#[derive(Clone, Default)]
pub enum Slot {
    #[default]
    Off,
    On(Arc<McpOAuth>),
    Refused(&'static str),
}

impl Slot {
    pub(crate) fn load(home: &std::path::Path) -> Self {
        let path = home.join(CONFIG_FILE);
        let Ok(raw) = std::fs::read(&path) else {
            return Self::Off;
        };
        match serde_json::from_slice::<Config>(&raw) {
            Ok(config)
                if config.redirect_hosts.iter().all(|h| valid_host(h))
                    && config
                        .file_hosts
                        .iter()
                        .all(|h| valid_host(h.strip_prefix("*.").unwrap_or(h)))
                    && config
                        .public_origin
                        .as_deref()
                        .is_none_or(valid_public_origin)
                    && config
                        .connector_files_socket
                        .as_ref()
                        .is_none_or(|path| path.is_absolute())
                    && config
                        .german_whatsapp
                        .as_ref()
                        .is_none_or(bridge::GermanConfig::valid)
                    && config.whatsapp_ref_key.as_ref().is_none_or(|key| {
                        key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit())
                    }) =>
            {
                Self::On(Arc::new(McpOAuth::new(config, Arc::new(PublicFetch))))
            }
            _ => Self::Refused("mcp_oauth_config_invalid"),
        }
    }

    pub(crate) fn status(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::On(_) => "on",
            Self::Refused(reason) => reason,
        }
    }
}

fn valid_public_origin(value: &str) -> bool {
    reqwest::Url::parse(value)
        .is_ok_and(|url| url.scheme() == "https" && url.origin().ascii_serialization() == value)
}

fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn runtime(state: &AppState) -> Option<Arc<McpOAuth>> {
    match &state.mcp_oauth {
        Slot::On(runtime) => Some(runtime.clone()),
        _ => None,
    }
}

fn base(state: &AppState) -> String {
    let public_origin = match &state.mcp_oauth {
        Slot::On(runtime) => runtime.config.public_origin.as_deref(),
        _ => None,
    };
    public_origin
        .unwrap_or_else(|| state.origin.trim_end_matches('/'))
        .to_owned()
}

pub(crate) fn resource_url(state: &AppState) -> String {
    format!("{}/mcp", base(state))
}

fn not_found() -> Response {
    Error(StatusCode::NOT_FOUND, "not_found", "Endpoint not found").into_response()
}

fn oauth_error(status: StatusCode, error: &str, description: &str) -> Response {
    let mut response = (
        status,
        Json(json!({"error": error, "error_description": description})),
    )
        .into_response();
    response
        .headers_mut()
        .insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    response
}

fn escape(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '&' => "&amp;".into(),
            '<' => "&lt;".into(),
            '>' => "&gt;".into(),
            '"' => "&quot;".into(),
            '\'' => "&#39;".into(),
            c => c.to_string(),
        })
        .collect()
}

fn page(status: StatusCode, title: &str, body: &str, form_action: &str) -> Response {
    let text = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>{title}</title><style>body{{font:16px/1.5 system-ui,sans-serif;max-width:34rem;margin:3rem auto;padding:0 1rem}}button{{font:inherit;padding:.6rem 1.2rem;margin-right:.6rem}}li{{margin:.3rem 0}}</style></head><body><h1>{title}</h1>{body}</body></html>",
        title = escape(title),
    );
    let mut response = (status, text).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_str(&format!("{PAGE_POLICY}; form-action {form_action}"))
            .expect("form-action sources are static keywords or serialized HTTP origins"),
    );
    // Under `no-referrer` browsers post a page's own forms with `Origin: null`,
    // which the guard refuses.
    let referrer = if form_action == "'none'" {
        "no-referrer"
    } else {
        "same-origin"
    };
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static(referrer));
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    response
}

fn message(status: StatusCode, title: &str, text: &str) -> Response {
    page(status, title, &format!("<p>{}</p>", escape(text)), "'none'")
}

fn redirect(location: &str) -> Response {
    let mut response = StatusCode::SEE_OTHER.into_response();
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(location) {
        headers.insert(header::LOCATION, value);
    }
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response
}

fn encode(value: &str) -> String {
    utf8_percent_encode(value, NON_ALPHANUMERIC).to_string()
}

/// `uri` with query parameters added; empty values are left out.
fn with_params(uri: &str, params: &[(&str, &str)]) -> String {
    let mut out = uri.to_owned();
    for (key, value) in params.iter().filter(|(_, v)| !v.is_empty()) {
        out.push(if out.contains('?') { '&' } else { '?' });
        out.push_str(&format!("{key}={}", encode(value)));
    }
    out
}

/// Percent-decoded `key=value` pairs; `None` for an oversized or undecodable input.
fn pairs(raw: &str) -> Option<HashMap<String, String>> {
    if raw.len() > MAX_QUERY {
        return None;
    }
    let mut out = HashMap::new();
    for part in raw.split('&').filter(|p| !p.is_empty()) {
        let (key, value) = part.split_once('=').unwrap_or((part, ""));
        let decode = |text: &str| {
            percent_decode_str(&text.replace('+', " "))
                .decode_utf8()
                .ok()
                .map(|v| v.into_owned())
        };
        out.insert(decode(key)?, decode(value)?);
    }
    Some(out)
}

/// Form or JSON body fields as strings.
fn body_fields(headers: &HeaderMap, body: &[u8]) -> Option<HashMap<String, String>> {
    let json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));
    if json {
        let value: Value = serde_json::from_slice(body).ok()?;
        return Some(
            value
                .as_object()?
                .iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                .collect(),
        );
    }
    pairs(std::str::from_utf8(body).ok()?)
}

fn field<'a>(fields: &'a HashMap<String, String>, key: &str) -> &'a str {
    fields.get(key).map(String::as_str).unwrap_or("")
}

fn redirect_allowed(uri: &str, config: &Config) -> bool {
    if uri
        .bytes()
        .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return false;
    }
    let Ok(parsed) = reqwest::Url::parse(uri) else {
        return false;
    };
    if parsed.fragment().is_some() || !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    let host = parsed.host_str().unwrap_or("");
    if parsed.scheme() == "http" && matches!(host, "127.0.0.1" | "localhost") {
        return config.allow_loopback;
    }
    parsed.scheme() == "https"
        && config
            .redirect_hosts
            .iter()
            .any(|allowed| host == allowed || host.ends_with(&format!(".{allowed}")))
}

/// RFC 8252: a native client picks its loopback port at runtime, so only the
/// port may differ, and only when loopback redirects are enabled.
fn redirect_matches(registered: &str, requested: &str, config: &Config) -> bool {
    if registered == requested && redirect_allowed(requested, config) {
        return true;
    }
    if !config.allow_loopback || !redirect_allowed(requested, config) {
        return false;
    }
    let strip = |uri: &str| -> Option<String> {
        for origin in ["http://localhost", "http://127.0.0.1"] {
            if let Some(rest) = uri.strip_prefix(origin) {
                let rest = match rest.strip_prefix(':') {
                    Some(port) => {
                        &port[port
                            .find(|c: char| !c.is_ascii_digit())
                            .unwrap_or(port.len())..]
                    }
                    None => rest,
                };
                if rest.is_empty() || rest.starts_with(['/', '?', '#']) {
                    return Some(format!("{origin}{rest}"));
                }
            }
        }
        None
    };
    matches!((strip(registered), strip(requested)), (Some(a), Some(b)) if a == b)
}

/// The method both sides support: the listed methods win over a single
/// preference, as clients such as ChatGPT publish both.
fn negotiate_auth_method(
    listed: Option<&Vec<Value>>,
    preferred: &str,
    allowed: &[&str],
) -> Option<String> {
    let listed: Vec<String> = listed
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let offered = if listed.is_empty() {
        vec![if preferred.is_empty() {
            "none".to_owned()
        } else {
            preferred.to_owned()
        }]
    } else {
        listed
    };
    if !preferred.is_empty()
        && offered.iter().any(|m| m == preferred)
        && allowed.contains(&preferred)
    {
        return Some(preferred.to_owned());
    }
    allowed
        .iter()
        .find(|m| offered.iter().any(|o| o == *m))
        .map(|m| m.to_string())
}

fn metadata_client_id(value: &str) -> bool {
    reqwest::Url::parse(value).is_ok_and(|url| url.scheme() == "https" && url.path().len() > 1)
}

async fn resolve_client(
    state: &AppState,
    runtime: &McpOAuth,
    client_id: &str,
) -> Result<Option<Client>, &'static str> {
    if let Some(device) = voice_device(client_id) {
        return Ok(Some(Client {
            client_id: client_id.to_owned(),
            client_name: format!("Orkestr on {device}"),
            redirect_uris: vec![VOICE_RETURN.to_owned()],
            auth_method: AuthMethod::None,
            secret_hash: None,
        }));
    }
    if !metadata_client_id(client_id) {
        return state
            .store
            .mcp_client(client_id)
            .await
            .map_err(|_| "store_unavailable");
    }
    if let Some((client, at)) = runtime.documents.lock().unwrap().get(client_id) {
        if at.elapsed() < METADATA_TTL {
            return Ok(Some(client.clone()));
        }
    }
    let document = runtime.metadata.fetch(client_id).await?;
    let uris: Vec<String> = document["redirect_uris"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let name = document["client_name"].as_str().unwrap_or("").trim();
    if document["client_id"].as_str() != Some(client_id) || uris.is_empty() || name.is_empty() {
        return Err("client_metadata_invalid");
    }
    let method = negotiate_auth_method(
        document["token_endpoint_auth_methods_supported"].as_array(),
        document["token_endpoint_auth_method"]
            .as_str()
            .unwrap_or("")
            .trim(),
        &["none"],
    );
    if method.as_deref() != Some("none") {
        return Err("client_metadata_auth_method");
    }
    let redirect_uris: Vec<String> = uris
        .into_iter()
        .filter(|u| redirect_allowed(u, &runtime.config))
        .collect();
    if redirect_uris.is_empty() {
        return Err("client_metadata_redirect");
    }
    let client = Client {
        client_id: client_id.to_owned(),
        client_name: name.chars().take(80).collect(),
        redirect_uris,
        auth_method: AuthMethod::None,
        secret_hash: None,
    };
    runtime
        .documents
        .lock()
        .unwrap()
        .insert(client_id.to_owned(), (client.clone(), Instant::now()));
    Ok(Some(client))
}

async fn as_metadata(State(state): State<AppState>) -> Response {
    if runtime(&state).is_none() {
        return not_found();
    }
    let base = base(&state);
    Json(json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}{AUTHORIZE}"),
        "token_endpoint": format!("{base}{TOKEN}"),
        "registration_endpoint": format!("{base}{REGISTER}"),
        "revocation_endpoint": format!("{base}{REVOKE}"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": SUPPORTED_AUTH,
        "scopes_supported": oauth::SCOPES,
        "client_id_metadata_document_supported": true,
        "authorization_response_iss_parameter_supported": true,
    }))
    .into_response()
}

async fn resource_metadata(State(state): State<AppState>) -> Response {
    if runtime(&state).is_none() {
        return not_found();
    }
    Json(json!({
        "resource": resource_url(&state),
        "authorization_servers": [base(&state)],
        "scopes_supported": oauth::SCOPES,
        "bearer_methods_supported": ["header"],
        "resource_name": "Orkestr threads",
    }))
    .into_response()
}

async fn register(State(state): State<AppState>, body: Bytes) -> Response {
    let Some(runtime) = runtime(&state) else {
        return not_found();
    };
    let Ok(body) = serde_json::from_slice::<Value>(&body) else {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "Send a JSON object.",
        );
    };
    let uris: Vec<String> = body["redirect_uris"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if uris.is_empty() || uris.len() > 5 {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            "Provide 1-5 redirect_uris.",
        );
    }
    if uris
        .iter()
        .any(|uri| !redirect_allowed(uri, &runtime.config))
    {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            "Redirect URI not allowed.",
        );
    }
    let listed = body["token_endpoint_auth_methods_supported"].as_array();
    let preferred = match body["token_endpoint_auth_method"].as_str().map(str::trim) {
        Some(method) if !method.is_empty() => method.to_owned(),
        _ if listed.is_some() => String::new(),
        _ => "client_secret_basic".to_owned(),
    };
    let Some(method) = negotiate_auth_method(listed, &preferred, &SUPPORTED_AUTH)
        .and_then(|m| AuthMethod::parse(&m))
    else {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "Unsupported token_endpoint_auth_method; use one of none, client_secret_basic, client_secret_post.",
        );
    };
    let Ok(id) = oauth::random_secret("mcp") else {
        return oauth_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "Try again.",
        );
    };
    let client_id = format!("mcp_{}", &oauth::secret_hash(&id)[..24]);
    let secret = match method {
        AuthMethod::None => None,
        _ => match oauth::random_secret("mcs") {
            Ok(secret) => Some(secret),
            Err(_) => {
                return oauth_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "temporarily_unavailable",
                    "Try again.",
                )
            }
        },
    };
    let name: String = body["client_name"]
        .as_str()
        .unwrap_or("")
        .trim()
        .chars()
        .take(80)
        .collect();
    let client = Client {
        client_id: client_id.clone(),
        client_name: if name.is_empty() {
            "MCP client".into()
        } else {
            name
        },
        redirect_uris: uris.clone(),
        auth_method: method,
        secret_hash: secret.as_deref().map(oauth::secret_hash),
    };
    if state
        .store
        .mcp_register_client(&client, now_ms())
        .await
        .is_err()
    {
        return oauth_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "Try again.",
        );
    }
    let mut answer = json!({
        "client_id": client_id,
        "client_id_issued_at": now_ms() / 1000,
        "client_name": client.client_name,
        "redirect_uris": uris,
        "token_endpoint_auth_method": method.as_str(),
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
    });
    if let Some(secret) = secret {
        answer["client_secret"] = json!(secret);
        answer["client_secret_expires_at"] = json!(0);
    }
    (StatusCode::CREATED, Json(answer)).into_response()
}

/// Commit a same-site document before proceeding to consent. A redirect
/// from the client would keep the navigation cross-site for a Strict cookie.
async fn authorize(State(state): State<AppState>, RawQuery(query): RawQuery) -> Response {
    if runtime(&state).is_none() {
        return not_found();
    }
    let query = query.unwrap_or_default();
    if query.len() > MAX_QUERY {
        return message(
            StatusCode::BAD_REQUEST,
            "Cannot connect",
            "The request is too large.",
        );
    }
    page(
        StatusCode::OK,
        "Connect an assistant",
        &format!(
            "<p><a href=\"{}\">Continue to Orkestr</a></p>",
            escape(&format!("{CONSENT}?{query}"))
        ),
        "'none'",
    )
}

#[derive(serde::Serialize, Deserialize)]
struct Pending {
    client_id: String,
    client_name: String,
    redirect_uri: String,
    state: String,
    code_challenge: String,
    resource: String,
}

async fn validate(
    state: &AppState,
    runtime: &McpOAuth,
    query: &HashMap<String, String>,
) -> Result<Pending, String> {
    let client_id = field(query, "client_id");
    let client = match resolve_client(state, runtime, client_id).await {
        Ok(Some(client)) => client,
        Ok(None) => return Err("Unknown client_id.".into()),
        Err(reason) => return Err(format!("The client could not be verified ({reason}).")),
    };
    let redirect_uri = field(query, "redirect_uri");
    let voice = voice_device(client_id).is_some();
    let registered = if voice {
        redirect_uri == VOICE_RETURN
    } else {
        let mut uris = client.redirect_uris.iter();
        uris.any(|r| redirect_matches(r, redirect_uri, &runtime.config))
    };
    if !registered {
        return Err("redirect_uri is not registered for this client.".into());
    }
    if field(query, "response_type") != "code" {
        return Err("Only response_type=code is supported.".into());
    }
    let challenge = field(query, "code_challenge");
    let challenge_ok = (43..=128).contains(&challenge.len())
        && challenge
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if field(query, "code_challenge_method") != "S256" || !challenge_ok {
        return Err("PKCE with S256 is required.".into());
    }
    let resource = field(query, "resource");
    let own = if voice {
        bridge::voice_resource(state)
    } else {
        resource_url(state)
    };
    if !resource.is_empty() && resource != own {
        return Err("Unknown resource.".into());
    }
    Ok(Pending {
        client_id: client.client_id,
        client_name: client.client_name,
        redirect_uri: redirect_uri.to_owned(),
        state: field(query, "state").chars().take(512).collect(),
        code_challenge: challenge.to_owned(),
        resource: own,
    })
}

async fn owner_session(state: &AppState, headers: &HeaderMap) -> Option<(String, String)> {
    let owner = crate::browser::owner(state, headers).await.ok()?;
    let session = crate::browser::password_session(state, headers)
        .await
        .ok()?;
    Some((owner.to_string(), session))
}

/// The WhatsApp accounts this owner can share, as (grant name, label). The
/// consent page lists exactly these and approving it grants exactly these.
async fn whatsapp_accounts(
    state: &AppState,
    config: &Config,
    owner: &str,
) -> Result<Vec<(String, String)>, &'static str> {
    let mut accounts = Vec::new();
    // Neither account can be read without the reference key.
    if config.whatsapp_ref_key.is_none() {
        return Ok(accounts);
    }
    if let Some(account) = &config.whatsapp_account_id {
        if state.store.mcp_owner_has_whatsapp(owner, account).await? {
            accounts.push(("orkestr".into(), "Orkestr".into()));
        }
    }
    if let Some(source) = &config.german_whatsapp {
        if source.owner_id == owner {
            accounts.push(("german".into(), source.label.trim().into()));
        }
    }
    Ok(accounts)
}

async fn consent(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    let Some(runtime) = runtime(&state) else {
        return not_found();
    };
    let Some(query) = pairs(&query.unwrap_or_default()) else {
        return message(
            StatusCode::BAD_REQUEST,
            "Cannot connect",
            "The request is too large.",
        );
    };
    let pending = match validate(&state, &runtime, &query).await {
        Ok(pending) => pending,
        Err(reason) => return message(StatusCode::BAD_REQUEST, "Cannot connect", &reason),
    };
    let Some((owner, session)) = owner_session(&state, &headers).await else {
        return message(
            StatusCode::UNAUTHORIZED,
            "Connect an assistant",
            "Sign in to Orkestr with your password in this browser first, then start the connection again.",
        );
    };
    consent_page(&state, &runtime, &owner, &session, &pending, "").await
}

/// Store a new consent and show what approving it grants, below `notice`.
async fn consent_page(
    state: &AppState,
    runtime: &McpOAuth,
    owner: &str,
    session: &str,
    pending: &Pending,
    notice: &str,
) -> Response {
    let voice = voice_device(&pending.client_id);
    let accounts = match voice {
        Some(_) => Ok(Vec::new()),
        None => whatsapp_accounts(state, &runtime.config, owner).await,
    };
    let Ok(accounts) = accounts else {
        return message(
            StatusCode::SERVICE_UNAVAILABLE,
            "Connect an assistant",
            "Try again.",
        );
    };
    let (whatsapp_read, labels): (Vec<_>, Vec<_>) = accounts.into_iter().unzip();
    let Ok(consent_id) = oauth::random_secret("mcc") else {
        return message(
            StatusCode::SERVICE_UNAVAILABLE,
            "Connect an assistant",
            "Try again.",
        );
    };
    let Ok(request) = serde_json::to_string(pending) else {
        return message(
            StatusCode::BAD_REQUEST,
            "Cannot connect",
            "The request is too large.",
        );
    };
    if state
        .store
        .mcp_save_consent(
            &consent_id,
            owner,
            session,
            &request,
            &whatsapp_read,
            now_ms(),
        )
        .await
        .is_err()
    {
        return message(
            StatusCode::SERVICE_UNAVAILABLE,
            "Connect an assistant",
            "Try again.",
        );
    }
    let redirect = reqwest::Url::parse(&pending.redirect_uri).expect("validated redirect URI");
    let host = redirect.host_str().unwrap_or_default();
    let name = escape(&pending.client_name);
    let whatsapp: String = labels
        .iter()
        .map(|label| {
            format!(
                "<li>read recent <strong>incoming WhatsApp messages</strong> of the account \
<strong>{}</strong>: who wrote, in which chat, when and what (media by type only). \
Nothing is sent, reacted to or marked as read;</li>",
                escape(label)
            )
        })
        .collect();
    let asks = match voice {
        Some(device) => format!(
            "<p>The Orkestr app wants to ask Orkestr by voice from your <strong>{device}</strong>. \
{VOICE_RIGHTS} What is said is kept in a chat of its own. It stays connected until you disconnect \
it.</p><p>Allow this only if you just started it in the app.</p>"
        ),
        None => format!(
        "{notice}<p><strong>{name}</strong> (returns to {host}) asks to:</p><ul>\
<li>read the visible messages of <strong>all your Orkestr conversations</strong>, including new ones and later messages;</li>\
<li>see the Codex and Claude quota readings Orkestr already shows you;</li>\
{whatsapp}\
<li>add comments to those conversations, labelled as coming from this assistant;</li>\
<li>read files published by those conversations and send files to their agents;</li>\
<li><strong>send messages to those conversations' agents</strong>, which then start work as if asked, labelled as coming from this assistant.</li></ul>\
<p>Hidden and archived conversations are not included. Nothing is ever sent as you. Stays connected until you disconnect it.</p>",
        host = escape(host),
        ),
    };
    let body = format!(
        "{asks}<form method=\"post\" action=\"{DECIDE}\"><input type=\"hidden\" name=\"csrf_token\" value=\"{consent}\">\
<button type=\"submit\" name=\"decision\" value=\"approve\">Allow</button><button type=\"submit\" name=\"decision\" value=\"deny\">Deny</button></form>",
        consent = escape(&consent_id),
    );
    // Chromium applies the form's policy to the callback after the POST's 303.
    // Use the origin of the exact redirect URI validated for this client.
    let callback_origin = match voice {
        Some(_) => format!("{}:", redirect.scheme()),
        None => redirect.origin().ascii_serialization(),
    };
    page(
        if notice.is_empty() {
            StatusCode::OK
        } else {
            StatusCode::CONFLICT
        },
        &format!("Connect {}", pending.client_name),
        &body,
        &format!("'self' {callback_origin}"),
    )
}

async fn decide(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(form) = std::str::from_utf8(&body).ok().and_then(pairs) else {
        return message(
            StatusCode::BAD_REQUEST,
            "Connect an assistant",
            "The request is too large.",
        );
    };
    let Some((owner, session)) = owner_session(&state, &headers).await else {
        return message(
            StatusCode::UNAUTHORIZED,
            "Connect an assistant",
            "Sign in to Orkestr first.",
        );
    };
    let decision = field(&form, "decision");
    if !matches!(decision, "approve" | "deny") {
        return message(
            StatusCode::BAD_REQUEST,
            "Connect an assistant",
            "Invalid decision.",
        );
    }
    let now = now_ms();
    let expired = || {
        message(
            StatusCode::BAD_REQUEST,
            "Connect an assistant",
            "This approval link expired. Start the connection again.",
        )
    };
    let record = match state
        .store
        .mcp_take_consent(field(&form, "csrf_token"), &owner, &session, now)
        .await
    {
        Ok(Some(record)) => record,
        _ => return expired(),
    };
    let Ok(pending) = serde_json::from_str::<Pending>(&record.request) else {
        return expired();
    };
    if decision == "deny" {
        return redirect(&with_params(
            &pending.redirect_uri,
            &[("error", "access_denied"), ("state", &pending.state)],
        ));
    }
    let Some(runtime) = runtime(&state) else {
        return not_found();
    };
    if let Some(device) = voice_device(&pending.client_id) {
        let asked = CodeRecord {
            client_id: String::new(),
            grant_id: String::new(),
            redirect_uri: pending.redirect_uri.clone(),
            code_challenge: pending.code_challenge.clone(),
            resource: pending.resource.clone(),
            scopes: vec!["threads:read".into()],
        };
        let app = &pending.client_id;
        let code = state
            .store
            .mcp_approve_voice(&owner, app, device, asked, now);
        return approved(&state, &pending, code.await);
    }
    let Ok(accounts) = whatsapp_accounts(&state, &runtime.config, &owner).await else {
        return message(
            StatusCode::SERVICE_UNAVAILABLE,
            "Connect an assistant",
            "Approval failed. Try again.",
        );
    };
    if !accounts
        .iter()
        .map(|(name, _)| name)
        .eq(&record.whatsapp_read)
    {
        let notice = "<p><strong>Your WhatsApp accounts changed after this page was opened. \
Nothing was approved. Check the list and decide again.</strong></p>";
        return consent_page(&state, &runtime, &owner, &session, &pending, notice).await;
    }
    let agent_id = agent_id_for_client(&pending.client_id);
    let grant = Grant {
        grant_id: grant_id_for_agent(&agent_id),
        owner_id: owner,
        agent_id,
        client_id: pending.client_id.clone(),
        client_name: pending.client_name.clone(),
        observe: Permission::All,
        reply: Permission::All,
        message: Permission::All,
        files: FilePermission::All,
        whatsapp_read: record.whatsapp_read,
        created_at_ms: now,
    };
    let code = state
        .store
        .mcp_approve(
            &grant,
            &CodeRecord {
                client_id: pending.client_id.clone(),
                grant_id: grant.grant_id.clone(),
                redirect_uri: pending.redirect_uri.clone(),
                code_challenge: pending.code_challenge.clone(),
                resource: pending.resource.clone(),
                scopes: oauth::SCOPES.iter().map(|s| s.to_string()).collect(),
            },
            now,
        )
        .await;
    approved(&state, &pending, code)
}

/// Sends the browser back to the client with its code.
fn approved(state: &AppState, pending: &Pending, code: Result<String, StoreError>) -> Response {
    let Ok(code) = code else {
        return message(
            StatusCode::SERVICE_UNAVAILABLE,
            "Connect an assistant",
            "Approval failed. Try again.",
        );
    };
    redirect(&with_params(
        &pending.redirect_uri,
        &[
            ("code", &code),
            ("state", &pending.state),
            ("iss", &base(state)),
        ],
    ))
}

struct Credentials {
    client_id: String,
    secret: String,
    method: AuthMethod,
}

fn credentials(headers: &HeaderMap, fields: &HashMap<String, String>) -> Option<Credentials> {
    let client_id = field(fields, "client_id");
    let secret = field(fields, "client_secret");
    if fields.contains_key("client_assertion") {
        return None;
    }
    if let Some(value) = headers.get(header::AUTHORIZATION) {
        if fields.contains_key("client_secret") {
            return None;
        }
        let (id, secret) = oauth::basic_credentials(value.to_str().ok()?)?;
        if !client_id.is_empty() && client_id != id {
            return None;
        }
        return Some(Credentials {
            client_id: id,
            secret,
            method: AuthMethod::ClientSecretBasic,
        });
    }
    Some(Credentials {
        client_id: client_id.to_owned(),
        secret: secret.to_owned(),
        method: if fields.contains_key("client_secret") {
            AuthMethod::ClientSecretPost
        } else {
            AuthMethod::None
        },
    })
}

fn equal(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

enum ClientError {
    Invalid(&'static str),
    Unavailable,
}

impl ClientError {
    fn response(self, headers: &HeaderMap) -> Response {
        match self {
            Self::Unavailable => store_unavailable(),
            Self::Invalid(text) => {
                let mut response = oauth_error(StatusCode::UNAUTHORIZED, "invalid_client", text);
                if headers.contains_key(header::AUTHORIZATION) {
                    response
                        .headers_mut()
                        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Basic"));
                }
                response
            }
        }
    }
}

async fn authenticate(
    state: &AppState,
    runtime: &McpOAuth,
    headers: &HeaderMap,
    fields: &HashMap<String, String>,
) -> Result<Client, ClientError> {
    let given = credentials(headers, fields)
        .ok_or(ClientError::Invalid("Client authentication failed."))?;
    let client = match resolve_client(state, runtime, &given.client_id).await {
        Ok(Some(client)) => client,
        Ok(None) => return Err(ClientError::Invalid("Unknown client.")),
        Err("store_unavailable") => return Err(ClientError::Unavailable),
        Err(_) => return Err(ClientError::Invalid("The client could not be verified.")),
    };
    if client.auth_method != given.method
        || client.secret_hash.as_deref().is_some_and(|hash| {
            given.secret.is_empty() || !equal(&oauth::secret_hash(&given.secret), hash)
        })
    {
        return Err(ClientError::Invalid("Client authentication failed."));
    }
    Ok(client)
}

fn store_unavailable() -> Response {
    oauth_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "temporarily_unavailable",
        "Try again.",
    )
}

fn token_answer(pair: oauth::TokenPair) -> Response {
    let mut response = Json(json!({
        "access_token": pair.access_token,
        "token_type": "Bearer",
        "expires_in": pair.expires_in_s,
        "refresh_token": pair.refresh_token,
        "scope": pair.scopes.join(" "),
    }))
    .into_response();
    response
        .headers_mut()
        .insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    response
}

/// The voice app exchanges its code for the key of its device.
async fn voice_token(
    state: &AppState,
    client: &Client,
    fields: &HashMap<String, String>,
) -> Response {
    let grant = counters::grant_type("authorization_code");
    let refused = |text: &str| {
        counters::token(grant, counters::Outcome::InvalidGrant);
        oauth_error(StatusCode::BAD_REQUEST, "invalid_grant", text)
    };
    let verifier = field(fields, "code_verifier");
    let resource = bridge::voice_resource(state);
    let asked = field(fields, "resource");
    if !valid_verifier(verifier) || !(asked.is_empty() || asked == resource) {
        return refused("Invalid or expired code.");
    }
    let challenge = oauth::pkce_s256(verifier);
    let key = state.store.mcp_exchange_voice(
        field(fields, "code"),
        &client.client_id,
        field(fields, "redirect_uri"),
        &challenge,
        &resource,
        now_ms(),
    );
    match key.await {
        Ok(key) => {
            counters::token(grant, counters::Outcome::Issued);
            let answer = json!({"access_token":key,"token_type":"Bearer"});
            ([(header::PRAGMA, "no-cache")], Json(answer)).into_response()
        }
        Err(StoreError::NotFound) => refused("Invalid or expired code."),
        Err(StoreError::Conflict) => refused(TOO_MANY_KEYS),
        Err(_) => {
            counters::token(grant, counters::Outcome::Unavailable);
            store_unavailable()
        }
    }
}

async fn token(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(runtime) = runtime(&state) else {
        return not_found();
    };
    let Some(fields) = body_fields(&headers, &body) else {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Unreadable request body.",
        );
    };
    let grant = counters::grant_type(field(&fields, "grant_type"));
    let client = match authenticate(&state, &runtime, &headers, &fields).await {
        Ok(client) => client,
        Err(error) => {
            let outcome = if matches!(error, ClientError::Unavailable) {
                counters::Outcome::Unavailable
            } else {
                counters::Outcome::InvalidClient
            };
            counters::token(grant, outcome);
            return error.response(&headers);
        }
    };
    if voice_device(&client.client_id).is_some()
        && field(&fields, "grant_type") == "authorization_code"
    {
        return voice_token(&state, &client, &fields).await;
    }
    let now = now_ms();
    let invalid_grant = |text: &str| {
        counters::token(grant, counters::Outcome::InvalidGrant);
        oauth_error(StatusCode::BAD_REQUEST, "invalid_grant", text)
    };
    let issued = |pair| {
        counters::token(grant, counters::Outcome::Issued);
        token_answer(pair)
    };
    match field(&fields, "grant_type") {
        "authorization_code" => {
            let Ok(Some(code)) = state.store.mcp_take_code(field(&fields, "code"), now).await
            else {
                return invalid_grant("Invalid or expired code.");
            };
            if code.client_id != client.client_id
                || code.redirect_uri != field(&fields, "redirect_uri")
            {
                return invalid_grant("Invalid or expired code.");
            }
            let verifier = field(&fields, "code_verifier");
            let challenge = oauth::pkce_s256(verifier);
            if !valid_verifier(verifier) || !equal(&challenge, &code.code_challenge) {
                return invalid_grant("PKCE verification failed.");
            }
            let resource = field(&fields, "resource");
            if !resource.is_empty() && resource != code.resource {
                counters::token(grant, counters::Outcome::InvalidGrant);
                return oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_target",
                    "Resource mismatch.",
                );
            }
            match state
                .store
                .mcp_issue_tokens(
                    &client.client_id,
                    &code.grant_id,
                    &code.resource,
                    &code.scopes,
                    now,
                )
                .await
            {
                Ok(pair) => issued(pair),
                Err(_) => invalid_grant("Invalid or expired code."),
            }
        }
        "refresh_token" => match state
            .store
            .mcp_refresh(field(&fields, "refresh_token"), &client.client_id, now_ms)
            .await
        {
            Ok(Some(pair)) => issued(pair),
            Ok(None) => invalid_grant("Invalid or expired refresh token."),
            Err(_) => {
                counters::token(grant, counters::Outcome::Unavailable);
                oauth_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "temporarily_unavailable",
                    "Try again.",
                )
            }
        },
        _ => {
            counters::token(grant, counters::Outcome::Unsupported);
            oauth_error(
                StatusCode::BAD_REQUEST,
                "unsupported_grant_type",
                "Use authorization_code or refresh_token.",
            )
        }
    }
}

fn valid_verifier(verifier: &str) -> bool {
    (43..=128).contains(&verifier.len())
        && verifier
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
}

async fn revoke(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(runtime) = runtime(&state) else {
        return not_found();
    };
    let Some(fields) = body_fields(&headers, &body) else {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Unreadable request body.",
        );
    };
    let client = match authenticate(&state, &runtime, &headers, &fields).await {
        Ok(client) => client,
        Err(error) => return error.response(&headers),
    };
    let token = field(&fields, "token");
    if token.is_empty() {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "A token is required.",
        );
    }
    let mut client_id = client.client_id;
    if voice_device(&client_id).is_some() {
        // The app signs out: its key belongs to the device it was made for.
        let resource = bridge::voice_resource(&state);
        match state.store.mcp_principal(token, &resource, now_ms()).await {
            Ok(Some(device)) => client_id = device.client_id,
            Ok(None) => return StatusCode::OK.into_response(),
            Err(_) => return store_unavailable(),
        }
    }
    match state.store.mcp_revoke_token(token, &client_id).await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(_) => store_unavailable(),
    }
}

async fn connections(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Result<Response, Error> {
    if runtime(&state).is_none() {
        return Ok(not_found());
    }
    if wants_html(&headers) {
        return Ok(connections_page(&state, &headers, query.as_deref()).await);
    }
    let owner = crate::owner(&state, &headers).await?;
    let rows = state
        .store
        .mcp_connections(&owner.to_string(), now_ms())
        .await
        .map_err(|_| {
            Error(
                StatusCode::SERVICE_UNAVAILABLE,
                "store_unavailable",
                "Store unavailable",
            )
        })?;
    let list: Vec<Value> = rows
        .into_iter()
        .map(|c| {
            json!({"grant_id": c.grant_id, "agent_id": c.agent_id, "client_name": c.client_name,
                        "created_at_ms": c.created_at_ms})
        })
        .collect();
    Ok(Json(json!({"connections": list})).into_response())
}

/// A browser navigation asks for HTML; API callers ask for JSON or send no
/// `Accept` header and keep the JSON answer.
fn wants_html(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|value| value.contains("text/html"))
}

const CONNECTIONS_TITLE: &str = "Connected assistants";

fn utc_minute(ms: i64) -> String {
    jiff::Timestamp::from_millisecond(ms)
        .map(|time| time.strftime("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|_| "unknown".into())
}

/// The owner page: each live connection with a Disconnect form carrying the
/// session's CSRF token. It is never cached or framed and posts only to Core.
async fn connections_page(state: &AppState, headers: &HeaderMap, query: Option<&str>) -> Response {
    let (Ok(owner), Some(form_token)) = (
        crate::browser::owner(state, headers).await,
        crate::browser::form_token(headers),
    ) else {
        return private(message(
            StatusCode::UNAUTHORIZED,
            CONNECTIONS_TITLE,
            "Sign in to Orkestr in this browser first, then open this page again.",
        ));
    };
    let Ok(rows) = state
        .store
        .mcp_connections(&owner.to_string(), now_ms())
        .await
    else {
        return private(message(
            StatusCode::SERVICE_UNAVAILABLE,
            CONNECTIONS_TITLE,
            "Try again.",
        ));
    };
    let query = query.and_then(pairs).unwrap_or_default();
    let mut body = String::new();
    if field(&query, "revoked") == "1" {
        body.push_str("<p role=\"status\"><strong>Access revoked.</strong></p>");
    }
    body.push_str(
        "<p>These assistants can use your Orkestr conversations. Each stays connected \
until you disconnect it. That ends its access at once, and it must ask for your consent \
again to reconnect.</p>",
    );
    if rows.is_empty() {
        body.push_str("<p>No assistant is connected.</p>");
    } else {
        body.push_str("<ul>");
        for row in rows {
            body.push_str(&format!(
                "<li><strong>{name}</strong><br>Connected {created}.\
<form method=\"post\" action=\"{REVOKE_FORM}\"><input type=\"hidden\" name=\"grant_id\" value=\"{grant}\">\
<input type=\"hidden\" name=\"csrf_token\" value=\"{token}\">\
<button type=\"submit\">Disconnect {name}</button></form></li>",
                name = escape(&row.client_name),
                created = utc_minute(row.created_at_ms),
                grant = escape(&row.grant_id),
                token = escape(&form_token),
            ));
        }
        body.push_str("</ul>");
    }
    body.push_str(&voice_key_section(&form_token));
    private(page(StatusCode::OK, CONNECTIONS_TITLE, &body, "'self'"))
}

/// The form for a voice key of one device.
fn voice_key_section(form_token: &str) -> String {
    format!(
        "<h2>Phone or watch</h2><p>A voice key lets one device ask Orkestr by voice. \
{VOICE_RIGHTS} Whoever has the key can do the same until you disconnect it. What is said is kept in a \
chat of its own.</p>\
<form method=\"post\" action=\"{VOICE_KEY_FORM}\">\
<input type=\"hidden\" name=\"csrf_token\" value=\"{token}\">\
<p><label>Device <input name=\"device\" value=\"iPhone\" maxlength=\"24\" required></label></p>\
<button type=\"submit\">New voice key</button></form>",
        token = escape(form_token),
    )
}

/// Creates a voice key and shows it once. As consent, it needs a session the
/// owner opened with the password, and the session's form token.
async fn voice_key_form(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    const TITLE: &str = "Voice key";
    if runtime(&state).is_none() {
        return not_found();
    }
    let refuse = |status, text: &str| private(message(status, TITLE, text));
    let Some(form) = std::str::from_utf8(&body).ok().and_then(pairs) else {
        return refuse(StatusCode::BAD_REQUEST, "The request is too large.");
    };
    let Some((owner, _)) = owner_session(&state, &headers).await else {
        return refuse(StatusCode::UNAUTHORIZED, "Sign in to Orkestr first.");
    };
    if !crate::browser::form_token_matches(&headers, field(&form, "csrf_token")) {
        return refuse(StatusCode::FORBIDDEN, "Make the key on the Orkestr page.");
    }
    let key = state
        .store
        .mcp_issue_voice_key(
            &owner,
            field(&form, "device"),
            &bridge::voice_resource(&state),
            now_ms(),
        )
        .await;
    match key {
        Ok(key) => private(page(
            StatusCode::OK,
            TITLE,
            &format!(
                "<p>Copy this key into the device now. It is not shown again.</p>\
<p><code style=\"user-select:all;-webkit-user-select:all;overflow-wrap:anywhere\">{}</code></p>\
<p><a href=\"{CONNECTIONS}\">Back</a></p>",
                escape(&key)
            ),
            "'none'",
        )),
        Err(StoreError::Conflict) => refuse(StatusCode::CONFLICT, TOO_MANY_KEYS),
        Err(StoreError::Invalid) => refuse(
            StatusCode::BAD_REQUEST,
            "Give the device a short name, at most 24 plain letters.",
        ),
        Err(_) => refuse(StatusCode::SERVICE_UNAVAILABLE, "Try again."),
    }
}

/// Owner pages that show account state are never stored by a cache.
fn private(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// The Disconnect form of the owner page. The guard checked `Origin` and
/// `Host`; this checks the owner session and the session-bound form token,
/// revokes the grant the same way as the JSON route and returns to the page.
async fn revoke_form(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    if runtime(&state).is_none() {
        return not_found();
    }
    let Some(form) = std::str::from_utf8(&body).ok().and_then(pairs) else {
        return private(message(
            StatusCode::BAD_REQUEST,
            CONNECTIONS_TITLE,
            "The request is too large.",
        ));
    };
    let Ok(owner) = crate::browser::owner(&state, &headers).await else {
        return private(message(
            StatusCode::UNAUTHORIZED,
            CONNECTIONS_TITLE,
            "Sign in to Orkestr first.",
        ));
    };
    if !crate::browser::form_token_matches(&headers, field(&form, "csrf_token")) {
        return private(message(
            StatusCode::FORBIDDEN,
            CONNECTIONS_TITLE,
            "Disconnect from the Orkestr page.",
        ));
    }
    match state
        .store
        .mcp_revoke_connection(&owner.to_string(), field(&form, "grant_id"), now_ms())
        .await
    {
        Ok(true) => private(redirect(&format!("{CONNECTIONS}?revoked=1"))),
        Ok(false) => private(message(
            StatusCode::NOT_FOUND,
            CONNECTIONS_TITLE,
            "Unknown connection.",
        )),
        Err(_) => private(message(
            StatusCode::SERVICE_UNAVAILABLE,
            CONNECTIONS_TITLE,
            "Try again.",
        )),
    }
}

async fn revoke_connection(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(grant): Path<String>,
) -> Result<Response, Error> {
    if runtime(&state).is_none() {
        return Ok(not_found());
    }
    let owner = crate::owner(&state, &headers).await?;
    match state
        .store
        .mcp_revoke_connection(&owner.to_string(), &grant, now_ms())
        .await
    {
        Ok(true) => Ok(Json(json!({"revoked": true})).into_response()),
        Ok(false) => Ok(Error(
            StatusCode::NOT_FOUND,
            "connection_not_found",
            "Unknown connection",
        )
        .into_response()),
        Err(_) => Err(Error(
            StatusCode::SERVICE_UNAVAILABLE,
            "store_unavailable",
            "Store unavailable",
        )),
    }
}

impl AppState {
    /// Reads `mcp-oauth.json` from the Core home; without it every route answers 404.
    pub fn with_mcp_oauth(mut self, home: &std::path::Path) -> Self {
        self.mcp_oauth = Slot::load(home);
        self
    }
    /// Connections made while they still had an end date lose it. A failure
    /// only waits for the next start.
    pub async fn remove_mcp_end_dates(&self) {
        if self.store.mcp_remove_end_dates(now_ms).await.is_err() {
            eprintln!("mcp oauth: end dates of earlier connections not removed; the next start tries again");
        }
    }
    /// `off`, `on` or why the configuration was refused.
    pub fn mcp_oauth_status(&self) -> &'static str {
        self.mcp_oauth.status()
    }
    #[cfg(test)]
    pub(crate) fn with_mcp_oauth_runtime(mut self, runtime: McpOAuth) -> Self {
        self.mcp_oauth = Slot::On(Arc::new(runtime));
        self
    }
}

/// Core's writers give up after waiting 5 s for the write lock.
const IMPORT_LIMIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Operator import of the previous runtime's OAuth state, read as one JSON
/// object from stdin, as Host `export_v1_mcp_oauth.py` writes it:
/// `{"oauth": {"clients", "tokens"}, "grants": <OAuth grants of
/// thread-bridge-grants.json>, "v1_owner": "...", "resource": "...",
/// "journal": <optional V1 journal window>}`. Unknown fields are refused at
/// every level. A repeat is decided grant by grant and retires what the
/// input no longer carries (see `mcp_import_v1`). `tokens + kept_tokens +
/// withheld_tokens` equals the exporter's `live_tokens` when every live grant
/// was considered. Hashes only; prints counts.
///
/// Core may be running. The write starts and ends within [`IMPORT_LIMIT`]; past
/// it the caller must exit at once, which drops the write lock and rolls back
/// what was not committed.
pub async fn import_v1(database: &std::path::Path, input: &[u8]) -> Result<String, String> {
    import_v1_within(database, input, IMPORT_LIMIT).await
}

async fn import_v1_within(
    database: &std::path::Path,
    input: &[u8],
    limit: std::time::Duration,
) -> Result<String, String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Input {
        oauth: oauth::V1OAuthState,
        grants: Vec<oauth::V1Grant>,
        v1_owner: String,
        resource: String,
        journal: Option<oauth::V1Journal>,
    }
    let mut input: Input =
        serde_json::from_slice(input).map_err(|_| "mcp_oauth_import_input".to_owned())?;
    let invalid_files = input
        .grants
        .iter()
        .filter(|grant| matches!(grant.files, oauth::V1Files::Malformed))
        .count();
    if invalid_files != 0 {
        return Err(format!(
            "mcp_oauth_import_refused: invalid_file_policies={invalid_files}"
        ));
    }
    let store = orkestr_v2_store_sqlite::Store::open_beside_running(database)
        .await
        .map_err(|_| "mcp_oauth_import_store".to_owned())?;
    let owner: Option<String> = store
        .mcp_single_owner()
        .await
        .map_err(|_| "mcp_oauth_import_store".to_owned())?;
    let owner = owner.ok_or_else(|| "mcp_oauth_import_owner".to_owned())?;
    input.oauth.journal = input.journal;
    let work = store.mcp_import_v1(
        &input.oauth,
        &input.grants,
        &owner,
        &input.v1_owner,
        &input.resource,
        now_ms(),
    );
    // Not closing the store here: that would wait for the statement that is late.
    let report = tokio::time::timeout(limit, work)
        .await
        .map_err(|_| "mcp_oauth_import_overdue".to_owned())?;
    store.close().await;
    let report = report.map_err(|error| format!("mcp_oauth_import_refused: {error:?}"))?;
    Ok(format!(
        "clients={} grants={} tokens={} kept_tokens={} withheld_tokens={} skipped_grants={} skipped_tokens={} updated_grants={} refused_grants={} core_grants={} superseded_tokens={} revoked_grants={} journal_changes={}",
        report.clients,
        report.grants,
        report.tokens,
        report.kept_tokens,
        report.withheld_tokens,
        report.skipped_grants,
        report.skipped_tokens,
        report.updated_grants,
        report.refused_grants,
        report.core_grants,
        report.superseded_tokens,
        report.revoked_grants,
        report.journal_changes
    ))
}
