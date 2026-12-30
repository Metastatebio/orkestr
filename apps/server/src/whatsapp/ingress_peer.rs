//! WhatsApp ingress over the transport's authenticated local framed stream.
//! The same connection carries Core's commands to the leaf: a granted session
//! registers its writer in `LeafLinks`, and `group_result` frames answer them.
//! The leaf's egress reports (`receipt`, send `failure`, `session`) settle
//! Core's sends against this connection's sender grant; `read_attachment`
//! releases a reply file through the egress runtime.

use super::automatic_reply_transport::{record_leaf_report, record_provider_ack, ReplyTransport};
use crate::whatsapp::egress::refusals::{CoreRefusal, ObservedRefusal};
use crate::whatsapp::egress::runtime::EgressHandle;
use crate::whatsapp::leaf_link::{FrameWriter, LeafLink, LeafLinks};
use orkestr_v2_application::{runtime::RuntimeStoreError, Result, StoreError};
use orkestr_v2_contracts::whatsapp_transport::group::GroupEnvelopeV1;
use orkestr_v2_contracts::whatsapp_transport::ingress::{
    ChangeKind, GrantSession, InboundDeferred, InboundRoute, ObserveInbound, SessionGrant,
    StageInboundAttachment, MAX_CONTROL_BYTES, MAX_MEDIA_BYTES,
};
use orkestr_v2_contracts::whatsapp_transport::{
    ChatKind, Decimal, EnvelopeV1, FailedOperation, MediaKind, ProviderAckObservation, Scope,
    WireId,
};
use orkestr_v2_store_sqlite::whatsapp_egress::SenderPeer;
use orkestr_v2_store_sqlite::whatsapp_ingress::{
    self as intake, BindingScope, EventKind, Observation, Session,
};
use orkestr_v2_store_sqlite::Store;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::{self, ErrorKind};
use std::num::NonZeroU16;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio_rustls::server::TlsStream;

/// Tries and first backoff for a leaf report the Store could not take.
const REPORT_RETRIES: u32 = 5;
const REPORT_RETRY_FIRST: std::time::Duration = std::time::Duration::from_millis(50);
const FRAME_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// How long later frames wait for the agents' copy of a stored file.
const COPY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const INGRESS_RETRY_MS: NonZeroU16 = NonZeroU16::new(1_000).unwrap();

/// Serve one already authenticated TLS connection from the WhatsApp Web leaf.
/// The listener must require client certificates. Core looks up the leaf by
/// the lowercase hexadecimal SHA-256 of the verified leaf certificate's DER.
pub async fn serve_whatsapp_ingress_peer<S>(
    stream: TlsStream<S>,
    store: Store,
    links: LeafLinks,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    serve_whatsapp_ingress_peer_with(stream, store, links, None, None).await
}

/// [`serve_whatsapp_ingress_peer`] that also reports each input refused
/// before it has a sequence (an unknown or revoked sender, media on a binding
/// whose attachments are off) for the egress refusal answer.
pub async fn serve_whatsapp_ingress_peer_reporting<S>(
    stream: TlsStream<S>,
    store: Store,
    links: LeafLinks,
    refusals: Option<RefusalReports>,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    serve_whatsapp_ingress_peer_with(stream, store, links, refusals, None).await
}

/// [`serve_whatsapp_ingress_peer_reporting`] with the Core egress runtime that
/// owns the account's reply files and not-sent lines.
pub async fn serve_whatsapp_ingress_peer_with<S>(
    stream: TlsStream<S>,
    store: Store,
    links: LeafLinks,
    refusals: Option<RefusalReports>,
    egress: Option<EgressHandle>,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let certificates = stream
        .get_ref()
        .1
        .peer_certificates()
        .ok_or_else(|| io::Error::from(ErrorKind::PermissionDenied))?;
    let leaf = certificates
        .first()
        .ok_or_else(|| io::Error::from(ErrorKind::PermissionDenied))?;
    let peer = format!("{:x}", Sha256::digest(leaf.as_ref()));
    serve_frames(
        stream,
        Peer {
            store,
            peer,
            session: None,
            links,
            link: None,
            refusals,
            egress,
            copies: CopyWait::default(),
        },
    )
    .await
}

/// Where the peer reports inputs refused before they have a sequence.
pub type RefusalReports = tokio::sync::mpsc::UnboundedSender<ObservedRefusal>;

struct Peer {
    store: Store,
    peer: String,
    session: Option<SessionGrant>,
    links: LeafLinks,
    /// Registered once the session is granted; removed when the connection ends.
    link: Option<Arc<LeafLink>>,
    refusals: Option<RefusalReports>,
    egress: Option<EgressHandle>,
    copies: CopyWait,
}

/// The first tries of copies for the agents, awaited after the answer to the
/// leaf and outside the frame's deadline.
#[derive(Default)]
struct CopyWait {
    next: Option<intake::CopyTried>,
    late: Option<intake::CopyTried>,
}

impl CopyWait {
    /// Wait at most `limit`, so that the message completed next finds its copy
    /// written. While copies are behind, nothing waits for them.
    async fn first_try(&mut self, limit: std::time::Duration) {
        let Some(mut next) = self.next.take() else {
            return;
        };
        let behind = self.late.as_mut().is_some_and(|late| {
            matches!(
                late.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            )
        });
        self.late = None;
        if behind {
            self.late = Some(next);
        } else if tokio::time::timeout(limit, &mut next).await.is_err() {
            eprintln!("ALERT whatsapp_attachment_copy_slow");
            self.late = Some(next);
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    kind: RequestKind,
    id: WireId,
    method: String,
    value: Value,
}

/// The group sender Core had no route for, with the phone number WhatsApp
/// gives for that private ID once the leaf asked for it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MatchSender {
    account_id: WireId,
    session_epoch: Decimal,
    chat_id: WireId,
    sender_id: WireId,
    phone_id: Option<WireId>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum RequestKind {
    Request,
}

impl Peer {
    async fn request(
        &mut self,
        inbound: Request,
        bytes: Vec<u8>,
        writer: &FrameWriter,
    ) -> Result<Value> {
        let Request {
            kind: RequestKind::Request,
            id: _,
            method,
            value,
        } = inbound;
        match method.as_str() {
            "grant_session" if bytes.is_empty() && self.session.is_none() => {
                let request: GrantSession = decode(value)?;
                let epoch = self
                    .store
                    .begin_whatsapp_leaf_session(&self.peer, request.account_id.as_str())
                    .await?;
                let session = SessionGrant {
                    account_id: request.account_id,
                    session_epoch: decimal(epoch)?,
                };
                let result = as_json(&session)?;
                let link = Arc::new(LeafLink::granted(
                    session.account_id.clone(),
                    session.session_epoch.clone(),
                    self.peer.clone(),
                    writer.clone(),
                ));
                self.links.register(link.clone());
                self.link = Some(link);
                self.session = Some(session);
                Ok(result)
            }
            "observe_inbound" if bytes.is_empty() => self.observe(decode(value)?).await,
            // Asked after `observe_inbound` had no route for a group message.
            "match_sender" if bytes.is_empty() => self.match_sender(decode(value)?).await,
            "stage_attachment" => {
                let inbound: StageInboundAttachment = decode(value)?;
                let session = self.session(&inbound.scope.account_id, &inbound.session_epoch)?;
                let (content, copy) = self
                    .store
                    .stage_whatsapp_attachment(
                        &session,
                        &scope(&inbound.scope),
                        inbound.event_id.as_str(),
                        &inbound.attachment,
                        bytes,
                    )
                    .await?;
                self.copies.next = copy;
                Ok(Value::String(content))
            }
            // Asked every few seconds; a leaf that does not ask shows neither
            // read receipts nor "typing…".
            "chat_signals" if bytes.is_empty() => {
                let session: SessionGrant = decode(value)?;
                self.session(&session.account_id, &session.session_epoch)?;
                let chats = self
                    .store
                    .whatsapp_chat_signals(session.account_id.as_str())
                    .await?;
                Ok(json!({ "chats": chats }))
            }
            // An acknowledged completion can be sent as an RPC. The original
            // W3-02 leaf reports the same envelope without awaiting a response.
            "complete_inbound" if bytes.is_empty() => self.completion(decode(value)?).await,
            _ => Err(StoreError::Invalid),
        }
    }

    fn session(&self, account: &WireId, epoch: &Decimal) -> Result<Session<'_>> {
        let current = self.session.as_ref().ok_or(StoreError::NotFound)?;
        if &current.account_id != account || &current.session_epoch != epoch {
            return Err(StoreError::NotFound);
        }
        Ok(Session {
            peer_id: &self.peer,
            account_id: current.account_id.as_str(),
            epoch: number(epoch)?,
        })
    }

    /// A leaf result for a command Core wrote on this session.
    fn group_result(&self, envelope: GroupEnvelopeV1) -> Result<()> {
        let GroupEnvelopeV1::GroupResult {
            account_id,
            session_epoch,
            command_id,
            result,
            ..
        } = envelope
        else {
            return Err(StoreError::Invalid);
        };
        self.session(&account_id, &session_epoch)?;
        let link = self.link.as_ref().ok_or(StoreError::NotFound)?;
        if !link.resolve(&command_id, result) {
            // The command already timed out on the Core side.
            eprintln!("whatsapp_leaf group_result_unmatched");
        }
        Ok(())
    }

    fn close(&mut self) {
        if let Some(link) = self.link.take() {
            self.links.remove(&link);
        }
    }

    async fn accept_provider_ack(&self, ack: ProviderAckObservation) -> Result<()> {
        self.session(&ack.account_id, &ack.session_epoch)?;
        let peer = self.sender_peer().ok_or(StoreError::Invalid)?;
        match record_provider_ack(&self.store, &peer, ack).await {
            // Correlations can outlive an attempt or a retired transport epoch.
            // Conflicts are already held durably by the evidence writer.
            Ok(()) | Err(RuntimeStoreError::Fenced | RuntimeStoreError::Conflict) => Ok(()),
            Err(RuntimeStoreError::InvalidInput) => Err(StoreError::Invalid),
            Err(_) => Err(StoreError::Unavailable),
        }
    }

    fn sender_peer(&self) -> Option<SenderPeer> {
        let session = self.session.as_ref()?;
        Some(SenderPeer {
            account_id: session.account_id.as_str().to_owned(),
            grant_id: self.peer.clone(),
            epoch: session.session_epoch.as_str().parse().ok()?,
        })
    }

    async fn observe(&self, event: ObserveInbound) -> Result<Value> {
        let session = self.session(&event.account_id, &event.session_epoch)?;
        // A missing author cannot acquire a reservation. A self-originated
        // callback requires the shared outbound correlation before enrollment.
        let Some(sender) = event.sender_id.as_ref().filter(|_| !event.from_me) else {
            return Ok(Value::Null);
        };
        let media = match (
            &event.change,
            event.provider_class.as_str(),
            event.media_kind,
        ) {
            (ChangeKind::Delete, _, _) | (_, "chat", None) => None,
            (_, "image", Some(MediaKind::Image))
            | (_, "document", Some(MediaKind::Document))
            | (_, "audio", Some(MediaKind::Audio))
            | (_, "ptt", Some(MediaKind::VoiceNote))
            | (_, "video" | "ptv", Some(MediaKind::Video))
            | (_, "sticker", Some(MediaKind::Sticker)) => event.media_kind,
            (ChangeKind::Message, "revoked", _) => {
                self.end_deleted(&session, &event).await?;
                return Ok(Value::Null);
            }
            _ => return Ok(Value::Null),
        };
        let Some((binding_id, allow_media)) = self
            .store
            .whatsapp_ingress_route(
                event.account_id.as_str(),
                event.chat_id.as_str(),
                chat_kind(event.chat_kind),
            )
            .await?
        else {
            return Ok(Value::Null);
        };
        if media.is_some() && !allow_media {
            if matches!(event.change, ChangeKind::Message) && !event.replay_only {
                self.report(
                    &binding_id,
                    &event.provider_message_id,
                    CoreRefusal::AttachmentsOff,
                );
            }
            return Ok(Value::Null);
        }
        let wire_scope = Scope {
            binding_id: WireId::try_from(binding_id).map_err(|_| StoreError::Unavailable)?,
            account_id: event.account_id.clone(),
            chat_id: event.chat_id,
            chat_kind: event.chat_kind,
        };
        let reserved = self
            .store
            .reserve_whatsapp_ingress(
                &session,
                &scope(&wire_scope),
                &Observation {
                    event_id: event.event_id.as_str(),
                    provider_message_id: event.provider_message_id.as_str(),
                    sender_id: sender.as_str(),
                    from_me: false,
                    expects_media: media.is_some(),
                    placeholder: !matches!(media, Some(MediaKind::Image | MediaKind::Document)),
                    kind: match event.change {
                        ChangeKind::Message => EventKind::Message,
                        ChangeKind::Edit => EventKind::Edit,
                        ChangeKind::Delete => EventKind::Delete,
                    },
                    observed_at_ms: number(&event.observed_at_ms)?,
                    replay_only: event.replay_only,
                },
            )
            .await;
        let reserved = match reserved {
            Ok(Some(reserved)) => reserved,
            Ok(None) => {
                return as_json(&InboundDeferred::Backpressure {
                    scope: wire_scope,
                    retry_after_ms: INGRESS_RETRY_MS,
                });
            }
            Err(StoreError::NotFound) => {
                if matches!(event.change, ChangeKind::Message) && !event.replay_only {
                    let known = self
                        .store
                        .whatsapp_ingress_sender(wire_scope.binding_id.as_str(), sender.as_str())
                        .await?;
                    let refusal = match known {
                        None => Some(CoreRefusal::UnknownSender),
                        Some(false) => Some(CoreRefusal::RevokedSender),
                        Some(true) => None,
                    };
                    if let Some(refusal) = refusal {
                        self.report(
                            wire_scope.binding_id.as_str(),
                            &event.provider_message_id,
                            refusal,
                        );
                    }
                }
                return Ok(Value::Null);
            }
            Err(error) => return Err(error),
        };
        let receipt = reserved
            .receipt_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(|_| StoreError::Unavailable)?;
        as_json(&InboundRoute {
            scope: wire_scope,
            sequence: decimal(reserved.sequence)?,
            receipt,
            media_limits: media.map(|_| intake::media_limits()),
            quote_text: true,
        })
    }

    /// `null`: Core does not serve the group, or the sender was revoked.
    /// `known`: observe the message again. `unknown`: nobody listed.
    async fn match_sender(&self, asked: MatchSender) -> Result<Value> {
        let session = self.session(&asked.account_id, &asked.session_epoch)?;
        let route = self
            .store
            .whatsapp_ingress_route(
                asked.account_id.as_str(),
                asked.chat_id.as_str(),
                intake::ChatKind::Group,
            )
            .await?;
        let Some((binding_id, _)) = route else {
            return Ok(Value::Null);
        };
        let sender = asked.sender_id.as_str();
        let known = self
            .store
            .match_whatsapp_sender(
                &session,
                &BindingScope {
                    binding_id: &binding_id,
                    chat_id: asked.chat_id.as_str(),
                    chat_kind: intake::ChatKind::Group,
                },
                sender,
                asked.phone_id.as_ref().map(WireId::as_str),
            )
            .await?;
        if !known
            && self
                .store
                .whatsapp_ingress_sender(&binding_id, sender)
                .await?
                == Some(false)
        {
            return Ok(Value::Null);
        }
        Ok(json!({ "state": if known { "known" } else { "unknown" }, "binding_id": binding_id }))
    }

    async fn end_deleted(&self, session: &Session<'_>, event: &ObserveInbound) -> Result<()> {
        let kind = chat_kind(event.chat_kind);
        let route = self
            .store
            .whatsapp_ingress_route(event.account_id.as_str(), event.chat_id.as_str(), kind)
            .await?;
        let Some((binding_id, _)) = route else {
            return Ok(());
        };
        let scope = BindingScope {
            binding_id: &binding_id,
            chat_id: event.chat_id.as_str(),
            chat_kind: kind,
        };
        match self
            .store
            .end_deleted_whatsapp_ingress(session, &scope, &event.event_id)
            .await
        {
            // Core never reserved this message.
            Err(StoreError::NotFound) => Ok(()),
            result => result,
        }
    }

    fn report(&self, binding_id: &str, provider_message_id: &WireId, refusal: CoreRefusal) {
        if let Some(reports) = &self.refusals {
            // A closed receiver only means nobody answers refusals now.
            let _ = reports.send(ObservedRefusal {
                binding_id: binding_id.to_owned(),
                provider_message_id: provider_message_id.as_str().to_owned(),
                refusal,
            });
        }
    }

    async fn completion(&self, report: EnvelopeV1) -> Result<Value> {
        match report {
            EnvelopeV1::InboundEvent {
                scope: wire_scope,
                session_epoch,
                event_id,
                provider_message_id,
                sender_id,
                from_me,
                sequence,
                change,
                ..
            } => {
                let session = self.session(&wire_scope.account_id, &session_epoch)?;
                if from_me {
                    return Err(StoreError::NotFound);
                }
                let receipt = self
                    .store
                    .complete_whatsapp_ingress(
                        &session,
                        &scope(&wire_scope),
                        intake::Completion {
                            event_id: &event_id,
                            provider_message_id: &provider_message_id,
                            sender_id: &sender_id,
                            from_me,
                            sequence: number(&sequence)?,
                            change,
                        },
                    )
                    .await?;
                as_json(&receipt)
            }
            EnvelopeV1::Failure {
                account_id,
                session_epoch,
                failed:
                    FailedOperation::Inbound {
                        scope: wire_scope,
                        event_id,
                    },
                code,
                observed_at_ms,
                ..
            } if wire_scope.account_id == account_id => {
                let session = self.session(&account_id, &session_epoch)?;
                let receipt = self
                    .store
                    .record_whatsapp_ingress_failure(
                        &session,
                        &scope(&wire_scope),
                        &event_id,
                        code,
                        number(&observed_at_ms)?,
                    )
                    .await?;
                as_json(&receipt)
            }
            EnvelopeV1::Failure {
                account_id,
                session_epoch,
                failed: FailedOperation::Session {},
                ..
            } => {
                self.session(&account_id, &session_epoch)?;
                Ok(Value::Null)
            }
            EnvelopeV1::Session {
                ref account_id,
                ref session_epoch,
                ..
            }
            | EnvelopeV1::Receipt {
                scope: Scope { ref account_id, .. },
                ref session_epoch,
                ..
            }
            | EnvelopeV1::Failure {
                ref account_id,
                ref session_epoch,
                failed: FailedOperation::Send { .. },
                ..
            } => {
                self.session(account_id, session_epoch)?;
                self.egress_report(report).await
            }
            _ => Err(StoreError::Invalid),
        }
    }

    /// Settle one egress report. A report for an attempt this grant cannot
    /// settle any more (fenced or conflicting) is dropped and the connection
    /// stays up. A transient Store failure is retried with a short backoff;
    /// if it persists the connection closes, because the leaf reports a
    /// session state or a send failure only once and a dropped report would
    /// stall the account. Closing retires the grant, and the leaf reports
    /// again on reconnect. Only a malformed report closes it at once.
    async fn egress_report(&self, report: EnvelopeV1) -> Result<Value> {
        let peer = self.sender_peer().ok_or(StoreError::NotFound)?;
        let mut delay = REPORT_RETRY_FIRST;
        let mut attempts = 0;
        loop {
            match record_leaf_report(&self.store, &peer, report.clone()).await {
                Ok(()) => return Ok(Value::Null),
                Err(RuntimeStoreError::InvalidInput) => return Err(StoreError::Invalid),
                Err(RuntimeStoreError::Busy | RuntimeStoreError::Unavailable) => {
                    attempts += 1;
                    if attempts >= REPORT_RETRIES {
                        eprintln!("whatsapp_leaf egress_report_unrecorded; closing connection");
                        return Err(StoreError::Unavailable);
                    }
                    tokio::time::sleep(delay).await;
                    delay *= 3;
                }
                Err(error) => {
                    eprintln!("whatsapp_leaf egress_report_dropped reason={error:?}");
                    return Ok(Value::Null);
                }
            }
        }
    }

    /// Answer one `read_attachment` request with the verified bytes, or a
    /// refusal, on this connection.
    async fn read_attachment(
        &self,
        id: &WireId,
        request: &[u8],
        writer: &FrameWriter,
    ) -> io::Result<()> {
        let binding = serde_json::from_slice::<Value>(request)
            .ok()
            .and_then(|value| {
                value["value"]["scope"]["binding_id"]
                    .as_str()
                    .map(str::to_owned)
            })
            .unwrap_or_default();
        let sender = self
            .egress
            .as_ref()
            .and_then(|egress| egress.sender(&binding));
        let released = match (self.sender_peer(), self.link.as_ref(), sender) {
            (Some(peer), Some(link), Some(sender)) => {
                ReplyTransport::new(
                    &self.store,
                    sender.store(),
                    sender.producer(),
                    sender.credential(),
                    peer,
                    sender.export_root(),
                )
                .read_attachment(request, |frame| link.try_send_frame(frame.to_vec()))
                .await
            }
            _ => Err(RuntimeStoreError::Fenced),
        };
        match released {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(error),
            Err(error) => {
                eprintln!("whatsapp_leaf attachment_refused reason={error:?}");
                writer
                    .write(&json!({"kind":"response","id":id,"ok":false}))
                    .await
            }
        }
    }
}

fn scope(wire: &Scope) -> BindingScope<'_> {
    BindingScope {
        binding_id: wire.binding_id.as_str(),
        chat_id: wire.chat_id.as_str(),
        chat_kind: chat_kind(wire.chat_kind),
    }
}

fn chat_kind(value: ChatKind) -> intake::ChatKind {
    match value {
        ChatKind::Group => intake::ChatKind::Group,
        ChatKind::Direct => intake::ChatKind::Direct,
    }
}

fn number(value: &Decimal) -> Result<u64> {
    value.as_str().parse().map_err(|_| StoreError::Invalid)
}

fn decimal(value: u64) -> Result<Decimal> {
    Decimal::try_from(value.to_string()).map_err(|_| StoreError::Unavailable)
}

fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T> {
    serde_json::from_value(value).map_err(|_| StoreError::Invalid)
}

fn as_json(value: &impl serde::Serialize) -> Result<Value> {
    serde_json::to_value(value).map_err(|_| StoreError::Unavailable)
}

async fn serve_frames<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    stream: S,
    mut peer: Peer,
) -> io::Result<()> {
    let (mut reader, writer) = tokio::io::split(stream);
    let writer = FrameWriter::new(writer);
    let served = read_frames(&mut reader, &writer, &mut peer).await;
    peer.close();
    if let Some(sender) = peer.sender_peer() {
        peer.store.retire_whatsapp_sender(&sender).await.ok();
    }
    served
}

async fn read_frames<R: AsyncRead + Unpin>(
    stream: &mut R,
    writer: &FrameWriter,
    peer: &mut Peer,
) -> io::Result<()> {
    loop {
        // An idle healthy browser session can stay connected. Once the first
        // byte arrives, cap the time to read the frame and write its response.
        let mut header = [0; 8];
        // A link whose outbox write failed ends the connection here, so the
        // grant is retired now and the leaf reconnects and reports again.
        let first = match peer.link.clone() {
            Some(link) => tokio::select! {
                read = stream.read(&mut header[..1]) => read?,
                _ = link.aborted() => {
                    return Err(io::Error::from(ErrorKind::ConnectionAborted));
                }
            },
            None => stream.read(&mut header[..1]).await?,
        };
        if first == 0 {
            return Ok(());
        }
        let process = async {
            stream.read_exact(&mut header[1..]).await?;
            let control_len = u32::from_be_bytes(header[..4].try_into().unwrap()) as usize;
            let media_len = u32::from_be_bytes(header[4..].try_into().unwrap()) as usize;
            if control_len == 0 || control_len > MAX_CONTROL_BYTES || media_len > MAX_MEDIA_BYTES {
                return Err(io::Error::from(ErrorKind::InvalidData));
            }
            let mut control = vec![0; control_len];
            stream.read_exact(&mut control).await?;
            let value: Value = serde_json::from_slice(&control)
                .map_err(|_| io::Error::from(ErrorKind::InvalidData))?;
            let kind = value.get("kind").and_then(Value::as_str);
            if kind == Some("request") {
                let request: Request =
                    decode(value).map_err(|_| io::Error::from(ErrorKind::InvalidData))?;
                let mut bytes = vec![0; media_len];
                stream.read_exact(&mut bytes).await?;
                let id = request.id.clone();
                if request.method == "read_attachment" && bytes.is_empty() {
                    return peer.read_attachment(&id, &control, writer).await;
                }
                let result = peer.request(request, bytes, writer).await;
                let response = match result {
                    Ok(value) => json!({"kind":"response","id":id,"ok":true,"value":value}),
                    Err(_) => json!({"kind":"response","id":id,"ok":false}),
                };
                writer.write(&response).await?;
            } else if media_len != 0 {
                return Err(io::Error::from(ErrorKind::InvalidData));
            } else if kind == Some("group_result") {
                decode(value)
                    .and_then(|envelope| peer.group_result(envelope))
                    .map_err(|_| io::Error::from(ErrorKind::InvalidData))?;
            } else if kind == Some("provider_ack") {
                let ack = decode(value).map_err(|_| io::Error::from(ErrorKind::InvalidData))?;
                peer.accept_provider_ack(ack)
                    .await
                    .map_err(|_| io::Error::from(ErrorKind::InvalidData))?;
            } else {
                let report = decode(value).map_err(|_| io::Error::from(ErrorKind::InvalidData))?;
                peer.completion(report)
                    .await
                    .map_err(|_| io::Error::from(ErrorKind::InvalidData))?;
            }
            Ok(())
        };
        tokio::time::timeout(FRAME_TIMEOUT, process)
            .await
            .map_err(|_| io::Error::from(ErrorKind::TimedOut))??;
        peer.copies.first_try(COPY_TIMEOUT).await;
    }
}

#[cfg(test)]
mod tests;
