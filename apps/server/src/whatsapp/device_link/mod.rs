//! Owner device-link page and client for the host's fixed relink operations.
use crate::*;
use axum::{
    extract::{Extension, Path, Request},
    http::Method,
    middleware::Next,
    response::Html,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::PathBuf;

const DEFAULT_SOCKET: &str = "/run/orkestr-wa-relink/control.sock";
const PAGE: &str = "/api/v2/whatsapp-device-link";
const API: &str = PAGE;
const PAGE_HTML: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../ui/assets/owner/whatsapp-device-link/page.html"
));
const PAGE_SCRIPT: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../ui/assets/owner/whatsapp-device-link/page.js"
));
const PAGE_POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'unsafe-inline'; connect-src 'self'; img-src blob:; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";
const QR_POLICY: &str = "sandbox; default-src 'none'; frame-ancestors 'none'; base-uri 'none'";

#[derive(Clone)]
struct Host {
    socket: PathBuf,
    uid: u32,
}

pub(crate) fn router() -> Router<AppState> {
    let socket = std::env::var_os("ORKESTR_V2_WA_RELINK_SOCKET")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| PathBuf::from(DEFAULT_SOCKET));
    routes(Host { socket, uid: 0 })
}

fn routes(host: Host) -> Router<AppState> {
    Router::new()
        .route(PAGE, get(page))
        .route(&format!("{PAGE}/page.js"), get(script))
        .route(&format!("{API}/bridges"), get(bridges))
        .route(&format!("{API}/{{bridge}}/status"), get(status))
        .route(&format!("{API}/{{bridge}}/qr"), get(qr))
        .route(&format!("{API}/{{bridge}}/{{op}}"), post(action))
        .layer(Extension(host))
}

/// Include requests rejected by the outer Core request guard.
pub(crate) async fn never_cache_qr(request: Request, next: Next) -> Response {
    let qr = request
        .uri()
        .path()
        .strip_prefix(API)
        .is_some_and(|tail| tail.starts_with('/') && tail.ends_with("/qr"));
    let mut response = next.run(request).await;
    if qr {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    }
    response
}

async fn page(State(state): State<AppState>, headers: HeaderMap) -> Result<Response, Error> {
    browser::password_session(&state, &headers).await?;
    Ok((
        [
            (header::CONTENT_SECURITY_POLICY, PAGE_POLICY),
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        Html(PAGE_HTML),
    )
        .into_response())
}

async fn script(State(state): State<AppState>, headers: HeaderMap) -> Result<Response, Error> {
    browser::password_session(&state, &headers).await?;
    Ok((
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        PAGE_SCRIPT,
    )
        .into_response())
}

#[derive(Deserialize, serde::Serialize)]
struct Bridge {
    id: String,
    label: String,
    pair_code: bool,
    #[serde(default)]
    manual_start: bool,
}

#[derive(Deserialize, serde::Serialize)]
struct BridgeList {
    bridges: Vec<Bridge>,
}

#[derive(Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Restricted,
    Starting,
    Launching,
    Linking,
    Restoring,
}

#[derive(Deserialize, serde::Serialize)]
struct BridgeStatus {
    phase: Phase,
    attempt: Option<String>,
    active: bool,
    health_known: bool,
    authenticated: bool,
    ready: bool,
    qr_available: bool,
}

#[derive(Deserialize)]
struct Qr {
    svg: String,
    generated_at_ms: u64,
}

#[derive(Deserialize, serde::Serialize)]
struct PairCode {
    code: String,
}

fn unavailable() -> Error {
    Error(
        StatusCode::SERVICE_UNAVAILABLE,
        "device_link_unavailable",
        "WhatsApp device linking is unavailable on this host.",
    )
}

fn host_error(code: Option<&str>) -> Error {
    let status = StatusCode::CONFLICT;
    match code {
        Some("already_authenticated") => Error(
            status,
            "already_authenticated",
            "This bridge is already linked.",
        ),
        Some("health_unknown") => Error(
            status,
            "health_unknown",
            "The bridge is running but its sign-in status is unavailable.",
        ),
        Some("busy") => Error(
            status,
            "busy",
            "The bridge is switching services. Try again shortly.",
        ),
        Some("relink_in_progress") => Error(
            status,
            "relink_in_progress",
            "Device linking is already in progress.",
        ),
        Some("attempt_changed") => Error(
            status,
            "attempt_changed",
            "The WhatsApp linking attempt has changed.",
        ),
        Some("restore_pending" | "stop_incomplete") => Error(
            status,
            "busy",
            "The bridge is still restoring its services.",
        ),
        Some("bridge_not_ready") => Error(
            status,
            "bridge_not_ready",
            "WhatsApp is still getting ready.",
        ),
        Some("relink_inactive" | "qr_unavailable" | "bridge_not_waiting") => Error(
            status,
            "link_material_unavailable",
            "A current linking credential is unavailable.",
        ),
        Some("pair_code_unavailable") => Error(
            status,
            "pair_code_unavailable",
            "A pairing code is unavailable. Try scanning the QR.",
        ),
        Some("unknown_bridge") => Error(
            StatusCode::NOT_FOUND,
            "unknown_bridge",
            "WhatsApp bridge not found.",
        ),
        _ => unavailable(),
    }
}

fn valid_bridge(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 48
        && !id.starts_with('-')
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

#[cfg(unix)]
async fn host_request(
    host: &Host,
    bridge: Option<&str>,
    op: &str,
    attempt: Option<&str>,
) -> Result<Value, Error> {
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::UnixStream,
    };

    let operation = async {
        let stream = UnixStream::connect(&host.socket).await.ok()?;
        if stream.peer_cred().ok()?.uid() != host.uid {
            return None;
        }
        let mut stream = BufReader::new(stream);
        let mut request = serde_json::to_vec(&json!({
            "version": 1, "op": op, "bridge": bridge, "attempt": attempt
        }))
        .ok()?;
        request.push(b'\n');
        stream.get_mut().write_all(&request).await.ok()?;
        let mut line = Vec::new();
        (&mut stream)
            .take(160 * 1024)
            .read_until(b'\n', &mut line)
            .await
            .ok()?;
        if line.last() != Some(&b'\n') {
            return None;
        }
        serde_json::from_slice::<Value>(&line).ok()
    };
    let value = tokio::time::timeout(Duration::from_secs(8), operation)
        .await
        .ok()
        .flatten()
        .ok_or_else(unavailable)?;
    match value["ok"].as_bool() {
        Some(true) => Ok(value),
        Some(false) => Err(host_error(value["error"].as_str())),
        None => Err(unavailable()),
    }
}

#[cfg(not(unix))]
async fn host_request(
    _host: &Host,
    _bridge: Option<&str>,
    _op: &str,
    _attempt: Option<&str>,
) -> Result<Value, Error> {
    Err(unavailable())
}

fn valid_attempt(attempt: &str) -> bool {
    attempt.len() == 32
        && attempt
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn attempt_header(headers: &HeaderMap) -> Result<&str, Error> {
    let mut values = headers.get_all("x-orkestr-relink-attempt").iter();
    let attempt = values.next().and_then(|value| value.to_str().ok());
    match attempt {
        Some(id) if valid_attempt(id) && values.next().is_none() => Ok(id),
        _ => Err(Error(
            StatusCode::BAD_REQUEST,
            "invalid_attempt",
            "A current WhatsApp linking attempt is required.",
        )),
    }
}

async fn for_bridge(
    host: &Host,
    bridge: &str,
    op: &str,
    attempt: Option<&str>,
) -> Result<Value, Error> {
    if !valid_bridge(bridge) {
        return Err(host_error(Some("unknown_bridge")));
    }
    host_request(host, Some(bridge), op, attempt).await
}

async fn bridges(
    State(state): State<AppState>,
    Extension(host): Extension<Host>,
    headers: HeaderMap,
) -> Result<Json<BridgeList>, Error> {
    browser::password_session(&state, &headers).await?;
    let value = host_request(&host, None, "status", None).await?;
    let list: BridgeList = serde_json::from_value(value).map_err(|_| unavailable())?;
    if list.bridges.iter().any(|bridge| !valid_bridge(&bridge.id)) {
        return Err(unavailable());
    }
    Ok(Json(list))
}

async fn status(
    State(state): State<AppState>,
    Extension(host): Extension<Host>,
    Path(bridge): Path<String>,
    headers: HeaderMap,
) -> Result<Json<BridgeStatus>, Error> {
    browser::password_session(&state, &headers).await?;
    let value = for_bridge(&host, &bridge, "status", None).await?;
    let status: BridgeStatus = serde_json::from_value(value).map_err(|_| unavailable())?;
    if !matches!(
        (&status.phase, status.attempt.as_deref()),
        (Phase::Restricted, None) | (Phase::Restoring, None)
    ) && !status.attempt.as_deref().is_some_and(valid_attempt)
    {
        return Err(unavailable());
    }
    Ok(Json(status))
}

async fn qr(
    State(state): State<AppState>,
    Extension(host): Extension<Host>,
    Path(bridge): Path<String>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, Error> {
    browser::password_session(&state, &headers).await?;
    let value = for_bridge(&host, &bridge, "qr", Some(attempt_header(&headers)?)).await?;
    browser::password_session(&state, &headers).await?;
    let qr: Qr = serde_json::from_value(value).map_err(|_| unavailable())?;
    Ok((
        [
            (header::CONTENT_TYPE, "image/svg+xml; charset=utf-8"),
            (header::CONTENT_SECURITY_POLICY, QR_POLICY),
            (header::REFERRER_POLICY, "no-referrer"),
            (
                header::HeaderName::from_static("cross-origin-resource-policy"),
                "same-origin",
            ),
        ],
        [("x-qr-generated-at-ms", qr.generated_at_ms.to_string())],
        qr.svg,
    ))
}

async fn action(
    State(state): State<AppState>,
    Extension(host): Extension<Host>,
    Path((bridge, op)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, Error> {
    browser::password_session(&state, &headers).await?;
    browser::guard(&state, &Method::POST, API, &headers).await?;
    let op = match op.as_str() {
        "start" => "start",
        "finish" => "finish",
        "abort" => "abort",
        "pair-code" => "pair-code",
        _ => return Err(host_error(Some("unknown_bridge"))),
    };
    let attempt = if op == "start" {
        None
    } else {
        Some(attempt_header(&headers)?)
    };
    let value = for_bridge(&host, &bridge, op, attempt).await?;
    if op != "pair-code" {
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    browser::password_session(&state, &headers).await?;
    let code: PairCode = serde_json::from_value(value).map_err(|_| unavailable())?;
    if !(6..=16).contains(&code.code.len())
        || !code
            .code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(unavailable());
    }
    Ok(Json(code).into_response())
}

#[cfg(all(test, unix))]
mod tests;
