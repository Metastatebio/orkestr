//! Translate authorized Core replies and authenticated WhatsApp egress observations.
//!
//! The connection owner supplies the exclusive authenticated peer and owns
//! shutdown on a partial frame. The route switch owns the listener and account enrollment.

mod reply_files;
mod sender_hooks;
mod svg_archive;
#[cfg(test)]
mod tests;

use orkestr_v2_application::runtime::{Result, RuntimeStoreError};
use orkestr_v2_contracts::whatsapp_transport::{
    AttachmentReadRequest, ChatKind, Decimal, DispatchState, EnvelopeV1, FailedOperation,
    FailureCode, Receipt, Scope, SessionState, WireId,
};
use orkestr_v2_contracts::{ConversationId, EventId, OwnerId};
use orkestr_v2_store_sqlite::{
    whatsapp_egress::{
        AckCorrelation, AnswersSince, CorrelatedOutcome, DeliveryState, Dispatch, ProviderAck,
        SendScope, SenderPeer, SenderStatus,
    },
    AutomaticReplyProducer, Store,
};
use reply_files::prepare_parts;
pub(crate) use reply_files::{file_part, prepared_file_part};
use std::io;
pub(crate) use svg_archive::sent_length;
use uuid::Uuid;

const MAX_FRAME: usize = 256 * 1024;
const MAX_BINARY: usize = 64 * 1024 * 1024;

/// Trusted output identity. Force-start replay passes the original output event.
pub struct FrozenReply<'a> {
    pub owner: &'a OwnerId,
    pub conversation: &'a ConversationId,
    pub scope: &'a Scope,
    pub input_id: Uuid,
    pub effect: &'a EventId,
    pub text: &'a str,
}

/// Server-side egress processor bound to a single authenticated leaf connection.
/// The owner must retire it and stop the former browser before replacement.
pub struct ReplyTransport<'a> {
    store: &'a Store,
    producer_store: &'a Store,
    producer: &'a AutomaticReplyProducer,
    credential: &'a str,
    peer: SenderPeer,
    export_root: &'a std::path::Path,
    work_notices: Option<super::egress::observer::work::SharedNotices>,
    answers_since: AnswersSince,
}

impl<'a> ReplyTransport<'a> {
    pub fn new(
        store: &'a Store,
        producer_store: &'a Store,
        producer: &'a AutomaticReplyProducer,
        credential: &'a str,
        peer: SenderPeer,
        export_root: &'a std::path::Path,
    ) -> Self {
        Self {
            store,
            producer_store,
            producer,
            credential,
            peer,
            export_root,
            work_notices: None,
            answers_since: AnswersSince::default(),
        }
    }

    /// Without it no answer to a host tool result or a note is sent.
    pub fn with_answers_since(mut self, since: AnswersSince) -> Self {
        self.answers_since = since;
        self
    }

    pub fn with_work_notices(
        mut self,
        notices: super::egress::observer::work::SharedNotices,
    ) -> Self {
        self.work_notices = Some(notices);
        self
    }

    pub async fn queue(&self, reply: &FrozenReply<'_>) -> Result<Vec<String>> {
        let parts = prepare_parts(self.store, self.credential, self.export_root, reply).await?;
        self.producer_store
            .queue_whatsapp_reply(
                self.credential,
                self.producer,
                reply.input_id,
                &store_scope(reply.scope),
                &reply.effect.to_string(),
                &parts,
            )
            .await
    }

    /// The caller executes one short, nonblocking write on this exclusive peer.
    /// On incomplete write it closes the physical connection and retires its grant.
    ///
    /// When the attempt was committed but the second Store step failed before
    /// the write closure ran, nothing was written: the attempt is recorded as
    /// a retryable `not_attempted` so the send is retried under a new attempt.
    /// If even that cannot be recorded, the result is a failed write, which
    /// tells the caller to drop the connection.
    pub async fn send(
        &self,
        id: &str,
        write: impl FnOnce(&[u8]) -> io::Result<()>,
    ) -> Result<io::Result<()>> {
        // Known limit: this read ends before the attempt is reserved and
        // written. A second chat enabled, or an age limit passed, in between
        // (normally milliseconds) does not stop this one send.
        self.admit_send(id).await?;
        let pending = self
            .producer_store
            .begin_whatsapp_attempt(self.credential, self.producer, &self.peer, id, None)
            .await?;
        let scope = pending.dispatch().scope.clone();
        let attempt_id = pending.dispatch().attempt_id.to_string();
        let wrote = std::sync::atomic::AtomicBool::new(false);
        let transmitted = self
            .producer_store
            .transmit_whatsapp(
                self.credential,
                self.producer,
                &self.peer,
                pending,
                |dispatch| {
                    wrote.store(true, std::sync::atomic::Ordering::SeqCst);
                    let envelope = wire_send(dispatch).map_err(|_| io::ErrorKind::InvalidData)?;
                    write(&frame(&envelope, &[])?)
                },
            )
            .await;
        match transmitted {
            Err(error) if !wrote.load(std::sync::atomic::Ordering::SeqCst) => {
                if self.release_unwritten(&scope, id, &attempt_id).await {
                    Err(error)
                } else {
                    Ok(Err(io::Error::from(io::ErrorKind::Interrupted)))
                }
            }
            other => other,
        }
    }

    /// Record that an attempt was reserved but never written. `false` when it
    /// could not be recorded, so the send must be settled by closing the link.
    pub async fn release_unwritten(
        &self,
        scope: &SendScope,
        send_id: &str,
        attempt_id: &str,
    ) -> bool {
        let outcome = CorrelatedOutcome::Failure {
            code: "transport_unavailable".to_owned(),
            dispatch: "not_attempted".to_owned(),
            retryable_pre_invocation: true,
        };
        let mut delay = std::time::Duration::from_millis(50);
        for _ in 0..4 {
            let observed = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_millis() as i64);
            match self
                .store
                .record_whatsapp_outcome(&self.peer, scope, send_id, attempt_id, observed, &outcome)
                .await
            {
                Ok(()) => return true,
                // The grant or attempt is already gone: the disconnect settles it.
                Err(RuntimeStoreError::Fenced) => return false,
                Err(_) => {
                    tokio::time::sleep(delay).await;
                    delay *= 3;
                }
            }
        }
        false
    }

    pub async fn disconnected(&self) -> Result<()> {
        self.store.retire_whatsapp_sender(&self.peer).await
    }

    pub async fn observe(&self, json: &[u8]) -> Result<()> {
        if json.len() > MAX_FRAME {
            return Err(RuntimeStoreError::InvalidInput);
        }
        let observation: serde_json::Value =
            serde_json::from_slice(json).map_err(|_| RuntimeStoreError::InvalidInput)?;
        if observation
            .get("kind")
            .is_some_and(|kind| kind == "provider_ack")
        {
            let ack: orkestr_v2_contracts::whatsapp_transport::ProviderAckObservation =
                serde_json::from_value(observation).map_err(|_| RuntimeStoreError::InvalidInput)?;
            self.check_peer(&ack.account_id, &ack.session_epoch)?;
            return record_provider_ack(self.store, &self.peer, ack).await;
        }
        let envelope =
            serde_json::from_value(observation).map_err(|_| RuntimeStoreError::InvalidInput)?;
        match record_leaf_report(self.store, &self.peer, envelope).await? {
            ReportFollowUp::None => Ok(()),
            ReportFollowUp::FileNotSent {
                scope,
                send_id,
                attempt_id,
            } => self.queue_file_failure(&scope, &send_id, &attempt_id).await,
        }
    }

    /// Release one verified frame on this exclusive peer after the Store transaction.
    pub async fn read_attachment(
        &self,
        request: &[u8],
        write: impl FnOnce(&[u8]) -> io::Result<()>,
    ) -> Result<io::Result<()>> {
        if request.len() > MAX_FRAME {
            return Err(RuntimeStoreError::InvalidInput);
        }
        let request: AttachmentReadRequest =
            serde_json::from_slice(request).map_err(|_| RuntimeStoreError::InvalidInput)?;
        self.check_peer(
            &request.value.scope.account_id,
            &request.value.session_epoch,
        )?;
        reply_files::release(self, &request, write).await
    }

    fn check_peer(&self, account: &WireId, epoch: &Decimal) -> Result<()> {
        if account.as_str() != self.peer.account_id || number(epoch)? != self.peer.epoch {
            return Err(RuntimeStoreError::Fenced);
        }
        Ok(())
    }
}

/// What the sender does after a recorded leaf report.
pub(crate) enum ReportFollowUp {
    None,
    /// A file part was never attempted: queue its stable not-sent line.
    FileNotSent {
        scope: SendScope,
        send_id: String,
        attempt_id: String,
    },
}

/// Record one leaf egress report (`receipt`, a send `failure` or `session`)
/// against the exact authenticated sender peer. Any other envelope is invalid.
pub(crate) async fn record_leaf_report(
    store: &Store,
    peer: &SenderPeer,
    envelope: EnvelopeV1,
) -> Result<ReportFollowUp> {
    let check = |account: &WireId, epoch: &Decimal| -> Result<()> {
        if account.as_str() != peer.account_id || number(epoch)? != peer.epoch {
            return Err(RuntimeStoreError::Fenced);
        }
        Ok(())
    };
    match envelope {
        EnvelopeV1::Receipt {
            scope,
            session_epoch,
            send_id,
            attempt_id,
            receipt_id,
            observed_at_ms,
            result,
            ..
        } => {
            check(&scope.account_id, &session_epoch)?;
            let result = receipt(receipt_id, result);
            store
                .record_whatsapp_outcome(
                    peer,
                    &store_scope(&scope),
                    send_id.as_str(),
                    attempt_id.as_str(),
                    number(&observed_at_ms)?,
                    &result,
                )
                .await?;
            Ok(ReportFollowUp::None)
        }
        EnvelopeV1::Failure {
            account_id,
            session_epoch,
            observed_at_ms,
            code,
            failed:
                FailedOperation::Send {
                    scope,
                    send_id,
                    attempt_id,
                    dispatch,
                },
            ..
        } => {
            check(&account_id, &session_epoch)?;
            if scope.account_id != account_id {
                return Err(RuntimeStoreError::Fenced);
            }
            let outcome = CorrelatedOutcome::Failure {
                code: enum_string(code)?,
                dispatch: enum_string(dispatch)?,
                retryable_pre_invocation: dispatch == DispatchState::NotAttempted
                    && matches!(
                        code,
                        FailureCode::TransportUnavailable
                            | FailureCode::SessionUnavailable
                            | FailureCode::AuthenticationRequired
                            | FailureCode::TransportTimeout
                    ),
            };
            let scope = store_scope(&scope);
            store
                .record_whatsapp_outcome(
                    peer,
                    &scope,
                    send_id.as_str(),
                    attempt_id.as_str(),
                    number(&observed_at_ms)?,
                    &outcome,
                )
                .await?;
            if dispatch == DispatchState::NotAttempted {
                return Ok(ReportFollowUp::FileNotSent {
                    scope,
                    send_id: send_id.as_str().to_owned(),
                    attempt_id: attempt_id.as_str().to_owned(),
                });
            }
            Ok(ReportFollowUp::None)
        }
        EnvelopeV1::Session {
            account_id,
            session_epoch,
            sequence,
            state,
            ..
        } => {
            check(&account_id, &session_epoch)?;
            let state = match state {
                SessionState::Connecting => SenderStatus::Connecting,
                SessionState::Ready => SenderStatus::Ready,
                SessionState::Disconnected => SenderStatus::Disconnected,
                SessionState::AuthenticationRequired => SenderStatus::AuthenticationRequired,
            };
            store
                .record_whatsapp_sender_session(peer, number(&sequence)?, state)
                .await?;
            Ok(ReportFollowUp::None)
        }
        _ => Err(RuntimeStoreError::InvalidInput),
    }
}

fn wire_id(value: &str) -> Result<WireId> {
    value
        .to_owned()
        .try_into()
        .map_err(|_| RuntimeStoreError::InvalidInput)
}
pub(super) async fn record_provider_ack(
    store: &Store,
    peer: &SenderPeer,
    ack: orkestr_v2_contracts::whatsapp_transport::ProviderAckObservation,
) -> Result<()> {
    if !ack.has_valid_correlation() {
        return Err(RuntimeStoreError::InvalidInput);
    }
    let raw = ProviderAck {
        chat_id: ack.chat_id.into(),
        provider_message_id: ack.provider_message_id.into(),
        observed_ms: number(&ack.observed_at_ms)?,
        ack: ack.ack,
    };
    // The leaf's durable correlation binds the provider id to the exact
    // attempt when Core lost the send result. Every ACK then joins by
    // exact provider id.
    match (ack.binding_id, ack.send_id, ack.attempt_id) {
        (Some(binding_id), Some(send_id), Some(attempt_id)) => {
            store
                .record_whatsapp_correlated_ack(
                    peer,
                    &AckCorrelation {
                        binding_id: binding_id.into(),
                        send_id: send_id.into(),
                        attempt_id: attempt_id.into(),
                    },
                    &raw,
                )
                .await
        }
        _ => store.record_whatsapp_provider_ack(peer, &raw).await,
    }
}

fn number(value: &Decimal) -> Result<i64> {
    value
        .as_str()
        .parse()
        .map_err(|_| RuntimeStoreError::InvalidInput)
}
fn decimal(value: i64) -> Result<Decimal> {
    value
        .to_string()
        .try_into()
        .map_err(|_| RuntimeStoreError::InvalidInput)
}
fn enum_string(value: impl serde::Serialize) -> Result<String> {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .ok_or(RuntimeStoreError::InvalidInput)
}
fn store_scope(scope: &Scope) -> SendScope {
    SendScope {
        binding_id: scope.binding_id.as_str().to_owned(),
        account_id: scope.account_id.as_str().to_owned(),
        chat_id: scope.chat_id.as_str().to_owned(),
        chat_kind: match scope.chat_kind {
            ChatKind::Group => "group",
            ChatKind::Direct => "direct",
        }
        .into(),
    }
}
fn wire_send(send: &Dispatch) -> Result<EnvelopeV1> {
    let scope = Scope {
        binding_id: wire_id(&send.scope.binding_id)?,
        account_id: wire_id(&send.scope.account_id)?,
        chat_id: wire_id(&send.scope.chat_id)?,
        chat_kind: match send.scope.chat_kind.as_str() {
            "group" => ChatKind::Group,
            "direct" => ChatKind::Direct,
            _ => return Err(RuntimeStoreError::Unavailable),
        },
    };
    Ok(EnvelopeV1::Send {
        schema_version: 1.try_into().map_err(|_| RuntimeStoreError::Unavailable)?,
        scope,
        session_epoch: decimal(send.sender_epoch)?,
        send_id: wire_id(&send.send_id)?,
        attempt_id: wire_id(&send.attempt_id)?,
        sequence: decimal(send.sequence)?,
        action: serde_json::from_str(&send.action_json)
            .map_err(|_| RuntimeStoreError::Unavailable)?,
    })
}
fn receipt(id: WireId, receipt: Receipt) -> CorrelatedOutcome {
    let (state, provider) = match receipt {
        Receipt::Accepted {
            provider_message_id,
        } => (DeliveryState::Accepted, Some(provider_message_id)),
        Receipt::Delivered {
            provider_message_id,
        } => (DeliveryState::Delivered, Some(provider_message_id)),
        Receipt::ReadByRecipient {
            provider_message_id,
        } => (DeliveryState::Read, Some(provider_message_id)),
        Receipt::MarkedRead {} => (DeliveryState::MarkedRead, None),
    };
    CorrelatedOutcome::Receipt {
        id: id.into(),
        state,
        provider_message_id: provider.map(Into::into),
    }
}
fn frame(message: &impl serde::Serialize, media: &[u8]) -> io::Result<Vec<u8>> {
    let json = serde_json::to_vec(message).map_err(|_| io::ErrorKind::InvalidData)?;
    if json.len() > MAX_FRAME || media.len() > MAX_BINARY {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut buffer = Vec::with_capacity(8 + json.len() + media.len());
    buffer.extend((json.len() as u32).to_be_bytes());
    buffer.extend((media.len() as u32).to_be_bytes());
    buffer.extend(json);
    buffer.extend_from_slice(media);
    Ok(buffer)
}
