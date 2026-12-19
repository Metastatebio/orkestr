use super::{
    DispatchError, Dispatcher, Envelope, Routes, Switch, MAX_ENVELOPE_BYTES, MAX_MESSAGE_BYTES,
};
use axum::body::to_bytes;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::routing::post;
use axum::Router;
use orkestr_v2_store_sqlite::Store;
use rustix::fs::{flock, FlockOperation};
use serde::Deserialize;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UnixListener;
use tokio::sync::{watch, Mutex};
use tokio::task::JoinHandle;

struct StateData {
    dispatcher: Dispatcher,
    routes: Mutex<Option<Routes>>,
    // The lock spans all listener and handler clones.
    _lock: std::fs::File,
}

type ListenerTask = JoinHandle<std::io::Result<()>>;

pub struct PostfixService {
    shutdown: watch::Sender<bool>,
    listeners: [ListenerTask; 2],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    socket_dir: PathBuf,
    pipe_gid: u32,
    queue_namespace: String,
    legacy_url: String,
    legacy_token_file: PathBuf,
    legacy_spool: PathBuf,
    #[serde(default)]
    rust_mailboxes: std::collections::BTreeMap<String, super::RustInbox>,
}

impl PostfixService {
    pub fn from_env(store: Store, home: &Path) -> Result<Option<Self>, &'static str> {
        let Some(config) = std::env::var_os("ORKESTR_V2_POSTFIX_CONFIG") else {
            return Ok(None);
        };
        let open = || -> Result<Self, DispatchError> {
            let path = Path::new(&config);
            let meta = std::fs::symlink_metadata(path)?;
            if !path.is_absolute()
                || !meta.is_file()
                || meta.mode() & 0o022 != 0
                || meta.len() > 8192
                || !matches!(meta.uid(), 0) && meta.uid() != rustix::process::geteuid().as_raw()
            {
                return Err(DispatchError::Configuration);
            }
            let config = serde_json::from_slice(&std::fs::read(path)?)
                .map_err(|_| DispatchError::Configuration)?;
            Self::start(store, home, config)
        };
        open()
            .map(Some)
            .map_err(|_| "Postfix custody configuration or sockets unavailable")
    }

    fn start(store: Store, home: &Path, config: Config) -> Result<Self, DispatchError> {
        let Config {
            socket_dir,
            pipe_gid,
            queue_namespace,
            legacy_url,
            legacy_token_file,
            legacy_spool,
            rust_mailboxes,
        } = config;
        let legacy = super::Legacy::new(&legacy_url, &legacy_token_file, legacy_spool)?;
        if queue_namespace.is_empty() || queue_namespace.len() > 128 {
            return Err(DispatchError::Configuration);
        }
        let mut destinations = std::collections::BTreeSet::new();
        if !rust_mailboxes
            .values()
            .all(|inbox| destinations.insert(&inbox.inbox))
        {
            return Err(DispatchError::Configuration);
        }
        let directory = std::fs::symlink_metadata(&socket_dir)?;
        if !socket_dir.is_absolute()
            || !directory.is_dir()
            || directory.mode() & 0o022 != 0
            || directory.mode() & 0o2000 == 0
            || directory.gid() != pipe_gid
            || directory.uid() != rustix::process::geteuid().as_raw()
        {
            return Err(DispatchError::Configuration);
        }
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(socket_dir.join("dispatcher.lock"))?;
        flock(&lock, FlockOperation::NonBlockingLockExclusive)
            .map_err(|_| DispatchError::Configuration)?;

        let route_file = home.join("postfix-routes.json");
        let routes: Routes = serde_json::from_slice(&std::fs::read(&route_file)?)
            .map_err(|_| DispatchError::Configuration)?;
        let state = Arc::new(StateData {
            dispatcher: Dispatcher {
                store,
                legacy,
                route_file,
                queue_namespace,
                rust_mailboxes,
            },
            routes: Mutex::new(Some(routes)),
            _lock: lock,
        });
        let mail = bind(&socket_dir, "delivery.sock", 0o660, Some(pipe_gid))?;
        let control = bind(&socket_dir, "control.sock", 0o600, None)?;
        let (shutdown, receiver) = watch::channel(false);
        let listeners = [
            spawn(
                mail,
                Router::new()
                    .route("/deliver", post(deliver))
                    .with_state(state.clone()),
                receiver.clone(),
            ),
            spawn(
                control,
                Router::new()
                    .route("/select", post(select))
                    .with_state(state),
                receiver,
            ),
        ];
        Ok(Self {
            shutdown,
            listeners,
        })
    }

    pub async fn shutdown(self) {
        let _ = self.shutdown.send(true);
        for mut listener in self.listeners {
            if tokio::time::timeout(Duration::from_secs(2), &mut listener)
                .await
                .is_err()
            {
                listener.abort();
            }
        }
    }
}

fn bind(
    directory: &Path,
    name: &str,
    mode: u32,
    group: Option<u32>,
) -> Result<UnixListener, DispatchError> {
    let path = directory.join(name);
    match std::fs::symlink_metadata(&path) {
        Ok(meta)
            if meta.file_type().is_socket()
                && meta.uid() == rustix::process::geteuid().as_raw() =>
        {
            std::fs::remove_file(&path)?
        }
        Ok(_) => return Err(DispatchError::Configuration),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let listener = UnixListener::bind(&path)?;
    // Start restrictive before granting access to the pipe group.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    if let Some(group) = group {
        if std::fs::symlink_metadata(&path)?.gid() != group {
            return Err(DispatchError::Configuration);
        }
    }
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))?;
    Ok(listener)
}

fn spawn(
    socket: UnixListener,
    router: Router,
    mut shutdown: watch::Receiver<bool>,
) -> ListenerTask {
    tokio::spawn(async move {
        axum::serve(socket, router)
            .with_graceful_shutdown(async move {
                let _ = shutdown.changed().await;
            })
            .await
    })
}

async fn read(request: Request, limit: usize) -> Result<axum::body::Bytes, DispatchError> {
    tokio::time::timeout(
        Duration::from_secs(12),
        to_bytes(request.into_body(), limit),
    )
    .await
    .map_err(|_| DispatchError::Input)?
    .map_err(|_| DispatchError::Input)
}

async fn deliver(State(state): State<Arc<StateData>>, request: Request) -> StatusCode {
    let Ok(routes) = state.routes.try_lock() else {
        return StatusCode::SERVICE_UNAVAILABLE;
    };
    let result = async {
        let routes = routes.as_ref().ok_or(DispatchError::Configuration)?;
        let body = read(request, MAX_ENVELOPE_BYTES + 1 + MAX_MESSAGE_BYTES).await?;
        let newline = body
            .iter()
            .take(MAX_ENVELOPE_BYTES + 1)
            .position(|byte| *byte == b'\n')
            .ok_or(DispatchError::Input)?;
        let envelope: Envelope =
            serde_json::from_slice(&body[..newline]).map_err(|_| DispatchError::Input)?;
        let raw = body.slice(newline + 1..);
        if raw.len() > MAX_MESSAGE_BYTES {
            return Err(DispatchError::Input);
        }
        state.dispatcher.deliver(routes, envelope, raw).await
    }
    .await;
    status(result)
}

async fn select(State(state): State<Arc<StateData>>, request: Request) -> StatusCode {
    let Ok(mut routes) = state.routes.try_lock() else {
        return StatusCode::SERVICE_UNAVAILABLE;
    };
    let result = async {
        let body = read(request, MAX_ENVELOPE_BYTES).await?;
        let switch: Switch = serde_json::from_slice(&body).map_err(|_| DispatchError::Input)?;
        state.dispatcher.change(&mut routes, switch).await
    }
    .await;
    status(result)
}

fn status(result: Result<(), DispatchError>) -> StatusCode {
    match result {
        Ok(()) => StatusCode::NO_CONTENT,
        Err(DispatchError::RoutePending | DispatchError::Binding) => StatusCode::CONFLICT,
        Err(DispatchError::Input) => StatusCode::BAD_REQUEST,
        Err(_) => StatusCode::SERVICE_UNAVAILABLE,
    }
}
