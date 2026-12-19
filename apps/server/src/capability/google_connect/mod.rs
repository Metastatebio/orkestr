//! Google connect: Core owns the start, the callback and the resulting connector grant.
//!
//! Routes (all answers `no-store`, never a value):
//!
//! - [`PAGE`]: the owner's start page (password-signed-in browser session). It offers only
//!   the configured capabilities and carries a one-time ticket bound to that session.
//! - [`GO`]: uses the ticket, starts a flow and sends the browser to Google's consent screen.
//! - [`FLOWS`]: the same start for the app (JSON, CSRF-checked by the router's guard);
//!   `FLOWS/{id}` reads one flow's outcome.
//! - [`CALLBACK`]: the callback address Google already has on record. The proxy sends a
//!   callback here only when its state carries Core's issuer prefix; a state another flow
//!   issued stays with its issuer, and Core refuses it without a lookup.
//! - [`ENTRIES`]: the public entry addresses; they send the browser to the start page.
//!
//! A flow asks Google for exactly the selected capabilities (plus the account identity), with
//! PKCE and offline access. The callback claims the flow once, exchanges the code, and stores
//! the refresh token in the private vault only when the granted scopes equal the requested
//! ones and the account is verified. Every other ending stores nothing; the tokens Google issued
//! for it are dropped, and revoked at Google only when the configuration asks for it.
pub(crate) mod config;
mod flows;
mod grants;
mod page;
mod provider;
#[cfg(test)]
mod tests;

use crate::{AppState, Error};
use axum::{
    extract::{rejection::JsonRejection, Path, RawQuery, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use config::Config;
use flows::{Flows, Outcome, Rejection, TokenFate};
use grants::{BaoGrants, GrantVault, GrantWrite, VaultFailure};
use orkestr_v2_contracts::OwnerId;
use percent_encoding::{percent_decode_str, utf8_percent_encode, NON_ALPHANUMERIC};
use provider::{Exchange, Google, PrivateFiles, Provider, ProviderError, SecretSource};
use serde_json::json;
use std::sync::Arc;

pub(crate) const PAGE: &str = "/api/v2/connectors/google/connect";
pub(crate) const GO: &str = "/api/v2/connectors/google/connect/go";
pub(crate) const FLOWS: &str = "/api/v2/connectors/google/connect/flows";
pub(crate) const CALLBACK: &str = config::CALLBACK_PATH;
/// Entry addresses links already carry; each sends the browser to [`PAGE`].
pub(crate) const ENTRIES: [&str; 3] = [
    "/connect/google",
    "/connect/google/start",
    "/oauth/gmail/start",
];
const MAX_QUERY: usize = 8 * 1024;
/// How long the callback page waits for the finish; below the router's request deadline.
const FINISH_WAIT: std::time::Duration = std::time::Duration::from_secs(8);

pub(crate) fn router() -> Router<AppState> {
    let mut router = Router::new()
        .route(PAGE, get(start_page))
        .route(GO, get(start_from_page))
        .route(FLOWS, post(start_json))
        .route("/api/v2/connectors/google/connect/flows/{id}", get(flow))
        .route(CALLBACK, get(callback));
    for entry in ENTRIES {
        router = router.route(entry, get(entry_redirect));
    }
    router
}

/// The configured connect runtime.
pub struct GoogleConnect {
    config: Config,
    flows: Flows,
    provider: Arc<dyn Provider>,
    secrets: Arc<dyn SecretSource>,
    vault: Option<Arc<dyn GrantVault>>,
}

/// Whether this process serves Google connect.
#[derive(Clone, Default)]
pub(crate) enum Slot {
    #[default]
    Off,
    Refused(&'static str),
    On(Arc<GoogleConnect>),
}
impl Slot {
    /// Trusted startup: the configuration file, the vault the credentials page
    /// uses, Google's endpoints and the systemd credential directory.
    pub(crate) fn load(
        home: &std::path::Path,
        credentials: &crate::credentials_http::Backend,
    ) -> Slot {
        let path = std::env::var_os(config::CONFIG_ENV)
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| home.join(config::FILE_NAME));
        let text = match crate::private_file::read(&path, config::MAX_CONFIG, false) {
            Ok(None) => return Slot::Off,
            Ok(Some(text)) => text,
            Err(crate::private_file::Refused::Custody) => return Slot::Refused("custody_rejected"),
            Err(_) => return Slot::Refused("unreadable"),
        };
        let config = match Config::parse(&text) {
            Ok(config) => config,
            Err(reason) => return Slot::Refused(reason),
        };
        let provider = match Google::new() {
            Ok(google) => Arc::new(google),
            Err(reason) => return Slot::Refused(reason),
        };
        let vault =
            BaoGrants::from_backend(credentials).map(|v| Arc::new(v) as Arc<dyn GrantVault>);
        Slot::On(Arc::new(GoogleConnect::new(
            config,
            provider,
            Arc::new(PrivateFiles),
            vault,
        )))
    }
    pub(crate) fn status(&self) -> &'static str {
        match self {
            Slot::Off => "off",
            Slot::Refused(reason) => reason,
            Slot::On(connect) if connect.vault.is_none() => "on_without_vault",
            Slot::On(_) => "on",
        }
    }
    fn get(&self) -> Option<&Arc<GoogleConnect>> {
        match self {
            Slot::On(connect) => Some(connect),
            _ => None,
        }
    }
}

impl GoogleConnect {
    pub(crate) fn new(
        config: Config,
        provider: Arc<dyn Provider>,
        secrets: Arc<dyn SecretSource>,
        vault: Option<Arc<dyn GrantVault>>,
    ) -> Self {
        Self {
            config,
            flows: Flows::default(),
            provider,
            secrets,
            vault,
        }
    }

    /// Starts one flow; the answer is Google's consent address.
    fn start(
        &self,
        owner: OwnerId,
        capabilities: Vec<&'static str>,
        login_hint: Option<String>,
    ) -> Result<(flows::Started, String, Vec<&'static str>), Error> {
        if self.vault.is_none() {
            return Err(unavailable("google_connect_vault_unavailable"));
        }
        let scopes = config::scopes_for(&capabilities);
        let started = self
            .flows
            .start(
                owner,
                capabilities,
                scopes.clone(),
                login_hint.clone(),
                self.config.state_ttl,
            )
            .ok_or(Error(
                StatusCode::TOO_MANY_REQUESTS,
                "google_connect_busy",
                "Too many connections are in progress",
            ))?;
        let encode = |v: &str| utf8_percent_encode(v, NON_ALPHANUMERIC).to_string();
        let mut url = format!(
            "{}?client_id={}&redirect_uri={}&response_type=code&access_type=offline&prompt=consent&scope={}&state={}&code_challenge={}&code_challenge_method=S256",
            provider::AUTHORIZE_URL,
            encode(&self.config.client_id),
            encode(&self.config.redirect_uri),
            encode(&scopes.join(" ")),
            encode(&started.state),
            encode(&started.challenge),
        );
        if let Some(hint) = &login_hint {
            url.push_str("&login_hint=");
            url.push_str(&encode(hint));
        }
        Ok((started, url, scopes))
    }

    /// Finishes a claimed flow from Google's answer. Settles the flow and
    /// answers the status and outcome; nothing is stored unless it is granted.
    async fn finish(&self, claimed: flows::Claimed, answer: Callback) -> (StatusCode, Outcome) {
        let (status, outcome) = self.decide(&claimed, &answer).await;
        self.flows.settle(&claimed.id, outcome.clone());
        (status, outcome)
    }

    async fn decide(&self, claimed: &flows::Claimed, answer: &Callback) -> (StatusCode, Outcome) {
        let failed = |status, code| {
            (
                status,
                Outcome::Failed {
                    code,
                    tokens: TokenFate::NotIssued,
                },
            )
        };
        if let Some(error) = &answer.error {
            return if error == "access_denied" {
                (
                    StatusCode::FORBIDDEN,
                    Outcome::Denied {
                        code: "google_connect_consent_denied",
                        capabilities: claimed.capabilities.clone(),
                        tokens: TokenFate::NotIssued,
                    },
                )
            } else {
                failed(StatusCode::BAD_GATEWAY, "google_connect_provider_error")
            };
        }
        let Some(code) = answer
            .code
            .as_deref()
            .filter(|c| !c.is_empty() && c.len() <= 2048)
        else {
            return failed(StatusCode::BAD_REQUEST, "google_connect_callback_invalid");
        };
        let Some(vault) = &self.vault else {
            return failed(
                StatusCode::SERVICE_UNAVAILABLE,
                "google_connect_vault_unavailable",
            );
        };
        let secret = match self.secrets.client_secret(&self.config.client_secret) {
            Ok(secret) => secret,
            Err(code) => return failed(StatusCode::SERVICE_UNAVAILABLE, code),
        };
        let tokens = match self
            .provider
            .exchange(Exchange {
                client_id: &self.config.client_id,
                client_secret: &secret,
                code,
                verifier: &claimed.verifier,
                redirect_uri: &self.config.redirect_uri,
            })
            .await
        {
            Ok(tokens) => tokens,
            Err(ProviderError::Rejected) => {
                return failed(StatusCode::BAD_GATEWAY, "google_connect_exchange_rejected")
            }
            Err(ProviderError::Unavailable) => {
                return failed(
                    StatusCode::BAD_GATEWAY,
                    "google_connect_provider_unavailable",
                )
            }
        };
        drop(secret);
        // On any refusal from here on the tokens are dropped unstored, and revoked at
        // Google only when the configuration says so: revocation ends the whole grant of
        // the account to this client, including tokens another flow holds. The refresh
        // token is the one that ends the grant; without one, the access token.
        let grant_token = tokens
            .refresh_token
            .as_ref()
            .unwrap_or(&tokens.access_token);
        let refused_tokens = || async move {
            match self.config.refused_tokens {
                config::RefusedTokens::Discard => TokenFate::Discarded,
                config::RefusedTokens::Revoke if self.provider.revoke(grant_token).await => {
                    TokenFate::Revoked
                }
                config::RefusedTokens::Revoke => TokenFate::RevokeFailed,
            }
        };
        let refuse = |status, code| async move {
            let tokens = refused_tokens().await;
            (status, Outcome::Failed { code, tokens })
        };
        let granted: Vec<&str> = tokens
            .scope
            .split_ascii_whitespace()
            .map(config::normalize_scope)
            .collect();
        if granted.iter().any(|scope| !claimed.scopes.contains(scope)) {
            return refuse(StatusCode::BAD_GATEWAY, "google_connect_scope_widened").await;
        }
        let missing: Vec<&'static str> = claimed
            .scopes
            .iter()
            .copied()
            .filter(|scope| !granted.contains(scope))
            .collect();
        if !missing.is_empty() {
            let tokens = refused_tokens().await;
            let mut denied: Vec<&'static str> = claimed
                .capabilities
                .iter()
                .copied()
                .filter(|c| config::scope_of(c).is_some_and(|s| missing.contains(&s)))
                .collect();
            if missing.iter().any(|s| config::BASE_SCOPES.contains(s)) {
                denied.push("account_identity");
            }
            return (
                StatusCode::FORBIDDEN,
                Outcome::Denied {
                    code: "google_connect_scope_denied",
                    capabilities: denied,
                    tokens,
                },
            );
        }
        let Some(refresh) = tokens.refresh_token.as_ref() else {
            return refuse(
                StatusCode::BAD_GATEWAY,
                "google_connect_offline_access_missing",
            )
            .await;
        };
        let account = tokens.id_token.as_ref().and_then(|id| {
            provider::verified_account(id.expose(), &self.config.client_id, now_s())
        });
        let Some(account) = account else {
            return refuse(StatusCode::BAD_GATEWAY, "google_connect_account_unverified").await;
        };
        if claimed
            .login_hint
            .as_deref()
            .is_some_and(|hint| hint != account)
        {
            return refuse(StatusCode::FORBIDDEN, "google_connect_account_mismatch").await;
        }
        let stored = vault
            .store(GrantWrite {
                owner: &claimed.owner,
                account: &account,
                capabilities: &claimed.capabilities,
                refresh_token: refresh,
            })
            .await;
        match stored {
            Ok(vault_ref) => (
                StatusCode::OK,
                Outcome::Granted {
                    account,
                    capabilities: claimed.capabilities.clone(),
                    vault_ref,
                },
            ),
            Err(VaultFailure::Conflict) => {
                refuse(StatusCode::CONFLICT, "google_connect_vault_conflict").await
            }
            Err(VaultFailure::Unavailable) => {
                refuse(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "google_connect_vault_write_failed",
                )
                .await
            }
        }
    }
}

fn now_s() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}
fn unavailable(code: &'static str) -> Error {
    Error(
        StatusCode::SERVICE_UNAVAILABLE,
        code,
        "Google connect is not available on this server",
    )
}
fn configured(state: &AppState) -> Result<Arc<GoogleConnect>, Error> {
    state
        .google_connect
        .get()
        .cloned()
        .ok_or_else(|| unavailable("google_connect_unconfigured"))
}

/// The signed-in owner and a digest of their exact browser session. Only a
/// password-signed-in browser session may start or read a connection.
async fn owner_session(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<(OwnerId, [u8; 32]), Error> {
    use sha2::{Digest, Sha256};
    let owner = crate::browser::owner(state, headers).await?;
    let credential = crate::browser::password_session(state, headers).await?;
    Ok((owner, Sha256::digest(credential.as_bytes()).into()))
}

/// Query pairs, percent-decoded; `None` for an oversized or undecodable query.
fn pairs(query: Option<&str>) -> Option<Vec<(String, String)>> {
    let query = query.unwrap_or_default();
    if query.len() > MAX_QUERY {
        return None;
    }
    let mut out = Vec::new();
    for part in query.split('&').filter(|p| !p.is_empty()) {
        let (key, value) = part.split_once('=').unwrap_or((part, ""));
        let decode = |text: &str| {
            percent_decode_str(&text.replace('+', " "))
                .decode_utf8()
                .ok()
                .map(|v| v.into_owned())
        };
        out.push((decode(key)?, decode(value)?));
    }
    Some(out)
}
/// The single value of `key`; a repeated key is refused.
fn one(pairs: &[(String, String)], key: &str) -> Result<Option<String>, ()> {
    let mut values = pairs.iter().filter(|(k, _)| k == key).map(|(_, v)| v);
    let first = values.next().cloned();
    if values.next().is_some() {
        return Err(());
    }
    Ok(first)
}
fn login_hint(value: Option<String>) -> Result<Option<String>, &'static str> {
    let Some(value) = value
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| !v.is_empty())
    else {
        return Ok(None);
    };
    let ok = value.len() <= 254
        && value.matches('@').count() == 1
        && !value.starts_with('@')
        && !value.ends_with('@')
        && !value.bytes().any(|b| b <= b' ' || b"\"<>\\".contains(&b));
    if ok {
        Ok(Some(value))
    } else {
        Err("google_connect_login_hint_invalid")
    }
}

/// The public entry addresses: on to the owner's start page in the app.
async fn entry_redirect(State(state): State<AppState>) -> Response {
    match state.google_connect.get() {
        Some(connect) => page::see_other(&format!("{}{PAGE}", connect.config.app_origin)),
        None => page::message(
            StatusCode::SERVICE_UNAVAILABLE,
            "Google connect",
            page::explain("google_connect_unconfigured"),
            "",
        ),
    }
}

async fn start_page(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(connect) = state.google_connect.get().cloned() else {
        return page::message(
            StatusCode::SERVICE_UNAVAILABLE,
            "Connect Google",
            page::explain("google_connect_unconfigured"),
            "",
        );
    };
    let back = format!("{}/", connect.config.app_origin);
    let Ok((_, session)) = owner_session(&state, &headers).await else {
        return page::message(
            StatusCode::UNAUTHORIZED,
            "Connect Google",
            "Sign in to Orkestr with your password first, then open this page again.",
            &back,
        );
    };
    if connect.vault.is_none() {
        return page::message(
            StatusCode::SERVICE_UNAVAILABLE,
            "Connect Google",
            page::explain("google_connect_vault_unavailable"),
            &back,
        );
    }
    let Some(ticket) = connect.flows.ticket(session) else {
        return page::message(
            StatusCode::TOO_MANY_REQUESTS,
            "Connect Google",
            "Too many start pages are open. Try again in a few minutes.",
            &back,
        );
    };
    let mut boxes = String::new();
    for id in &connect.config.allowed {
        let checked = if config::DEFAULT_CAPABILITIES.contains(id) {
            " checked"
        } else {
            ""
        };
        boxes.push_str(&format!(
            "<label><input type=\"checkbox\" name=\"capability\" value=\"{id}\"{checked}> {}</label>",
            page::escape(page_label(id)),
        ));
    }
    page::html(
        StatusCode::OK,
        "Connect Google",
        &format!(
            "<p>Choose what Orkestr may do with your Google account. Google asks you to confirm exactly this access.</p><form method=\"get\" action=\"{GO}\"><input type=\"hidden\" name=\"ticket\" value=\"{}\">{boxes}<label>Google account (optional) <input type=\"email\" name=\"login_hint\" autocomplete=\"email\"></label><button type=\"submit\">Continue to Google</button></form><p>The grant is kept in Orkestr's private vault. No chat can use it until you allow one.</p>",
            page::escape(&ticket),
        ),
    )
}

fn page_label(id: &str) -> &'static str {
    match id {
        "gmail_read" => "Gmail: read messages",
        "gmail_actions" => "Gmail: archive, mark and label",
        "gmail_send" => "Gmail: send messages you approve",
        "gmail_drafts" => "Gmail: create and send drafts you approve",
        "calendar_read" => "Calendar: read events",
        "calendar_actions" => "Calendar: change events you own",
        "drive_file" => "Drive: only files used with Orkestr",
        _ => "Unknown",
    }
}

async fn start_from_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    let Some(connect) = state.google_connect.get().cloned() else {
        return page::message(
            StatusCode::SERVICE_UNAVAILABLE,
            "Connect Google",
            page::explain("google_connect_unconfigured"),
            "",
        );
    };
    let restart = format!("{}{PAGE}", connect.config.app_origin);
    let refuse = |status, text: &str| page::message(status, "Connect Google", text, &restart);
    let Ok((owner, session)) = owner_session(&state, &headers).await else {
        return refuse(
            StatusCode::UNAUTHORIZED,
            "Sign in to Orkestr with your password first.",
        );
    };
    let Some(pairs) = pairs(query.as_deref()) else {
        return refuse(StatusCode::BAD_REQUEST, "This start request is not valid.");
    };
    let (Ok(Some(ticket)), Ok(hint)) = (one(&pairs, "ticket"), one(&pairs, "login_hint")) else {
        return refuse(StatusCode::BAD_REQUEST, "This start request is not valid.");
    };
    if !connect.flows.take_ticket(&ticket, session) {
        return refuse(
            StatusCode::FORBIDDEN,
            "This start link expired or was already used. Open the connect page again.",
        );
    }
    let requested: Vec<String> = pairs
        .iter()
        .filter(|(k, _)| k == "capability")
        .map(|(_, v)| v.clone())
        .collect();
    if requested.is_empty() {
        return refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Choose at least one kind of access.",
        );
    }
    let capabilities = match connect.config.select(&requested) {
        Ok(capabilities) => capabilities,
        Err(_) => {
            return refuse(
                StatusCode::FORBIDDEN,
                "That access is not offered on this server.",
            )
        }
    };
    let Ok(hint) = login_hint(hint) else {
        return refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            "That Google account address is not valid.",
        );
    };
    match connect.start(owner, capabilities, hint) {
        Ok((_, url, _)) => page::see_other(&url),
        Err(Error(status, code, _)) => refuse(status, page::explain(code)),
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StartRequest {
    #[serde(default)]
    capabilities: Vec<String>,
    #[serde(default)]
    login_hint: Option<String>,
}

async fn start_json(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<StartRequest>, JsonRejection>,
) -> Result<Response, Error> {
    let connect = configured(&state)?;
    let (owner, _) = owner_session(&state, &headers).await?;
    let Json(request) = body.map_err(|_| {
        Error(
            StatusCode::BAD_REQUEST,
            "google_connect_request_invalid",
            "Invalid Google connect request",
        )
    })?;
    let capabilities = connect
        .config
        .select(&request.capabilities)
        .map_err(|code| {
            Error(
                StatusCode::FORBIDDEN,
                code,
                "That access is not offered on this server",
            )
        })?;
    let hint = login_hint(request.login_hint).map_err(|code| {
        Error(
            StatusCode::UNPROCESSABLE_ENTITY,
            code,
            "Invalid Google account address",
        )
    })?;
    let (started, url, scopes) = connect.start(owner, capabilities.clone(), hint)?;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "flow_id": started.id,
            "authorize_url": url,
            "capabilities": capabilities,
            "scopes": scopes,
            "expires_at_ms": started.expires_at_ms,
        })),
    )
        .into_response())
}

async fn flow(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, Error> {
    let connect = configured(&state)?;
    let (owner, _) = owner_session(&state, &headers).await?;
    let view = connect.flows.view(&owner, &id).ok_or(Error(
        StatusCode::NOT_FOUND,
        "google_connect_flow_not_found",
        "No such Google connection",
    ))?;
    let mut body = json!({
        "flow_id": id,
        "status": view.status,
        "capabilities": view.capabilities,
        "expires_at_ms": view.expires_at_ms,
    });
    match view.outcome {
        Some(Outcome::Granted {
            account,
            capabilities,
            vault_ref,
        }) => {
            body["account"] = json!(account);
            body["granted_capabilities"] = json!(capabilities);
            body["vault_ref"] = json!(vault_ref);
        }
        Some(Outcome::Denied {
            code,
            capabilities,
            tokens,
        }) => {
            body["error"] = json!(code);
            body["denied_capabilities"] = json!(capabilities);
            body["tokens"] = json!(tokens.as_str());
        }
        Some(Outcome::Failed { code, tokens }) => {
            body["error"] = json!(code);
            body["tokens"] = json!(tokens.as_str());
        }
        None => {}
    }
    Ok(Json(body).into_response())
}

/// Google's answer on the callback address.
struct Callback {
    state: String,
    code: Option<String>,
    error: Option<String>,
}
impl Callback {
    fn parse(query: Option<&str>) -> Result<Callback, &'static str> {
        let pairs = pairs(query).ok_or("google_connect_callback_invalid")?;
        let field = |key| one(&pairs, key).map_err(|_| "google_connect_callback_invalid");
        let state = field("state")?
            .filter(|s| !s.is_empty())
            .ok_or("google_connect_state_required")?;
        Ok(Callback {
            state,
            code: field("code")?,
            error: field("error")?,
        })
    }
}

async fn callback(State(state): State<AppState>, RawQuery(query): RawQuery) -> Response {
    let Some(connect) = state.google_connect.get().cloned() else {
        return page::message(
            StatusCode::SERVICE_UNAVAILABLE,
            "Google connect",
            page::explain("google_connect_unconfigured"),
            "",
        );
    };
    let back = format!("{}/", connect.config.app_origin);
    let answer = match Callback::parse(query.as_deref()) {
        Ok(answer) => answer,
        Err(code) => {
            return page::message(
                StatusCode::BAD_REQUEST,
                "Google connect",
                page::explain(code),
                &back,
            )
        }
    };
    let claimed = match connect.flows.claim(&answer.state) {
        Ok(claimed) => claimed,
        Err(rejection) => {
            let status = match rejection {
                Rejection::IssuerUnknown => StatusCode::MISDIRECTED_REQUEST,
                Rejection::Mismatch => StatusCode::BAD_REQUEST,
                Rejection::Replayed => StatusCode::CONFLICT,
                Rejection::Expired => StatusCode::GONE,
            };
            return page::message(
                status,
                "Google connect",
                page::explain(rejection.code()),
                &back,
            );
        }
    };
    // The exchange, a revocation and the vault write run to their end even when the
    // browser leaves or the request deadline passes, so a claimed flow always settles.
    let finishing = tokio::spawn(async move { connect.finish(claimed, answer).await });
    let finished = match tokio::time::timeout(FINISH_WAIT, finishing).await {
        Ok(Ok(finished)) => finished,
        Ok(Err(_)) => {
            return page::message(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Google connect",
                page::explain("google_connect_failed"),
                &back,
            )
        }
        Err(_) => {
            return page::message(
                StatusCode::ACCEPTED,
                "Google connect",
                "Google answered and Orkestr is still finishing the connection. Check it in Orkestr in a minute.",
                &back,
            )
        }
    };
    match finished {
        (status, Outcome::Granted { account, capabilities, .. }) => page::html(
            status,
            "Google connected",
            &format!(
                "<p>Orkestr may now use <strong>{}</strong> for: {}.</p><p>The grant is kept in Orkestr's private vault.</p><p><a href=\"{}\">Back to Orkestr</a></p>",
                page::escape(&account),
                page::escape(&capabilities.iter().map(|c| page_label(c)).collect::<Vec<_>>().join(", ")),
                page::escape(&back),
            ),
        ),
        (
            status,
            Outcome::Denied { code, tokens, .. } | Outcome::Failed { code, tokens },
        ) => page::message(
            status,
            "Google connect",
            &format!("{}{}", page::explain(code), page::token_fate(tokens)),
            &back,
        ),
    }
}

impl AppState {
    /// Trusted startup: Google connect from `<home>/google-connect.json` (or
    /// `ORKESTR_V2_GOOGLE_CONNECT_CONFIG`), storing grants in the credentials
    /// store selected before. Call after `with_credentials_backend`.
    pub fn with_google_connect(mut self, home: &std::path::Path) -> Self {
        self.google_connect = Slot::load(home, &self.credentials);
        self
    }
    /// `off`, `on`, `on_without_vault` or why the configuration was refused.
    pub fn google_connect_status(&self) -> &'static str {
        self.google_connect.status()
    }
    #[cfg(test)]
    pub(crate) fn with_google_connect_runtime(mut self, connect: GoogleConnect) -> Self {
        self.google_connect = Slot::On(Arc::new(connect));
        self
    }
}
