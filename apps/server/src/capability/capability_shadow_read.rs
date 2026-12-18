//! Private Core read API for a sealed capability observation window.

mod evidence;

use axum::{
    extract::{connect_info::Connected, ConnectInfo, Path, Request, State},
    http::{header, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use orkestr_v2_contracts::AGENT_TIMER_GRANT_HEADER;
use orkestr_v2_store_sqlite::capability_registry::read::TOKEN_HEADER;
use std::{
    fs,
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::{Path as FsPath, PathBuf},
    sync::Arc,
};
use tokio::{net::UnixListener, sync::Semaphore};

use evidence::{EvidenceError, Window, HOURS};

const UNIT_CGROUP: &str = "0::/system.slice/orkestr-capability-shadow.service";
const SOCKET: &str = "capability-shadow-read.sock";

#[derive(Clone, Copy)]
struct Peer {
    uid: u32,
    in_collector_unit: bool,
}

impl Connected<axum::serve::IncomingStream<'_, UnixListener>> for Peer {
    fn connect_info(stream: axum::serve::IncomingStream<'_, UnixListener>) -> Self {
        let Ok(peer) = stream.io().peer_cred() else {
            return Self {
                uid: 0,
                in_collector_unit: false,
            };
        };
        let in_collector_unit = peer.pid().is_some_and(|pid| {
            fs::File::open(format!("/proc/{pid}/cgroup"))
                .and_then(|file| {
                    let mut group = String::new();
                    file.take(256).read_to_string(&mut group)?;
                    Ok(group.trim_end() == UNIT_CGROUP)
                })
                .unwrap_or(false)
        });
        Self {
            uid: peer.uid(),
            in_collector_unit,
        }
    }
}

struct ReadState {
    path: PathBuf,
    window: Window,
    read_slot: Arc<Semaphore>,
}

/// Mounted only by explicit Core startup configuration. The router has no Store
/// handle, write methods, dispatch routes or public HTTP listener.
pub async fn serve(home: &FsPath, evidence: PathBuf) -> io::Result<tokio::task::JoinHandle<()>> {
    let uid = rustix::process::geteuid().as_raw();
    for dir in home.ancestors() {
        let meta = fs::symlink_metadata(dir)?;
        if !meta.is_dir()
            || ![0, uid].contains(&meta.uid())
            || meta.mode() & if dir == home { 0o077 } else { 0o022 } != 0
            || (dir == home && meta.uid() != uid)
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }

    let window = Window::open(&evidence)?;
    if window.collector_uid() == uid {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    // The Core home is mode 0700. Host bind-mounts only the socket into the
    // collector's namespace. The endpoint separately checks UID and cgroup.
    let listener = crate::capability_registry_http::bind_private_socket(home, SOCKET, uid, 0o666)?;
    let app = router(Arc::new(ReadState {
        path: evidence,
        window,
        read_slot: Arc::new(Semaphore::new(1)),
    }));
    Ok(tokio::spawn(async move {
        if axum::serve(listener, app.into_make_service_with_connect_info::<Peer>())
            .await
            .is_err()
        {
            eprintln!("capability shadow: Core read listener stopped");
        }
    }))
}

fn router(state: Arc<ReadState>) -> Router {
    Router::new()
        .route("/api/v2/capability-read/shadow/{hour}", get(page))
        .layer(middleware::from_fn_with_state(state.clone(), guard))
        .with_state(state)
}

async fn guard(State(state): State<Arc<ReadState>>, request: Request, next: Next) -> Response {
    let authorized_peer =
        request
            .extensions()
            .get::<ConnectInfo<Peer>>()
            .is_some_and(|ConnectInfo(peer)| {
                peer.uid != 0 && peer.uid == state.window.collector_uid() && peer.in_collector_unit
            });
    let mut response = if !authorized_peer
        || [
            header::AUTHORIZATION.as_str(),
            header::COOKIE.as_str(),
            header::ORIGIN.as_str(),
            TOKEN_HEADER,
            AGENT_TIMER_GRANT_HEADER,
        ]
        .iter()
        .any(|name| request.headers().contains_key(*name))
    {
        StatusCode::UNAUTHORIZED.into_response()
    } else {
        next.run(request).await
    };
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

async fn page(
    State(state): State<Arc<ReadState>>,
    method: Method,
    Path(hour): Path<u16>,
) -> Response {
    if method != Method::GET || hour >= HOURS {
        StatusCode::BAD_REQUEST.into_response()
    } else if let Ok(slot) = state.read_slot.clone().try_acquire_owned() {
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            match state
                .window
                .page(&state.path, hour, crate::ledger_observer::now_ms())
            {
                Ok(page) => Json(page).into_response(),
                Err(EvidenceError::Pending) => {
                    (StatusCode::ACCEPTED, Json(state.window.identity())).into_response()
                }
                Err(EvidenceError::Invalid) => StatusCode::CONFLICT.into_response(),
            }
        })
        .await
        .unwrap_or_else(|_| StatusCode::CONFLICT.into_response())
    } else {
        StatusCode::TOO_MANY_REQUESTS.into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{to_bytes, Body};
    use serde_json::json;
    use tower::ServiceExt;

    #[tokio::test]
    async fn shadow_read_guards_credentials_and_cache_at_the_router_boundary() {
        let start_ms = crate::ledger_observer::now_ms();
        let window = evidence::tests::window(start_ms);
        let identity = serde_json::to_value(window.identity()).unwrap();
        let state = Arc::new(ReadState {
            path: "/nonexistent".into(),
            window,
            read_slot: Arc::new(Semaphore::new(1)),
        });
        let app = router(state);
        let route = "/api/v2/capability-read/shadow/0";
        let bad_hour = "/api/v2/capability-read/shadow/invalid";
        let out_of_range = "/api/v2/capability-read/shadow/168";
        let denied = StatusCode::UNAUTHORIZED;
        let bad_request = StatusCode::BAD_REQUEST;
        let wrong_method = StatusCode::METHOD_NOT_ALLOWED;
        let mixed: &[&str] = &[TOKEN_HEADER, AGENT_TIMER_GRANT_HEADER];
        for (uid, in_collector_unit, method, uri, headers, status) in [
            (0, true, "GET", route, &[][..], denied),
            (42, true, "GET", route, &[], denied),
            (2000, false, "GET", route, &[], denied),
            (2000, true, "GET", route, &["authorization"], denied),
            (2000, true, "GET", route, &["cookie"], denied),
            (2000, true, "GET", route, &["origin"], denied),
            (2000, true, "GET", route, &[TOKEN_HEADER], denied),
            (
                2000,
                true,
                "GET",
                route,
                &[AGENT_TIMER_GRANT_HEADER],
                denied,
            ),
            (2000, true, "GET", route, mixed, denied),
            (2000, true, "POST", route, mixed, denied),
            (2000, true, "HEAD", route, &[], bad_request),
            (2000, true, "POST", route, &[], wrong_method),
            (2000, true, "GET", bad_hour, &[], bad_request),
            (2000, true, "GET", out_of_range, &[], bad_request),
            (2000, true, "GET", "/unknown", &[], StatusCode::NOT_FOUND),
            (2000, true, "GET", route, &[], StatusCode::ACCEPTED),
        ] {
            let mut request = Request::builder()
                .method(method)
                .uri(uri)
                .extension(ConnectInfo(Peer {
                    uid,
                    in_collector_unit,
                }));
            for name in headers {
                request = request.header(*name, "fixture");
            }
            let response = app
                .clone()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), status, "{method} {uri} {headers:?}");
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            if status == StatusCode::ACCEPTED {
                assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
                let raw = to_bytes(response.into_body(), 4096).await.unwrap();
                let body: serde_json::Value = serde_json::from_slice(&raw).unwrap();
                assert_eq!(
                    body,
                    json!({
                        "window_sha256": identity["window_sha256"], "start_ms": start_ms, "first_cursor": 7,
                    })
                );
            }
        }
    }
}
