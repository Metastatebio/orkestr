//! Desk view proxy for desks the host routes to Core: the desk's own web client and its
//! WebSocket under the desk's `view` path of the API, for the owner's session or for a chat
//! that holds the desk's live Core lease.

// Who may view:
// - the owner, by browser session (the session cookie is scoped to the API prefix, so the desk
//   client lives under it) or by machine bearer. A browser WebSocket must carry the configured
//   Origin.
// - a chat holding the desk's live Core lease: `x-orkestr-desktop-grant`, the conversation in
//   `x-orkestr-conversation-id` and the lease's token in `x-orkestr-desktop-fencing-token`, with
//   no cookie, bearer or Origin.
// Credentials are checked before the switch, so a refused caller cannot tell how a desk is
// routed. Anything else is refused before the desk is contacted. The upstream is always the desk's
// loopback web port from the host's routing file; no client header chooses it, and no credential
// header is forwarded. An open WebSocket is checked again every few seconds and closed when its
// authorization ends: the desk leaves Core or changes port, the owner's session ends, or the
// chat's lease is released, lost, idle, expired or taken over.
use crate::conversation_resources_http::conversation;
use crate::desktop_authority::{Authority, IDLE_RELEASE_MS};
use crate::desktop_http::{caller, idle_cutoff, Caller};
use crate::*;
use axum::extract::{Path, Request};
use axum::http::{HeaderName, HeaderValue, Method};
use axum::routing::any;
use orkestr_v2_store_sqlite::DesktopCaller;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

pub(crate) const CONVERSATION_HEADER: &str = "x-orkestr-conversation-id";
pub(crate) const FENCING_HEADER: &str = "x-orkestr-desktop-fencing-token";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const HEAD_TIMEOUT: Duration = Duration::from_secs(8);
const BODY_READ_TIMEOUT: Duration = Duration::from_secs(30);
const HEAD_MAX: usize = 16 * 1024;
#[cfg(not(test))]
const REVALIDATE: Duration = Duration::from_secs(2);
#[cfg(test)]
const REVALIDATE: Duration = Duration::from_millis(200);
/// Open desk WebSockets per process; the desk client opens one per view.
const SOCKETS_MAX: usize = 64;
static SOCKETS: AtomicUsize = AtomicUsize::new(0);

/// Request headers a desk's web client may need; nothing that identifies the viewer.
const REQUEST_HEADERS: [&str; 5] = [
    "accept",
    "accept-language",
    "if-none-match",
    "if-modified-since",
    "range",
];
const RESPONSE_HEADERS: [&str; 8] = [
    "content-type",
    "content-length",
    "content-encoding",
    "content-range",
    "accept-ranges",
    "last-modified",
    "etag",
    "vary",
];

pub(crate) fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v2/desktops/{slug}/view", any(view))
        .route("/api/v2/desktops/{slug}/view/", any(view))
        .route("/api/v2/desktops/{slug}/view/{*rest}", any(view_rest))
}

/// The view path of a Core desk's client, relative to the app origin.
pub(crate) fn view_url(slug: &str) -> String {
    format!(
        "/api/v2/desktops/{slug}/view/vnc.html?path=api/v2/desktops/{slug}/view/websockify&autoconnect=true&resize=remote"
    )
}

enum Viewer {
    Owner(HeaderMap),
    Holder {
        grant: String,
        conversation: ConversationId,
        token: String,
    },
}

async fn view(state: State<AppState>, Path(slug): Path<String>, request: Request) -> Response {
    serve(state, slug, request).await
}
async fn view_rest(
    state: State<AppState>,
    Path((slug, _)): Path<(String, String)>,
    request: Request,
) -> Response {
    serve(state, slug, request).await
}

async fn serve(State(state): State<AppState>, slug: String, request: Request) -> Response {
    match proxy(&state, &slug, request).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

async fn proxy(state: &AppState, slug: &str, request: Request) -> Result<Response, Error> {
    if !desktop_slug_valid(slug) {
        return Err(not_found());
    }
    if !matches!(*request.method(), Method::GET | Method::HEAD) {
        return Err(Error(
            StatusCode::METHOD_NOT_ALLOWED,
            "method_not_allowed",
            "The desk view is read with GET",
        ));
    }
    let websocket = websocket_request(request.headers());
    let (viewer, port) = authorize(state, slug, request.headers(), websocket).await?;
    let target = upstream_target(slug, request.uri())?;
    if websocket {
        websocket_proxy(state, slug, viewer, port, &target, request).await
    } else {
        http_proxy(port, &target, request.method(), request.headers()).await
    }
}

async fn authorize(
    state: &AppState,
    slug: &str,
    headers: &HeaderMap,
    websocket: bool,
) -> Result<(Viewer, u16), Error> {
    // Credentials first: a refused caller gets the same answer for a Core desk, a V1 desk and
    // an unknown one, so the switch is never revealed to it.
    let routing = state.desk_routing.authority(slug);
    let idle = match routing {
        Ok(Authority::Core {
            idle_release_ms, ..
        }) => idle_release_ms,
        _ => IDLE_RELEASE_MS,
    };
    let viewer = if headers.contains_key(DESKTOP_GRANT_HEADER) {
        let Caller::Grant(grant) = caller(state, headers).await? else {
            return Err(unauthorized());
        };
        let conversation = conversation(single(headers, CONVERSATION_HEADER)?)?;
        let token = single(headers, FENCING_HEADER)?.to_owned();
        state
            .store
            .core_desktop_lease_live(
                DesktopCaller::Grant(&grant),
                &conversation,
                slug,
                &token,
                idle_cutoff(idle),
            )
            .await
            .map_err(|_| denied())?;
        Viewer::Holder {
            grant,
            conversation,
            token,
        }
    } else {
        if websocket
            && headers.contains_key(header::COOKIE)
            && !headers.contains_key(header::ORIGIN)
        {
            return Err(Error(
                StatusCode::FORBIDDEN,
                "origin_required",
                "A browser desk view needs its Origin",
            ));
        }
        crate::owner(state, headers).await?;
        Viewer::Owner(headers.clone())
    };
    match routing.map_err(|e| e.error())? {
        Authority::Core { web_port, .. } => Ok((viewer, web_port)),
        Authority::V1 => Err(not_found()),
    }
}

/// An open view stays only while the desk is still a Core desk on the same port and the
/// viewer's own authorization holds; a switch-back hands the desk's view to V1.
async fn still_allowed(state: &AppState, slug: &str, viewer: &Viewer, port: u16) -> bool {
    let idle = match state.desk_routing.authority(slug) {
        Ok(Authority::Core {
            web_port,
            idle_release_ms,
            ..
        }) if web_port == port => idle_release_ms,
        _ => return false,
    };
    match viewer {
        Viewer::Owner(headers) => crate::owner(state, headers).await.is_ok(),
        Viewer::Holder {
            grant,
            conversation,
            token,
        } => state
            .store
            .core_desktop_lease_live(
                DesktopCaller::Grant(grant),
                conversation,
                slug,
                token,
                idle_cutoff(idle),
            )
            .await
            .is_ok(),
    }
}

fn single<'a>(headers: &'a HeaderMap, name: &str) -> Result<&'a str, Error> {
    let mut values = headers.get_all(name).iter();
    let value = values.next().ok_or_else(denied)?;
    if values.next().is_some() {
        return Err(denied());
    }
    value.to_str().map_err(|_| denied())
}

fn not_found() -> Error {
    Error(
        StatusCode::NOT_FOUND,
        "desktop_not_routed_to_core",
        "This desk is not served here",
    )
}
fn denied() -> Error {
    Error(
        StatusCode::FORBIDDEN,
        "desktop_view_denied",
        "This desk view needs the desk's live lease",
    )
}
fn bad_gateway(code: &'static str) -> Error {
    Error(StatusCode::BAD_GATEWAY, code, "The desk did not answer")
}

fn websocket_request(headers: &HeaderMap) -> bool {
    let upgrade = headers
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    let connection = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|v| v.trim().eq_ignore_ascii_case("upgrade"));
    upgrade && connection
}

/// `/{rest}?{query}` on the desk, from the raw request path: no dot segments, encoded dots,
/// backslashes or NULs. An empty rest is the desk client's page.
fn upstream_target(slug: &str, uri: &axum::http::Uri) -> Result<String, Error> {
    let prefix = format!("/api/v2/desktops/{slug}/view");
    let tail = uri.path().strip_prefix(&prefix).ok_or_else(not_found)?;
    let lower = tail.to_ascii_lowercase();
    if tail.contains('\\')
        || lower.contains("%2e")
        || lower.contains("%5c")
        || lower.contains("%00")
        || lower.contains("%2f")
        || tail
            .split('/')
            .any(|segment| segment == ".." || segment == ".")
    {
        return Err(Error(
            StatusCode::BAD_REQUEST,
            "desktop_view_path_invalid",
            "Invalid desk view path",
        ));
    }
    let path = match tail {
        "" | "/" => "/vnc.html",
        other => other,
    };
    Ok(match uri.query() {
        Some(query) => format!("{path}?{query}"),
        None => path.to_owned(),
    })
}

async fn connect(port: u16) -> Result<TcpStream, Error> {
    tokio::time::timeout(
        CONNECT_TIMEOUT,
        TcpStream::connect(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)),
    )
    .await
    .map_err(|_| bad_gateway("desktop_upstream_timeout"))?
    .map_err(|_| bad_gateway("desktop_upstream_unavailable"))
}

fn header_line(name: &str, value: &HeaderValue) -> Option<String> {
    let value = value.to_str().ok()?;
    (!value.contains(['\r', '\n'])).then(|| format!("{name}: {value}\r\n"))
}

struct Head {
    status: u16,
    headers: Vec<(String, String)>,
    rest: Vec<u8>,
}

/// The upstream response head; the bytes after it stay in `rest`.
async fn read_head(socket: &mut TcpStream) -> Result<Head, Error> {
    let read = async {
        let mut raw = Vec::new();
        let mut buffer = [0_u8; 4096];
        loop {
            if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                return Ok::<_, Error>((raw.clone(), end));
            }
            if raw.len() > HEAD_MAX {
                return Err(bad_gateway("desktop_upstream_invalid"));
            }
            let n = socket
                .read(&mut buffer)
                .await
                .map_err(|_| bad_gateway("desktop_upstream_unavailable"))?;
            if n == 0 {
                return Err(bad_gateway("desktop_upstream_invalid"));
            }
            raw.extend_from_slice(&buffer[..n]);
        }
    };
    let (raw, end) = tokio::time::timeout(HEAD_TIMEOUT, read)
        .await
        .map_err(|_| bad_gateway("desktop_upstream_timeout"))??;
    let head =
        std::str::from_utf8(&raw[..end]).map_err(|_| bad_gateway("desktop_upstream_invalid"))?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    if !status_line.starts_with("HTTP/1.") {
        return Err(bad_gateway("desktop_upstream_invalid"));
    }
    let status = status_line
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|s| (100..600).contains(s))
        .ok_or_else(|| bad_gateway("desktop_upstream_invalid"))?;
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    Ok(Head {
        status,
        headers,
        rest: raw[end + 4..].to_vec(),
    })
}

/// One HTTP/1.0 exchange: the desk answers without chunking and closes, so the body is
/// everything until EOF and is streamed through unchanged.
async fn http_proxy(
    port: u16,
    target: &str,
    method: &Method,
    headers: &HeaderMap,
) -> Result<Response, Error> {
    let started = std::time::Instant::now();
    let mut socket = connect(port).await?;
    let mut request =
        format!("{method} {target} HTTP/1.0\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
    for name in REQUEST_HEADERS {
        if let Some(line) = headers.get(name).and_then(|v| header_line(name, v)) {
            request.push_str(&line);
        }
    }
    request.push_str("\r\n");
    socket
        .write_all(request.as_bytes())
        .await
        .map_err(|_| bad_gateway("desktop_upstream_unavailable"))?;
    let head = read_head(&mut socket).await?;
    crate::observability::upstream(
        "desk",
        "GET /api/v2/desktops/{id}/view".into(),
        head.status,
        started,
    );
    let status =
        StatusCode::from_u16(head.status).map_err(|_| bad_gateway("desktop_upstream_invalid"))?;
    let first = head.rest;
    let body = async_stream::stream! {
        if !first.is_empty() {
            yield Ok::<Vec<u8>, std::io::Error>(first);
        }
        let mut buffer = vec![0_u8; 16 * 1024];
        loop {
            match tokio::time::timeout(BODY_READ_TIMEOUT, socket.read(&mut buffer)).await {
                Ok(Ok(0)) => break,
                Ok(Ok(n)) => yield Ok(buffer[..n].to_vec()),
                Ok(Err(error)) => {
                    yield Err(error);
                    break;
                }
                Err(_) => {
                    yield Err(std::io::Error::from(std::io::ErrorKind::TimedOut));
                    break;
                }
            }
        }
    };
    let mut response = Response::new(axum::body::Body::from_stream(body));
    *response.status_mut() = status;
    for (name, value) in head.headers {
        if RESPONSE_HEADERS.contains(&name.as_str()) {
            if let (Ok(name), Ok(value)) = (
                HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_str(&value),
            ) {
                response.headers_mut().append(name, value);
            }
        }
    }
    Ok(response)
}

/// Releases a socket slot when the proxied WebSocket ends.
struct Slot;
impl Slot {
    fn take() -> Option<Self> {
        let taken = SOCKETS.fetch_add(1, Ordering::SeqCst);
        if taken >= SOCKETS_MAX {
            SOCKETS.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(Slot)
    }
}
impl Drop for Slot {
    fn drop(&mut self) {
        SOCKETS.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn websocket_proxy(
    state: &AppState,
    slug: &str,
    viewer: Viewer,
    port: u16,
    target: &str,
    mut request: Request,
) -> Result<Response, Error> {
    let headers = request.headers();
    let key = headers
        .get("sec-websocket-key")
        .and_then(|v| v.to_str().ok())
        .filter(|k| (16..=64).contains(&k.len()) && k.bytes().all(|b| b.is_ascii_graphic()))
        .ok_or(Error(
            StatusCode::BAD_REQUEST,
            "websocket_invalid",
            "Invalid WebSocket request",
        ))?;
    if headers
        .get("sec-websocket-version")
        .and_then(|v| v.to_str().ok())
        != Some("13")
    {
        return Err(Error(
            StatusCode::BAD_REQUEST,
            "websocket_invalid",
            "Invalid WebSocket request",
        ));
    }
    let slot = Slot::take().ok_or(Error(
        StatusCode::SERVICE_UNAVAILABLE,
        "desktop_view_busy",
        "Too many open desk views",
    ))?;
    let mut upstream = connect(port).await?;
    let mut handshake = format!(
        "GET {target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n"
    );
    for name in ["sec-websocket-protocol", "sec-websocket-extensions"] {
        if let Some(line) = headers.get(name).and_then(|v| header_line(name, v)) {
            handshake.push_str(&line);
        }
    }
    handshake.push_str("\r\n");
    upstream
        .write_all(handshake.as_bytes())
        .await
        .map_err(|_| bad_gateway("desktop_upstream_unavailable"))?;
    let head = read_head(&mut upstream).await?;
    if head.status != 101 {
        return Err(bad_gateway("desktop_websocket_upgrade_failed"));
    }
    let on_upgrade = hyper::upgrade::on(&mut request);
    let mut response = Response::new(axum::body::Body::empty());
    *response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    let out = response.headers_mut();
    out.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    out.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
    for (name, value) in &head.headers {
        if matches!(
            name.as_str(),
            "sec-websocket-accept" | "sec-websocket-protocol" | "sec-websocket-extensions"
        ) {
            if let (Ok(name), Ok(value)) = (
                HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_str(value),
            ) {
                out.insert(name, value);
            }
        }
    }
    let state = state.clone();
    let slug = slug.to_owned();
    let early = head.rest;
    tokio::spawn(async move {
        let _slot = slot;
        let Ok(upgraded) = on_upgrade.await else {
            return;
        };
        let mut client = hyper_util::rt::TokioIo::new(upgraded);
        if !early.is_empty() && client.write_all(&early).await.is_err() {
            return;
        }
        let watch = async {
            loop {
                tokio::time::sleep(REVALIDATE).await;
                if !still_allowed(&state, &slug, &viewer, port).await {
                    return;
                }
            }
        };
        tokio::select! {
            _ = tokio::io::copy_bidirectional(&mut client, &mut upstream) => {}
            _ = watch => {}
        }
        let _ = upstream.shutdown().await;
        let _ = client.shutdown().await;
    });
    Ok(response)
}

#[cfg(test)]
#[path = "desktop_proxy_http_tests.rs"]
mod tests;
