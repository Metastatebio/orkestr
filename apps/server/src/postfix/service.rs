use super::{DispatchError, Dispatcher, Envelope, MAX_ENVELOPE_BYTES, MAX_MESSAGE_BYTES};
use axum::body::to_bytes;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::Router;
use orkestr_v2_store_sqlite::Store;
use rustix::fs::{flock, FlockOperation};
use serde::Deserialize;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UnixListener;
use tokio::sync::{watch, Semaphore};
use tokio::task::JoinHandle;

struct StateData {
    dispatcher: Dispatcher,
    delivery: Semaphore,
    // The lock spans all listener and handler clones.
    _lock: std::fs::File,
}

type ListenerTask = JoinHandle<std::io::Result<()>>;

pub struct PostfixService {
    shutdown: watch::Sender<bool>,
    listener: ListenerTask,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    socket_dir: PathBuf,
    pipe_gid: u32,
    queue_namespace: String,
    space_check_dir: PathBuf,
    mailboxes: std::collections::BTreeMap<String, super::RustInbox>,
}

impl Config {
    fn load() -> Result<Self, DispatchError> {
        let path = std::env::var_os("ORKESTR_V2_POSTFIX_CONFIG")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/etc/orkestr/postfix-dispatch.json"));
        let meta = std::fs::symlink_metadata(&path)?;
        if !path.is_absolute()
            || !meta.is_file()
            || meta.mode() & 0o022 != 0
            || meta.len() > 8192
            || (!matches!(meta.uid(), 0) && meta.uid() != rustix::process::geteuid().as_raw())
        {
            return Err(DispatchError::Configuration);
        }
        serde_json::from_slice(&std::fs::read(path)?).map_err(|_| DispatchError::Configuration)
    }
}

pub(in crate::postfix) fn tracker_mailboxes() -> Vec<super::RustInbox> {
    Config::load()
        .map(|config| config.mailboxes.into_values().collect())
        .unwrap_or_default()
}

impl PostfixService {
    pub fn from_env(store: Store) -> Option<Self> {
        match Config::load().and_then(|config| Self::start(store, config)) {
            Ok(service) => Some(service),
            Err(_) => {
                eprintln!(
                    "orkestr-v2-server Postfix custody disabled: configuration or Maildirs unavailable"
                );
                None
            }
        }
    }

    fn start(store: Store, config: Config) -> Result<Self, DispatchError> {
        let Config {
            socket_dir,
            pipe_gid,
            queue_namespace,
            space_check_dir,
            mailboxes,
        } = config;
        if queue_namespace.is_empty()
            || queue_namespace.len() > 128
            || !space_check_dir.is_absolute()
        {
            return Err(DispatchError::Configuration);
        }
        let mut destinations = std::collections::BTreeSet::new();
        let same_home = std::env::var_os("HOME").map(PathBuf::from);
        if mailboxes.is_empty() {
            return Err(DispatchError::Configuration);
        }
        for mailbox in mailboxes.values() {
            if !destinations.insert(&mailbox.inbox)
                || !destinations.insert(&mailbox.raw)
                || same_home
                    .as_deref()
                    .is_none_or(|home| !mailbox.profile.starts_with(home))
            {
                return Err(DispatchError::Configuration);
            }
            mailbox.verify()?;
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

        let state = Arc::new(StateData {
            dispatcher: Dispatcher {
                store,
                queue_namespace,
                space_check_dir,
                mailboxes,
            },
            delivery: Semaphore::new(1),
            _lock: lock,
        });
        let mail = bind(&socket_dir, "delivery.sock", 0o660, Some(pipe_gid))?;
        let (shutdown, receiver) = watch::channel(false);
        let listener = spawn(
            mail,
            Router::new()
                .route("/deliver", post(deliver))
                .route("/ready", get(|| async { StatusCode::NO_CONTENT }))
                .with_state(state),
            receiver,
        );
        Ok(Self { shutdown, listener })
    }

    pub async fn shutdown(mut self) {
        let _ = self.shutdown.send(true);
        if tokio::time::timeout(Duration::from_secs(2), &mut self.listener)
            .await
            .is_err()
        {
            self.listener.abort();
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
    // A disconnected pipe must not release the delivery slot while a
    // filesystem publication or receipt commit is still running.
    tokio::spawn(async move {
        let Ok(_delivery) = state.delivery.try_acquire() else {
            return StatusCode::SERVICE_UNAVAILABLE;
        };
        let result = async {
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
            state.dispatcher.deliver(envelope, raw).await
        }
        .await;
        status(result)
    })
    .await
    .unwrap_or(StatusCode::SERVICE_UNAVAILABLE)
}

fn status(result: Result<(), DispatchError>) -> StatusCode {
    match result {
        Ok(()) => StatusCode::NO_CONTENT,
        Err(DispatchError::Binding) => StatusCode::CONFLICT,
        Err(DispatchError::Input) => StatusCode::BAD_REQUEST,
        Err(_) => StatusCode::SERVICE_UNAVAILABLE,
    }
}
