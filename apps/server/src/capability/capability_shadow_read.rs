//! Private Core read API for a sealed capability observation window.

mod evidence;

use axum::{
    extract::{connect_info::Connected, ConnectInfo, Path, State},
    http::{header, HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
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
        .with_state(state)
}

async fn page(
    State(state): State<Arc<ReadState>>,
    ConnectInfo(peer): ConnectInfo<Peer>,
    method: Method,
    headers: HeaderMap,
    Path(hour): Path<u16>,
) -> Response {
    let mut response = if peer.uid == 0
        || peer.uid != state.window.collector_uid()
        || !peer.in_collector_unit
        || [header::AUTHORIZATION, header::COOKIE, header::ORIGIN]
            .iter()
            .any(|name| headers.contains_key(name))
    {
        StatusCode::UNAUTHORIZED.into_response()
    } else if method != Method::GET || hour >= HOURS {
        StatusCode::BAD_REQUEST.into_response()
    } else if let Ok(slot) = state.read_slot.clone().try_acquire_owned() {
        let result = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            state
                .window
                .page(&state.path, hour, crate::ledger_observer::now_ms())
                .and_then(|page| serde_json::to_value(page).map_err(|_| EvidenceError::Invalid))
        })
        .await;
        match result {
            Ok(Ok(page)) => Json(page).into_response(),
            Ok(Err(EvidenceError::Pending)) => StatusCode::ACCEPTED.into_response(),
            _ => StatusCode::CONFLICT.into_response(),
        }
    } else {
        StatusCode::TOO_MANY_REQUESTS.into_response()
    };
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    #[tokio::test]
    async fn shadow_read_requires_uid_and_unit_and_exposes_only_get() {
        let state = Arc::new(ReadState {
            path: "/nonexistent".into(),
            window: evidence::tests::window(),
            read_slot: Arc::new(Semaphore::new(1)),
        });
        let app = router(state);
        for (uid, in_collector_unit, request, status) in [
            (0, true, "GET", StatusCode::UNAUTHORIZED),
            (42, true, "GET", StatusCode::UNAUTHORIZED),
            (2000, false, "GET", StatusCode::UNAUTHORIZED),
            (2000, true, "HEAD", StatusCode::BAD_REQUEST),
            (2000, true, "POST", StatusCode::METHOD_NOT_ALLOWED),
            (2000, true, "GET", StatusCode::CONFLICT),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(request)
                        .uri("/api/v2/capability-read/shadow/0")
                        .extension(ConnectInfo(Peer {
                            uid,
                            in_collector_unit,
                        }))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), status);
        }
    }
}
