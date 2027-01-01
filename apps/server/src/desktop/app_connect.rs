//! Connects the phone app without a password in the app.
//!
//! The app opens [`START`] in the browser, behind whatever gate the host puts
//! in front of the website. The signed-in owner taps one button and the browser
//! returns to the app with a code: 256 random bits, 60 seconds, one use, bound
//! to the app's PKCE challenge and to the session that approved it, and kept in
//! memory only as a hash. [`EXCHANGE`] turns it into the app's own session.
//! An iPhone asks [`CODES`] for a code for its Watch in the same way.
//!
//! [`GATE`] is for the proxy: whether a request belongs to a live session of
//! the app and is one of the app's routes. See `docs/use/phone-app.md`.
use crate::auth_limits::{AuthError, AuthLimits, Key, Peer};
use crate::mcp_oauth::{escape, field, message, page, pairs, private, redirect, valid_verifier};
use crate::*;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, RawQuery};
use orkestr_v2_store_sqlite::browser_devices::{AppDevice, Approver, DevicePolicy};
use orkestr_v2_store_sqlite::mcp_oauth::{pkce_s256, random_secret, secret_hash};
use std::collections::HashMap;
use std::sync::{Mutex as SyncMutex, PoisonError};
use tokio::time::Instant;

const START: &str = "/api/v2/app/connect";
const CONFIRM: &str = "/api/v2/app/connect/confirm";
pub(crate) const LOGIN: &str = "/api/v2/app/connect/login";
pub(crate) const APPROVE: &str = START;
pub(crate) const EXCHANGE: &str = "/api/v2/app/session";
const CODES: &str = "/api/v2/app/codes";
const GATE: &str = "/api/v2/app/gate";
/// The app's own address. Another app that takes it lacks the PKCE verifier.
const RETURN: &str = "com.orkestr.hush:/connected";
const TITLE: &str = "Connect this iPhone";
const LIFE: Duration = Duration::from_secs(60);
/// Codes that may wait at one time.
const WAITING: usize = 16;
/// Every body here is a few short fields.
const BODY: usize = 4 * 1024;

pub(crate) fn router() -> Router<AppState> {
    Router::new()
        .route(START, get(start).post(approve))
        .route(CONFIRM, get(confirm))
        .route(LOGIN, post(login))
        .route(EXCHANGE, post(exchange))
        .route(CODES, post(watch_code))
        .route(GATE, get(gate))
        .layer(DefaultBodyLimit::max(BODY))
}

struct Pending {
    challenge: String,
    approver: Approver,
    device: AppDevice,
    made: Instant,
}

/// Codes that wait for the app, by hash. A restart forgets them.
#[derive(Default)]
pub(crate) struct Codes(SyncMutex<HashMap<String, Pending>>);

impl Codes {
    /// `None` while too many wait.
    fn add(&self, pending: Pending) -> Option<String> {
        let code = random_secret("oac").ok()?;
        let mut codes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        codes.retain(|_, old| old.made.elapsed() < LIFE);
        if codes.len() >= WAITING {
            return None;
        }
        codes.insert(secret_hash(&code), pending);
        Some(code)
    }

    /// Any try uses the code up, also one with a wrong verifier.
    fn take(&self, code: &str, verifier: &str) -> Option<Pending> {
        let pending = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&secret_hash(code))?;
        (pending.made.elapsed() < LIFE
            && valid_verifier(verifier)
            && secret_hash(&pkce_s256(verifier)) == secret_hash(&pending.challenge))
        .then_some(pending)
    }
}

fn token_text(text: &str, sizes: std::ops::RangeInclusive<usize>) -> bool {
    sizes.contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
}

/// What the app asked with: its PKCE challenge and its own state. Both are
/// plain URL characters, so they go back into addresses and forms as they are.
struct Ask {
    challenge: String,
    state: String,
}

impl Ask {
    fn of(fields: &HashMap<String, String>) -> Option<Self> {
        let (challenge, state) = (field(fields, "challenge"), field(fields, "state"));
        (token_text(challenge, 43..=43) && token_text(state, 16..=128)).then(|| Self {
            challenge: challenge.to_owned(),
            state: state.to_owned(),
        })
    }
    fn query(raw: Option<String>) -> Option<Self> {
        Self::of(&pairs(&raw.unwrap_or_default())?)
    }
    fn confirm(&self) -> String {
        format!(
            "{CONFIRM}?challenge={}&state={}",
            self.challenge, self.state
        )
    }
    fn inputs(&self) -> String {
        format!(
            "<input type=\"hidden\" name=\"challenge\" value=\"{}\">\
<input type=\"hidden\" name=\"state\" value=\"{}\">",
            self.challenge, self.state
        )
    }
}

fn refuse(status: StatusCode, text: &str) -> Response {
    private(message(status, TITLE, text))
}
fn incomplete() -> Response {
    refuse(
        StatusCode::BAD_REQUEST,
        "Open this page from the Orkestr app.",
    )
}
fn try_again() -> Response {
    refuse(
        StatusCode::SERVICE_UNAVAILABLE,
        "Orkestr is not available right now. Try again in the app.",
    )
}

/// The browser comes here from another site, the sign-in of the gate, and so
/// without the session cookie (`SameSite=Strict`). This page goes on by itself;
/// that step starts on this site and carries the cookie.
async fn start(RawQuery(query): RawQuery) -> Response {
    let Some(ask) = Ask::query(query) else {
        return incomplete();
    };
    let next = ask.confirm();
    let body = format!("<p><a href=\"{}\">Continue</a></p>", escape(&next));
    let mut response = private(page(StatusCode::OK, TITLE, &body, "'none'"));
    if let Ok(value) = format!("0; url={next}").parse() {
        response.headers_mut().insert(header::REFRESH, value);
    }
    response
}

/// The owner and the exact credential of this browser's session.
async fn signed_in(state: &AppState, headers: &HeaderMap) -> Option<(OwnerId, String)> {
    let credential = browser::password_session(state, headers).await.ok()?;
    let owner = browser::owner(state, headers).await.ok()?;
    Some((owner, credential))
}

async fn confirm(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    let Some(ask) = Ask::query(query) else {
        return incomplete();
    };
    let (Some((owner, _)), Some(form_token)) = (
        signed_in(&state, &headers).await,
        browser::form_token(&headers),
    ) else {
        return sign_in_page(StatusCode::OK, &ask, "");
    };
    let Ok(name) = state.store.owner_name(&owner).await else {
        return try_again();
    };
    let body = format!(
        "<p>The Orkestr app on this iPhone can then read and write in all chats of \
<strong>{name}</strong> and answer questions there, until you end it under your signed-in devices.</p>\
<p>Connect only if you just tapped Sign in in the Orkestr app.</p>\
<form method=\"post\" action=\"{APPROVE}\">{inputs}\
<input type=\"hidden\" name=\"csrf_token\" value=\"{token}\">\
<button type=\"submit\">{TITLE}</button></form>",
        name = escape(&name),
        inputs = ask.inputs(),
        token = escape(&form_token),
    );
    // Chromium applies the form's policy to the redirect after the POST too.
    private(page(
        StatusCode::OK,
        TITLE,
        &body,
        "'self' com.orkestr.hush:",
    ))
}

/// For a browser the owner has not signed in with yet.
fn sign_in_page(status: StatusCode, ask: &Ask, problem: &str) -> Response {
    let problem = if problem.is_empty() {
        String::new()
    } else {
        format!("<p role=\"alert\"><strong>{}</strong></p>", escape(problem))
    };
    let body = format!(
        "{problem}<p>Sign in with your Orkestr name and password first.</p>\
<form method=\"post\" action=\"{LOGIN}\">{inputs}\
<p><label>Name<br><input name=\"username\" autocomplete=\"username\" autocapitalize=\"none\" maxlength=\"128\" required></label></p>\
<p><label>Password<br><input name=\"password\" type=\"password\" autocomplete=\"current-password\" maxlength=\"1024\" required></label></p>\
<button type=\"submit\">Sign in</button></form>",
        inputs = ask.inputs(),
    );
    private(page(status, TITLE, &body, "'self'"))
}

fn form(body: &Bytes) -> Option<HashMap<String, String>> {
    pairs(std::str::from_utf8(body).ok()?)
}

/// The website's ordinary sign-in, as a form. The guard checked the origin.
async fn login(
    State(state): State<AppState>,
    peer: Peer,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(fields) = form(&body) else {
        return incomplete();
    };
    let Some(ask) = Ask::of(&fields) else {
        return incomplete();
    };
    let credentials = Credentials {
        username: field(&fields, "username").to_owned(),
        password: field(&fields, "password").to_owned(),
    };
    let (owner, hash) = match auth::verify_credentials(&state, peer, Ok(Json(credentials))).await {
        Ok(verified) => verified,
        Err(AuthError::Limited(_)) => {
            return sign_in_page(
                StatusCode::TOO_MANY_REQUESTS,
                &ask,
                "Too many tries. Wait a few minutes.",
            );
        }
        Err(AuthError::Request(Error(status, ..))) if status.is_client_error() => {
            return sign_in_page(
                StatusCode::UNAUTHORIZED,
                &ask,
                "The name or the password is wrong.",
            );
        }
        Err(_) => return try_again(),
    };
    match browser::open_session(&state, &headers, &owner, &hash).await {
        Ok(Some(cookie)) => {
            let mut response = private(redirect(&ask.confirm()));
            if let Ok(value) = cookie.parse() {
                response.headers_mut().insert(header::SET_COOKIE, value);
            }
            response
        }
        Ok(None) => sign_in_page(
            StatusCode::UNAUTHORIZED,
            &ask,
            "The name or the password is wrong.",
        ),
        Err(_) => try_again(),
    }
}

/// The button. The guard checked the origin; the form carries the session's
/// CSRF token.
async fn approve(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(fields) = form(&body) else {
        return incomplete();
    };
    let Some(ask) = Ask::of(&fields) else {
        return incomplete();
    };
    let Some((_, credential)) = signed_in(&state, &headers).await else {
        return sign_in_page(StatusCode::UNAUTHORIZED, &ask, "");
    };
    if !browser::form_token_matches(&headers, field(&fields, "csrf_token")) {
        return refuse(StatusCode::FORBIDDEN, "Start again in the Orkestr app.");
    }
    let pending = Pending {
        challenge: ask.challenge,
        approver: Approver::of(&credential),
        device: AppDevice::Phone,
        made: Instant::now(),
    };
    match state.app_codes.add(pending) {
        Some(code) => private(redirect(&format!(
            "{RETURN}?code={code}&state={}",
            ask.state
        ))),
        None => try_again(),
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Exchange {
    code: String,
    verifier: String,
}

/// Counts a refusal against its source, which gets another answer after too
/// many. What is valid is never counted or held up, so that nobody else can
/// lock the owner out; 256 random bits need no limit of the whole server.
fn refused(limits: &Arc<AuthLimits>, peer: Peer, error: Error) -> AuthError {
    match limits.begin(&[Key::Source(peer)]) {
        Ok(_counted) => error.into(),
        Err(limited) => limited,
    }
}

/// The app's session for a code. Reachable without the host's gate. Every
/// wrong try gets the same answer.
async fn exchange(
    State(state): State<AppState>,
    peer: Peer,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, AuthError> {
    let rejected = || {
        let error = Error(
            StatusCode::UNAUTHORIZED,
            "app_code_rejected",
            "This code is not valid. Connect again in the app.",
        );
        refused(&state.auth_limits.app_code, peer, error)
    };
    // Another sign-in has no place here.
    if headers.contains_key(header::COOKIE) || headers.contains_key(header::AUTHORIZATION) {
        return Err(rejected());
    }
    let pending = serde_json::from_slice::<Exchange>(&body)
        .ok()
        .and_then(|ask| state.app_codes.take(&ask.code, &ask.verifier))
        .ok_or_else(rejected)?;
    let token = browser::session_token();
    let owner = state
        .store
        .save_approved_app_session(&browser::stored(&token), &pending.approver, pending.device)
        .await?
        .ok_or_else(rejected)?;
    let life = u32::try_from(DevicePolicy::APP.sliding_secs).unwrap_or(u32::MAX);
    Ok((
        [(header::SET_COOKIE, browser::cookie(&state, &token, life))],
        browser::body(&state, &owner, &token).await?,
    )
        .into_response())
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct WatchAsk {
    challenge: String,
}

/// A code for the Watch, for the signed-in iPhone. The Watch made the
/// challenge, so the iPhone cannot use the code itself. The guard checked the
/// session, its origin and its CSRF token.
async fn watch_code(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(ask): Json<WatchAsk>,
) -> Result<Response, Error> {
    let credential = browser::credential(&headers)?;
    if state.store.app_device(&credential).await?.as_deref() != Some(AppDevice::Phone.label()) {
        return Err(Error(
            StatusCode::FORBIDDEN,
            "app_iphone_required",
            "Only the signed-in iPhone connects a Watch",
        ));
    }
    if !token_text(&ask.challenge, 43..=43) {
        return Err(Error(
            StatusCode::BAD_REQUEST,
            "invalid_input",
            "Invalid challenge",
        ));
    }
    let pending = Pending {
        challenge: ask.challenge,
        approver: Approver::of(&credential),
        device: AppDevice::Watch,
        made: Instant::now(),
    };
    let code = state
        .app_codes
        .add(pending)
        .ok_or(StoreError::Unavailable)?;
    Ok(Json(serde_json::json!({ "code": code })).into_response())
}

/// For the proxy, before it lets a request of the app pass: 204 for a live
/// session of the app on one of the app's routes. A session of a browser does
/// not count; it comes through the gate of the website. Only 401 says that the
/// session has ended, and the app then signs out.
async fn gate(
    State(state): State<AppState>,
    peer: Peer,
    headers: HeaderMap,
) -> Result<StatusCode, AuthError> {
    let no = |error| refused(&state.auth_limits.app_gate, peer, error);
    let closed = |code| {
        Error(
            StatusCode::FORBIDDEN,
            code,
            "This is not open to the Orkestr app",
        )
    };
    let Ok(credential) = browser::credential(&headers) else {
        return Err(no(closed("app_session_required")));
    };
    match browser::owner(&state, &headers).await {
        Ok(_) => {}
        Err(Error(StatusCode::UNAUTHORIZED, ..)) => {
            return Err(no(Error(
                StatusCode::UNAUTHORIZED,
                "app_session_ended",
                "Sign in to Orkestr again.",
            )));
        }
        // Says nothing about the session.
        Err(error) => return Err(error.into()),
    }
    if state.store.app_device(&credential).await?.is_none() {
        return Err(no(closed("app_session_required")));
    }
    let text = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    match (text("x-forwarded-method"), text("x-forwarded-uri")) {
        (Some(method), Some(uri))
            if allowed(method, uri) && !headers.contains_key(header::UPGRADE) =>
        {
            Ok(StatusCode::NO_CONTENT)
        }
        _ => Err(closed("app_route_closed").into()),
    }
}

/// The app's routes, by the address as it was sent. Every part is plain
/// letters, digits, `-` and `_`, so no encoded or relative address fits.
fn allowed(method: &str, uri: &str) -> bool {
    let path = uri.split('?').next().unwrap_or_default();
    let Some(path) = path.strip_prefix("/api/v2/") else {
        return false;
    };
    let parts: Vec<&str> = path.split('/').collect();
    if !parts.iter().all(|part| token_text(part, 1..=128)) {
        return false;
    }
    match (method, parts.as_slice()) {
        // Never POST: that is the sign-in with the password.
        ("GET" | "DELETE", ["browser", "session"]) => true,
        ("GET", ["sidebar"] | ["ledger", "needs-you"] | ["task-center", "today"]) => true,
        ("PUT", ["sidebar", "read"]) => true,
        ("GET", ["chats", _, "messages"]) => true,
        ("POST", ["ledger", "commands"] | ["conversations"]) => true,
        ("POST", ["conversations", _, "messages" | "message-attachments"]) => true,
        ("POST", ["conversations", _, "inputs", _, "start"]) => true,
        ("GET", ["conversations", _, rest @ ..]) => matches!(
            rest,
            ["attachments", _, _]
                | ["encrypted-uploads", _]
                | ["encrypted-uploads", _, "chunks", _]
                | ["workspace"]
                | ["workspace", "file"]
        ),
        ("GET" | "POST", ["attachment-keys"]) => true,
        ("POST", ["attachment-keys", _, "verify" | "revoke"]) => true,
        ("PUT" | "DELETE", ["app", "push"]) => true,
        ("POST", ["app", "codes"]) => true,
        _ => false,
    }
}

#[cfg(test)]
#[path = "app_connect_tests.rs"]
mod tests;
