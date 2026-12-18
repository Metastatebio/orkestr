use super::*;
use axum::{extract::connect_info::Connected, serve::IncomingStream};
use std::{
    fs, io,
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    path::Path as FsPath,
};
use tokio::net::UnixListener;

const SOCKET_NAME: &str = "capability-registry.sock";
const READ_SOCKET: &str = "capability-read.sock";

impl Connected<IncomingStream<'_, UnixListener>> for crate::capability_read_http::RunnerPeer {
    fn connect_info(stream: IncomingStream<'_, UnixListener>) -> Self {
        Self(stream.io().peer_cred().is_ok_and(|peer| peer.uid() > 0))
    }
}

impl Connected<IncomingStream<'_, UnixListener>> for BrokerPeer {
    fn connect_info(stream: IncomingStream<'_, UnixListener>) -> Self {
        Self(stream.io().peer_cred().is_ok_and(|peer| peer.uid() == 0))
    }
}

/// This router is served exclusively on the Core-owned private Unix socket.
/// Root supplies the chat of the original process-attested MCP caller.
pub async fn serve_gateway_discovery(
    state: AppState,
    home: &FsPath,
    gateway_enabled: bool,
) -> io::Result<Option<tokio::task::JoinHandle<()>>> {
    let recovery = state
        .store
        .dispatch_migration_applied()
        .await
        .map_err(|_| io::Error::other("capability dispatch migration unavailable"))?;
    if !gateway_enabled && !recovery {
        return Ok(None);
    }
    let uid = rustix::process::geteuid().as_raw();
    for dir in home.ancestors() {
        let meta = fs::symlink_metadata(dir)?;
        if !meta.is_dir()
            || ![0, uid].contains(&meta.uid())
            || meta.mode() & if dir == home { 0o077 } else { 0o022 } != 0
            || (dir == home && meta.uid() != uid)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "capability registry socket custody",
            ));
        }
    }
    let listener = bind(home, SOCKET_NAME, uid, 0o600)?;
    let version = (gateway_enabled && recovery)
        .then_some(orkestr_v2_store_sqlite::capability_registry::read::DISPATCH_VERSION)
        .flatten();
    let read = if version.is_some() {
        Some(bind(home, READ_SOCKET, uid, 0o660)?)
    } else {
        None
    };
    let discovery_routes = if gateway_enabled {
        chat_routes()
    } else {
        Router::new()
    };
    let app = discovery_routes
        .merge(super::dispatch::router(recovery, version))
        .with_state(state.clone());
    Ok(Some(tokio::spawn(async move {
        let discovery = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<BrokerPeer>(),
        );
        if let Some(read) = read {
            use crate::capability_read_http::{private_router, RunnerPeer};
            let app = private_router().with_state(state);
            let reads = axum::serve(
                read,
                app.into_make_service_with_connect_info::<RunnerPeer>(),
            );
            tokio::select! {
                _ = discovery => (),
                _ = reads => (),
            }
            eprintln!("capability registry: private listener stopped");
        } else if discovery.await.is_err() {
            eprintln!("capability registry: discovery socket stopped");
        }
    })))
}

pub(crate) fn bind(home: &FsPath, name: &str, uid: u32, mode: u32) -> io::Result<UnixListener> {
    let path = home.join(name);
    if let Ok(meta) = fs::symlink_metadata(&path) {
        if !meta.file_type().is_socket() || meta.uid() != uid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "capability registry socket custody",
            ));
        }
        match std::os::unix::net::UnixStream::connect(&path) {
            Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
                fs::remove_file(&path)?
            }
            Err(error) => return Err(error),
            Ok(_) => return Err(io::ErrorKind::AddrInUse.into()),
        }
    }
    let listener = UnixListener::bind(&path)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
    Ok(listener)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation_resources_http::tests::case;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    #[tokio::test]
    async fn private_read_requires_root_peer_and_exact_chat_grant() {
        let lab = case().await;
        let (owner, _) = lab
            .state
            .store
            .credentials("synthetic-owner")
            .await
            .unwrap()
            .unwrap();
        let issued = lab
            .state
            .store
            .issue_agent_timer_grant(&lab.bearer, &owner, &lab.conversation)
            .await
            .unwrap();
        let app = chat_routes().with_state(lab.state.clone());

        for (root, path, headers, expected) in [
            (
                false,
                lab.path("/capabilities"),
                vec![AGENT_TIMER_GRANT_HEADER],
                StatusCode::UNAUTHORIZED,
            ),
            (
                true,
                lab.path("/capabilities"),
                vec![],
                StatusCode::UNAUTHORIZED,
            ),
            (
                true,
                lab.path("/capabilities"),
                vec![AGENT_TIMER_GRANT_HEADER, AGENT_TIMER_GRANT_HEADER],
                StatusCode::UNAUTHORIZED,
            ),
            (
                true,
                lab.path("/capabilities"),
                vec![AGENT_TIMER_GRANT_HEADER, "cookie"],
                StatusCode::UNAUTHORIZED,
            ),
            (
                true,
                "/api/v2/conversations/22222222-2222-4222-8222-222222222222/capabilities".into(),
                vec![AGENT_TIMER_GRANT_HEADER],
                StatusCode::UNAUTHORIZED,
            ),
            (
                true,
                lab.path("/capabilities"),
                vec![AGENT_TIMER_GRANT_HEADER],
                StatusCode::CONFLICT,
            ),
        ] {
            let mut request = Request::builder()
                .uri(path)
                .extension(ConnectInfo(BrokerPeer(root)));
            for header in headers {
                request = request.header(header, &issued.grant);
            }
            let response = app
                .clone()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
        }
        for suffix in ["/capabilities/view", "/capabilities/caps"] {
            let path = lab.path(suffix);
            for (root, expected) in [
                (false, StatusCode::UNAUTHORIZED),
                (true, StatusCode::CONFLICT),
            ] {
                let request = Request::builder()
                    .uri(&path)
                    .extension(ConnectInfo(BrokerPeer(root)))
                    .header(AGENT_TIMER_GRANT_HEADER, &issued.grant)
                    .body(Body::empty())
                    .unwrap();
                assert_eq!(
                    app.clone().oneshot(request).await.unwrap().status(),
                    expected
                );
            }
        }
        lab.finish().await;
    }
}
