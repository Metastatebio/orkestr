//! Mutual-TLS Unix socket listener for the WhatsApp Web leaf.
//!
//! Each accepted connection completes a TLS 1.3 handshake with a client
//! certificate issued by the configured client CA. The ingress peer then maps
//! the certificate's DER SHA-256 to the enrolled transport account. The route
//! selector starts this listener only while Core owns the account.
use crate::whatsapp::egress::refusals::answer_early;
use crate::whatsapp::egress::runtime::EgressHandle;
use crate::whatsapp::ingress_peer::{serve_whatsapp_ingress_peer_with, RefusalReports};
use crate::whatsapp::leaf_link::LeafLinks;
use orkestr_v2_store_sqlite::Store;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use serde::Deserialize;
use std::io::{self, ErrorKind};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UnixListener;
use tokio::sync::{watch, Semaphore};
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;

#[cfg(test)]
pub(crate) mod tests;

const MAX_CONNECTIONS: usize = 4;
pub(crate) const UNKNOWN_RELEASE_TICK: Duration = Duration::from_secs(5);
const RULES_TICK: Duration = Duration::from_secs(30);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const SOCKET_MODE: u32 = 0o660;

/// Paths are absolute. The private key must be readable by its owner only.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListenerConfig {
    pub socket: PathBuf,
    pub certificate_chain: PathBuf,
    pub private_key: PathBuf,
    pub client_ca: PathBuf,
}

impl ListenerConfig {
    pub fn valid(&self) -> bool {
        [
            &self.socket,
            &self.certificate_chain,
            &self.private_key,
            &self.client_ca,
        ]
        .iter()
        .all(|path| path.is_absolute())
    }

    /// Everything `bind` reads, before it touches the socket.
    pub(crate) fn check(&self) -> io::Result<()> {
        self.server_config().map(|_| ())
    }

    fn server_config(&self) -> io::Result<rustls::ServerConfig> {
        let key_meta = std::fs::metadata(&self.private_key)?;
        // Refuse a key that another local user could read.
        if !key_meta.is_file() || key_meta.mode() & 0o077 != 0 {
            return Err(io::Error::from(ErrorKind::PermissionDenied));
        }
        let invalid = |_| io::Error::from(ErrorKind::InvalidData);
        let chain = CertificateDer::pem_file_iter(&self.certificate_chain)
            .map_err(invalid)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(invalid)?;
        let key = PrivateKeyDer::from_pem_file(&self.private_key).map_err(invalid)?;
        let mut roots = rustls::RootCertStore::empty();
        for certificate in CertificateDer::pem_file_iter(&self.client_ca).map_err(invalid)? {
            roots
                .add(certificate.map_err(invalid)?)
                .map_err(|_| io::Error::from(ErrorKind::InvalidData))?;
        }
        if chain.is_empty() || roots.is_empty() {
            return Err(io::Error::from(ErrorKind::InvalidData));
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
            Arc::new(roots),
            provider.clone(),
        )
        .build()
        .map_err(|_| io::Error::from(ErrorKind::InvalidData))?;
        rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|_| io::Error::from(ErrorKind::InvalidData))?
            .with_client_cert_verifier(verifier)
            .with_single_cert(chain, key)
            .map_err(|_| io::Error::from(ErrorKind::InvalidData))
    }
}

pub struct WhatsAppListener {
    socket: PathBuf,
    stop: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl WhatsAppListener {
    /// Validate the TLS material, replace a stale socket and start accepting.
    pub async fn bind(config: &ListenerConfig, store: Store) -> io::Result<Self> {
        Self::bind_with_links(config, store, LeafLinks::default()).await
    }

    /// As `bind`, registering each granted session in `links` so Core can
    /// write commands to the leaf.
    pub async fn bind_with_links(
        config: &ListenerConfig,
        store: Store,
        links: LeafLinks,
    ) -> io::Result<Self> {
        Self::bind_with_egress(config, store, links, None).await
    }

    /// As `bind_with_links`, settling egress reports and reply file reads
    /// through the account's egress runtime.
    pub async fn bind_with_egress(
        config: &ListenerConfig,
        store: Store,
        links: LeafLinks,
        egress: Option<EgressHandle>,
    ) -> io::Result<Self> {
        if !config.valid() {
            return Err(io::Error::from(ErrorKind::InvalidInput));
        }
        let acceptor = TlsAcceptor::from(Arc::new(config.server_config()?));
        remove_stale_socket(&config.socket)?;
        let listener = UnixListener::bind(&config.socket)?;
        std::fs::set_permissions(&config.socket, std::fs::Permissions::from_mode(SOCKET_MODE))?;
        let (stop, stopped) = watch::channel(false);
        let (refusals, refused) = tokio::sync::mpsc::unbounded_channel();
        let refusals = egress.is_some().then_some(refusals);
        let task = tokio::spawn(async move {
            tokio::join!(
                accept(
                    listener,
                    acceptor,
                    store.clone(),
                    links,
                    refusals,
                    egress.clone(),
                    stopped.clone()
                ),
                answer_early(refused, store.clone(), egress, stopped.clone()),
                release_unknowns(store.clone(), stopped.clone()),
                watch_rules(store, stopped),
            );
        });
        Ok(Self {
            socket: config.socket.clone(),
            stop,
            task,
        })
    }

    /// Stop accepting, close every leaf connection and remove the socket.
    pub async fn shutdown(self) {
        let _ = self.stop.send(true);
        let _ = self.task.await;
        let _ = remove_stale_socket(&self.socket);
    }
}

fn remove_stale_socket(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => std::fs::remove_file(path),
        Ok(_) => Err(io::Error::from(ErrorKind::AlreadyExists)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

async fn release_unknowns(store: Store, mut stopped: watch::Receiver<bool>) {
    let mut timer = tokio::time::interval(UNKNOWN_RELEASE_TICK);
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = stopped.changed() => break,
            _ = timer.tick() => {
                if store.release_due_whatsapp_unknowns().await.is_err() {
                    eprintln!("ALERT whatsapp_unknown_release_failed");
                }
            }
        }
    }
}

/// The first pass runs at once, so a start reports an unreadable file.
async fn watch_rules(store: Store, mut stopped: watch::Receiver<bool>) {
    let mut timer = tokio::time::interval(RULES_TICK);
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = stopped.changed() => break,
            _ = timer.tick() => {
                if store.watch_whatsapp_chat_rules().await.is_err() {
                    eprintln!("ALERT whatsapp_chat_rules_watch_failed");
                }
            }
        }
    }
}

async fn accept(
    listener: UnixListener,
    acceptor: TlsAcceptor,
    store: Store,
    links: LeafLinks,
    refusals: Option<RefusalReports>,
    egress: Option<EgressHandle>,
    mut stopped: watch::Receiver<bool>,
) {
    let limit = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let mut connections = JoinSet::new();
    loop {
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            _ = stopped.changed() => break,
            Some(_) = connections.join_next(), if !connections.is_empty() => continue,
        };
        let stream = match accepted {
            Ok((stream, _)) => stream,
            Err(error) => {
                eprintln!("whatsapp_listener accept_failed kind={:?}", error.kind());
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let Ok(permit) = limit.clone().try_acquire_owned() else {
            eprintln!("whatsapp_listener connection_refused reason=limit");
            continue;
        };
        let acceptor = acceptor.clone();
        let store = store.clone();
        let links = links.clone();
        let refusals = refusals.clone();
        let egress = egress.clone();
        let mut stop = stopped.clone();
        connections.spawn(async move {
            let _permit = permit;
            let handshake = tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream));
            let tls = match handshake.await {
                Ok(Ok(tls)) => tls,
                _ => {
                    eprintln!("whatsapp_listener handshake_refused");
                    return;
                }
            };
            tokio::select! {
                result = serve_whatsapp_ingress_peer_with(tls, store, links, refusals, egress) => {
                    if let Err(error) = result {
                        eprintln!("whatsapp_listener connection_closed kind={:?}", error.kind());
                    }
                }
                _ = stop.changed() => {}
            }
        });
    }
    connections.shutdown().await;
}
