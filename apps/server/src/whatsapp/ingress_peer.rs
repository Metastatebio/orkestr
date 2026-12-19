//! WhatsApp ingress over the transport's authenticated local framed stream.

use crate::whatsapp::egress::refusals::{CoreRefusal, ObservedRefusal};
use orkestr_v2_application::{Result, StoreError};
use orkestr_v2_contracts::whatsapp_transport::ingress::{
    ChangeKind, GrantSession, InboundDeferred, InboundRoute, ObserveInbound, SessionGrant,
    StageInboundAttachment, MAX_CONTROL_BYTES, MAX_MEDIA_BYTES,
};
use orkestr_v2_contracts::whatsapp_transport::{
    ChatKind, Decimal, EnvelopeV1, FailedOperation, MediaKind, ProviderAckObservation, Scope,
    WireId,
};
use orkestr_v2_store_sqlite::whatsapp_ingress::{
    self as intake, BindingScope, EventKind, Observation, Session,
};
use orkestr_v2_store_sqlite::Store;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::{self, ErrorKind};
use std::num::NonZeroU16;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_rustls::server::TlsStream;

const FRAME_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const INGRESS_RETRY_MS: NonZeroU16 = NonZeroU16::new(1_000).unwrap();

/// Serve one already authenticated TLS connection from the WhatsApp Web leaf.
/// The listener must require client certificates. Core looks up the leaf by
/// the lowercase hexadecimal SHA-256 of the verified leaf certificate's DER.
pub async fn serve_whatsapp_ingress_peer<S>(stream: TlsStream<S>, store: Store) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    serve_whatsapp_ingress_peer_reporting(stream, store, None).await
}

/// [`serve_whatsapp_ingress_peer`] that also reports each input refused
/// before it has a sequence (an unknown or revoked sender, media on a binding
/// whose attachments are off) for the egress refusal answer.
pub async fn serve_whatsapp_ingress_peer_reporting<S>(
    stream: TlsStream<S>,
    store: Store,
    refusals: Option<RefusalReports>,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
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
            refusals,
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
    refusals: Option<RefusalReports>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    kind: RequestKind,
    id: WireId,
    method: String,
    value: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum RequestKind {
    Request,
}

impl Peer {
    async fn request(&mut self, inbound: Request, bytes: Vec<u8>) -> Result<Value> {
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
                    .begin_whatsapp_session(&self.peer, request.account_id.as_str())
                    .await?;
                let session = SessionGrant {
                    account_id: request.account_id,
                    session_epoch: decimal(epoch)?,
                };
                let result = as_json(&session)?;
                self.session = Some(session);
                Ok(result)
            }
            "observe_inbound" if bytes.is_empty() => self.observe(decode(value)?).await,
            "stage_attachment" => {
                let inbound: StageInboundAttachment = decode(value)?;
                let session = self.session(&inbound.scope.account_id, &inbound.session_epoch)?;
                let content = self
                    .store
                    .stage_whatsapp_attachment(
                        &session,
                        &scope(&inbound.scope),
                        inbound.event_id.as_str(),
                        &inbound.attachment,
                        bytes,
                    )
                    .await?;
                Ok(Value::String(content))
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

    fn accept_provider_ack(&self, ack: ProviderAckObservation) -> Result<()> {
        self.session(&ack.account_id, &ack.session_epoch)?;
        if !ack.has_valid_correlation() {
            return Err(StoreError::Invalid);
        }
        // This peer only owns ingress. Outbound settlement needs the egress
        // attempt join, so consume these observations without creating state.
        Ok(())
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
            (_, "image", Some(MediaKind::Image)) => Some(MediaKind::Image),
            (_, "document", Some(MediaKind::Document)) => Some(MediaKind::Document),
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
        let media_limits = media.and_then(intake::media_limits);
        if media.is_some() && (!allow_media || media_limits.is_none()) {
            if !allow_media && matches!(event.change, ChangeKind::Message) && !event.replay_only {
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
            media_limits,
        })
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
            }
            | EnvelopeV1::Session {
                account_id,
                session_epoch,
                ..
            } => {
                self.session(&account_id, &session_epoch)?;
                Ok(Value::Null)
            }
            _ => Err(StoreError::Invalid),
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

async fn serve_frames<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    mut peer: Peer,
) -> io::Result<()> {
    loop {
        // An idle healthy browser session can stay connected. Once the first
        // byte arrives, cap the time to read the frame and write its response.
        let mut header = [0; 8];
        if stream.read(&mut header[..1]).await? == 0 {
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
                let result = peer.request(request, bytes).await;
                let response = match result {
                    Ok(value) => json!({"kind":"response","id":id,"ok":true,"value":value}),
                    Err(_) => json!({"kind":"response","id":id,"ok":false}),
                };
                write_frame(&mut stream, &response).await?;
            } else if media_len != 0 {
                return Err(io::Error::from(ErrorKind::InvalidData));
            } else if kind == Some("provider_ack") {
                decode(value)
                    .and_then(|ack| peer.accept_provider_ack(ack))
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
    }
}

async fn write_frame<S: AsyncWrite + Unpin>(stream: &mut S, value: &Value) -> io::Result<()> {
    let value = serde_json::to_vec(value).map_err(|_| io::Error::from(ErrorKind::InvalidData))?;
    if value.len() > MAX_CONTROL_BYTES {
        return Err(io::Error::from(ErrorKind::InvalidData));
    }
    stream.write_u32(value.len() as u32).await?;
    stream.write_u32(0).await?;
    stream.write_all(&value).await?;
    stream.flush().await
}

#[cfg(test)]
mod tests;
