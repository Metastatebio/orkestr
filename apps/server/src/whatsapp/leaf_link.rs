//! Core → leaf writes on an authenticated WhatsApp Web leaf connection.
//!
//! The ingress peer reads the leaf's frames. Once Core grants the connection a
//! session epoch, the peer registers a `LeafLink` for the physical account in
//! the shared `LeafLinks`. Any Core component can then write a frame to the
//! account's current session with `LeafLink::write`, for example an egress
//! `send` envelope. `LeafLinks::group` writes a `group_command` and waits for
//! the leaf's `group_result` with the same command ID. Frames from several
//! writers never interleave. A connection that ends removes its link, and its
//! unanswered commands end as `Unanswered`.
//!
//! The egress sender writes `send` frames through [`LeafLink::try_send_frame`]:
//! a non-blocking hand-off to the connection's outbox, so the Store can record
//! the attempt and permit exactly one short write inside its transaction. A
//! failed outbox write marks the link dead at once (no further send is
//! reserved on it, whoever notices first) and ends the connection's read loop,
//! so the disconnect retires the sender grant and leaves the attempt ambiguous.
use orkestr_v2_contracts::whatsapp_transport::group::{GroupCommand, GroupEnvelopeV1, GroupResult};
use orkestr_v2_contracts::whatsapp_transport::ingress::MAX_CONTROL_BYTES;
use orkestr_v2_contracts::whatsapp_transport::{Decimal, VersionV1, WireId};
use serde_json::Value;
use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::{oneshot, Notify};

/// Bound on one frame write, so a leaf that stops reading cannot hold the writer.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// The write half of one leaf connection, shared by its responses and Core's commands.
#[derive(Clone)]
pub(crate) struct FrameWriter(Arc<tokio::sync::Mutex<Pin<Box<dyn AsyncWrite + Send>>>>);

impl FrameWriter {
    pub(crate) fn new(writer: impl AsyncWrite + Send + 'static) -> Self {
        Self(Arc::new(tokio::sync::Mutex::new(Box::pin(writer))))
    }

    /// One control frame without a binary segment.
    pub(crate) async fn write(&self, value: &Value) -> io::Result<()> {
        let value =
            serde_json::to_vec(value).map_err(|_| io::Error::from(ErrorKind::InvalidData))?;
        if value.len() > MAX_CONTROL_BYTES {
            return Err(io::Error::from(ErrorKind::InvalidData));
        }
        let mut writer = self.0.lock().await;
        let write = async {
            writer.write_u32(value.len() as u32).await?;
            writer.write_u32(0).await?;
            writer.write_all(&value).await?;
            writer.flush().await
        };
        tokio::time::timeout(WRITE_TIMEOUT, write)
            .await
            .map_err(|_| io::Error::from(ErrorKind::TimedOut))?
    }

    /// One already framed message (header, JSON and binary segment).
    pub(crate) async fn write_framed(&self, frame: &[u8]) -> io::Result<()> {
        let mut writer = self.0.lock().await;
        let write = async {
            writer.write_all(frame).await?;
            writer.flush().await
        };
        tokio::time::timeout(WRITE_TIMEOUT, write)
            .await
            .map_err(|_| io::Error::from(ErrorKind::TimedOut))?
    }

    /// Close the write half so the leaf sees the connection end.
    pub(crate) async fn shutdown(&self) {
        let mut writer = self.0.lock().await;
        let _ = tokio::time::timeout(WRITE_TIMEOUT, writer.shutdown()).await;
    }
}

type Outbox = tokio::sync::mpsc::UnboundedSender<Vec<u8>>;

/// Whether a connection is still usable, shared with its outbox task.
#[derive(Default)]
struct Fate {
    dead: AtomicBool,
    /// Wakes the connection's read loop so a dead link ends the connection.
    abort: Notify,
}

impl Fate {
    fn kill(&self) {
        self.dead.store(true, Ordering::SeqCst);
        self.abort.notify_one();
    }
}

/// Drain one connection's outbox in order. A write that fails or times out
/// kills the link, so no later send is reserved on it and the connection
/// ends; the attempt it carried can only stay ambiguous.
fn spawn_outbox(writer: FrameWriter, fate: Arc<Fate>) -> Outbox {
    let (outbox, mut frames) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    tokio::spawn(async move {
        while let Some(frame) = frames.recv().await {
            if fate.dead.load(Ordering::SeqCst) {
                break;
            }
            if writer.write_framed(&frame).await.is_err() {
                eprintln!("whatsapp_leaf outbox_write_failed");
                fate.kill();
                writer.shutdown().await;
                break;
            }
        }
    });
    outbox
}

/// Why a group command produced no usable result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkError {
    /// No granted leaf session for the account: nothing was written.
    NoSession,
    /// The command was written, or may have been, and no result arrived in time.
    Unanswered,
    /// The command was refused before writing, or the result does not answer it.
    Invalid,
}

type Pending = HashMap<String, oneshot::Sender<GroupResult>>;

/// One granted leaf session.
pub struct LeafLink {
    account_id: WireId,
    session_epoch: Decimal,
    /// The authenticated leaf certificate pin that holds the sender grant.
    grant_id: String,
    writer: FrameWriter,
    outbox: Outbox,
    fate: Arc<Fate>,
    pending: Mutex<Option<Pending>>,
}

impl LeafLink {
    #[cfg(test)]
    pub(crate) fn new(account_id: WireId, session_epoch: Decimal, writer: FrameWriter) -> Self {
        Self::granted(account_id, session_epoch, String::new(), writer)
    }

    /// A session granted to the leaf authenticated as `grant_id`.
    pub(crate) fn granted(
        account_id: WireId,
        session_epoch: Decimal,
        grant_id: String,
        writer: FrameWriter,
    ) -> Self {
        let fate = Arc::new(Fate::default());
        Self {
            account_id,
            session_epoch,
            grant_id,
            outbox: spawn_outbox(writer.clone(), fate.clone()),
            fate,
            writer,
            pending: Mutex::new(Some(HashMap::new())),
        }
    }

    /// The sender identity of this session, when it was granted to an
    /// authenticated leaf.
    pub fn sender_peer(&self) -> Option<orkestr_v2_store_sqlite::whatsapp_egress::SenderPeer> {
        if self.grant_id.is_empty() || !self.is_open() {
            return None;
        }
        Some(orkestr_v2_store_sqlite::whatsapp_egress::SenderPeer {
            account_id: self.account_id.as_str().to_owned(),
            grant_id: self.grant_id.clone(),
            epoch: self.session_epoch.as_str().parse().ok()?,
        })
    }

    /// Whether the connection can still carry frames: it has not ended and no
    /// write on it has failed.
    pub fn is_open(&self) -> bool {
        !self.fate.dead.load(Ordering::SeqCst) && self.pending.lock().unwrap().is_some()
    }

    /// Resolves once a failed write or `shutdown` killed this link, so the
    /// connection's read loop can end and retire the grant.
    pub(crate) async fn aborted(&self) {
        self.fate.abort.notified().await;
    }

    /// Hand one framed message to the connection's outbox without waiting.
    /// Fails once the connection has ended or a write failed.
    pub fn try_send_frame(&self, frame: Vec<u8>) -> io::Result<()> {
        if !self.is_open() {
            return Err(io::Error::from(ErrorKind::NotConnected));
        }
        self.outbox
            .send(frame)
            .map_err(|_| io::Error::from(ErrorKind::NotConnected))
    }

    /// End the connection after a write Core could not complete: the link is
    /// dead at once and the read loop ends, which retires the grant. The write
    /// half closes in the background, since a wedged write may hold it.
    pub async fn shutdown(&self) {
        self.fate.kill();
        self.close();
        let writer = self.writer.clone();
        tokio::spawn(async move { writer.shutdown().await });
    }

    pub fn account_id(&self) -> &WireId {
        &self.account_id
    }

    pub fn session_epoch(&self) -> &Decimal {
        &self.session_epoch
    }

    /// Write one frame to this session's leaf.
    pub async fn write(&self, value: &Value) -> io::Result<()> {
        if !self.is_open() {
            return Err(io::Error::from(ErrorKind::NotConnected));
        }
        self.writer.write(value).await
    }

    async fn group(
        &self,
        command: GroupCommand,
        deadline: Duration,
    ) -> Result<GroupResult, LinkError> {
        let command_id = uuid::Uuid::new_v4().to_string();
        let (sender, receiver) = oneshot::channel();
        match self.pending.lock().unwrap().as_mut() {
            Some(pending) => pending.insert(command_id.clone(), sender),
            None => return Err(LinkError::NoSession),
        };
        let envelope = GroupEnvelopeV1::GroupCommand {
            schema_version: VersionV1,
            account_id: self.account_id.clone(),
            session_epoch: self.session_epoch.clone(),
            command_id: WireId::try_from(command_id.clone()).map_err(|_| LinkError::Invalid)?,
            command: command.clone(),
        };
        let value = serde_json::to_value(&envelope).map_err(|_| LinkError::Invalid)?;
        let outcome = async {
            self.writer
                .write(&value)
                .await
                .map_err(|_| LinkError::Unanswered)?;
            receiver.await.map_err(|_| LinkError::Unanswered)
        };
        let result = tokio::time::timeout(deadline, outcome)
            .await
            .unwrap_or(Err(LinkError::Unanswered));
        if let Some(pending) = self.pending.lock().unwrap().as_mut() {
            pending.remove(&command_id);
        }
        let result = result?;
        if result.answers(&command) {
            Ok(result)
        } else {
            Err(LinkError::Invalid)
        }
    }

    /// Deliver a `group_result` read from this session. A result for a
    /// command that already timed out is dropped; `false` reports that.
    pub(crate) fn resolve(&self, command_id: &WireId, result: GroupResult) -> bool {
        let sender = self
            .pending
            .lock()
            .unwrap()
            .as_mut()
            .and_then(|pending| pending.remove(command_id.as_str()));
        sender.is_some_and(|sender| sender.send(result).is_ok())
    }

    /// The connection ended: refuse further writes and end waiting commands.
    pub(crate) fn close(&self) {
        self.fate.dead.store(true, Ordering::SeqCst);
        self.pending.lock().unwrap().take();
    }
}

/// The current leaf session of each physical account.
#[derive(Clone, Default)]
pub struct LeafLinks(Arc<Mutex<HashMap<String, Arc<LeafLink>>>>);

impl LeafLinks {
    pub fn current(&self, account_id: &str) -> Option<Arc<LeafLink>> {
        self.0.lock().unwrap().get(account_id).cloned()
    }

    /// A newly granted session replaces the account's previous link.
    pub(crate) fn register(&self, link: Arc<LeafLink>) {
        let previous = self
            .0
            .lock()
            .unwrap()
            .insert(link.account_id.as_str().to_owned(), link);
        if let Some(previous) = previous {
            previous.close();
        }
    }

    /// Remove `link` if it is still the account's current one.
    pub(crate) fn remove(&self, link: &Arc<LeafLink>) {
        link.close();
        let mut links = self.0.lock().unwrap();
        if links
            .get(link.account_id.as_str())
            .is_some_and(|current| Arc::ptr_eq(current, link))
        {
            links.remove(link.account_id.as_str());
        }
    }

    /// Ask the account's current leaf session to run one group command.
    pub async fn group(
        &self,
        account_id: &str,
        command: GroupCommand,
        deadline: Duration,
    ) -> Result<GroupResult, LinkError> {
        if !command.is_valid() {
            return Err(LinkError::Invalid);
        }
        let link = self.current(account_id).ok_or(LinkError::NoSession)?;
        link.group(command, deadline).await
    }
}

/// What the route selector shares with the HTTP routes: the connection
/// registry its listener fills and the physical account its manifest names.
#[derive(Clone, Default)]
pub struct LeafHandle {
    links: LeafLinks,
    account: Arc<std::sync::OnceLock<String>>,
    /// The egress state of the Core-owned account, while Core owns it.
    egress: Arc<std::sync::RwLock<Option<crate::whatsapp::egress::runtime::EgressHandle>>>,
}

impl LeafHandle {
    /// The account's egress state, for chats created after the cut.
    pub fn egress(&self) -> Option<crate::whatsapp::egress::runtime::EgressHandle> {
        self.egress.read().unwrap().clone()
    }

    pub(crate) fn set_egress(
        &self,
        egress: Option<crate::whatsapp::egress::runtime::EgressHandle>,
    ) {
        *self.egress.write().unwrap() = egress;
    }

    pub fn links(&self) -> &LeafLinks {
        &self.links
    }

    /// The configured account, once the route selector read its manifest.
    pub fn account(&self) -> Option<&str> {
        self.account.get().map(String::as_str)
    }

    /// The route selector names the account once per process.
    pub(crate) fn set_account(&self, account: &str) {
        let _ = self.account.set(account.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orkestr_v2_contracts::whatsapp_transport::group::GroupMember;
    use orkestr_v2_contracts::whatsapp_transport::{DispatchState, FailureCode};
    use tokio::io::AsyncReadExt;

    fn id(value: &str) -> WireId {
        WireId::try_from(value.to_owned()).unwrap()
    }

    fn metadata() -> GroupCommand {
        GroupCommand::GroupMetadata {
            chat_id: id("120000000000000001@g.us"),
        }
    }

    async fn frame(stream: &mut tokio::io::DuplexStream) -> Value {
        let size = stream.read_u32().await.unwrap() as usize;
        assert_eq!(stream.read_u32().await.unwrap(), 0);
        let mut body = vec![0; size];
        stream.read_exact(&mut body).await.unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    #[tokio::test]
    async fn group_commands_wait_for_their_own_result_only() {
        let links = LeafLinks::default();
        assert_eq!(
            links
                .group("fixture-account", metadata(), Duration::from_secs(1))
                .await,
            Err(LinkError::NoSession)
        );
        let (core, mut leaf) = tokio::io::duplex(1 << 16);
        let link = Arc::new(LeafLink::new(
            id("fixture-account"),
            Decimal::try_from("7".to_owned()).unwrap(),
            FrameWriter::new(core),
        ));
        links.register(link.clone());
        let asking = tokio::spawn({
            let links = links.clone();
            async move {
                links
                    .group("fixture-account", metadata(), Duration::from_secs(5))
                    .await
            }
        });
        let command = frame(&mut leaf).await;
        assert_eq!(
            (command["kind"].as_str(), command["session_epoch"].as_str()),
            (Some("group_command"), Some("7"))
        );
        let command_id = id(command["command_id"].as_str().unwrap());
        // A result for another command is dropped and does not answer this one.
        assert!(!link.resolve(
            &id("other-command"),
            GroupResult::Failed {
                code: FailureCode::TransportTimeout,
                dispatch: DispatchState::Unknown,
            }
        ));
        let members = vec![GroupMember {
            participant_id: id("10000000001@c.us"),
            admin: true,
        }];
        assert!(link.resolve(
            &command_id,
            GroupResult::Metadata {
                chat_id: id("120000000000000001@g.us"),
                creator_id: None,
                members: members.clone(),
            }
        ));
        assert_eq!(
            asking.await.unwrap(),
            Ok(GroupResult::Metadata {
                chat_id: id("120000000000000001@g.us"),
                creator_id: None,
                members,
            })
        );

        // No result: unanswered after the deadline, and a late one is dropped.
        let late = links
            .group("fixture-account", metadata(), Duration::from_millis(50))
            .await;
        assert_eq!(late, Err(LinkError::Unanswered));
        let command = frame(&mut leaf).await;
        assert!(!link.resolve(
            &id(command["command_id"].as_str().unwrap()),
            GroupResult::Failed {
                code: FailureCode::TransportTimeout,
                dispatch: DispatchState::Unknown,
            }
        ));

        // A result of the wrong shape does not answer the command.
        let asking = tokio::spawn({
            let links = links.clone();
            async move {
                links
                    .group("fixture-account", metadata(), Duration::from_secs(5))
                    .await
            }
        });
        let command = frame(&mut leaf).await;
        link.resolve(
            &id(command["command_id"].as_str().unwrap()),
            GroupResult::Metadata {
                chat_id: id("120000000000000002@g.us"),
                creator_id: None,
                members: vec![],
            },
        );
        assert_eq!(asking.await.unwrap(), Err(LinkError::Invalid));

        // The connection ends while a command waits: unanswered, link removed.
        let asking = tokio::spawn({
            let links = links.clone();
            async move {
                links
                    .group("fixture-account", metadata(), Duration::from_secs(5))
                    .await
            }
        });
        frame(&mut leaf).await;
        links.remove(&link);
        assert_eq!(asking.await.unwrap(), Err(LinkError::Unanswered));
        assert!(links.current("fixture-account").is_none());
        assert!(link
            .write(&serde_json::json!({"kind": "send"}))
            .await
            .is_err());
        // An invalid command is never written.
        let invalid = GroupCommand::CreateGroup {
            request_id: id("request"),
            title: String::new(),
            participants: vec![],
            admins: vec![],
        };
        assert_eq!(
            links
                .group("fixture-account", invalid, Duration::from_secs(1))
                .await,
            Err(LinkError::Invalid)
        );
    }

    #[tokio::test]
    async fn a_new_session_replaces_and_closes_the_previous_link() {
        let links = LeafLinks::default();
        let (first, _keep_first) = tokio::io::duplex(1024);
        let (second, _keep_second) = tokio::io::duplex(1024);
        let epoch = |value: &str| Decimal::try_from(value.to_owned()).unwrap();
        let old = Arc::new(LeafLink::new(
            id("fixture-account"),
            epoch("1"),
            FrameWriter::new(first),
        ));
        let new = Arc::new(LeafLink::new(
            id("fixture-account"),
            epoch("2"),
            FrameWriter::new(second),
        ));
        links.register(old.clone());
        links.register(new.clone());
        assert!(old.write(&serde_json::json!({})).await.is_err());
        // The old connection ending later leaves the new link in place.
        links.remove(&old);
        let current = links.current("fixture-account").unwrap();
        assert_eq!(current.session_epoch().as_str(), "2");
    }
}
