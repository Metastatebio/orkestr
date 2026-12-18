use super::*;
use axum::{
    extract::{connect_info::Connected, ConnectInfo},
    serve::IncomingStream,
};
use std::{
    fs, io,
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    path::Path as FsPath,
};
use tokio::net::UnixListener;

const SOCKET_NAME: &str = "capability-registry.sock";

#[derive(Clone, Copy)]
struct BrokerPeer(bool);

impl Connected<IncomingStream<'_, UnixListener>> for BrokerPeer {
    fn connect_info(stream: IncomingStream<'_, UnixListener>) -> Self {
        Self(stream.io().peer_cred().is_ok_and(|peer| peer.uid() == 0))
    }
}

async fn read(
    State(state): State<AppState>,
    ConnectInfo(BrokerPeer(is_root)): ConnectInfo<BrokerPeer>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(page): Query<Page>,
) -> Result<Response, Error> {
    if !is_root {
        return Err(unauthorized());
    }
    let grant = crate::agent_timers_http::grant(&headers)?;
    let conversation = crate::conversation_resources_http::conversation(&id)?;
    Ok(reply(
        state
            .store
            .chat_capabilities(
                RegistryViewer::RunningAgent(&grant),
                &conversation,
                page.after,
            )
            .await
            .map_err(failure)?,
    ))
}

/// This router is served exclusively on the Core-owned private Unix socket.
/// Root supplies the chat of the original process-attested MCP caller.
pub fn serve_gateway_discovery(
    state: AppState,
    home: &FsPath,
) -> io::Result<tokio::task::JoinHandle<()>> {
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
    let path = home.join(SOCKET_NAME);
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
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    let app = router(state);
    Ok(tokio::spawn(async move {
        if axum::serve(
            listener,
            app.into_make_service_with_connect_info::<BrokerPeer>(),
        )
        .await
        .is_err()
        {
            eprintln!("capability registry: discovery socket stopped");
        }
    }))
}

fn router(state: AppState) -> Router {
    Router::new()
        .route(CHAT_REGISTRY_PATH, get(read))
        .with_state(state)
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
        let app = router(lab.state.clone());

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
        lab.finish().await;
    }
}
