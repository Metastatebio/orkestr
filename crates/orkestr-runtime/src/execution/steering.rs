//! A consumed steer is one immutable native frame, never a dispatch retry.
use super::{pump::CodexOutput, *};
use crate::broker::channel::{BrokerChannel, PreparedRequest};
use orkestr_v2_application::runtime::RuntimeStoreError;
use orkestr_v2_store_sqlite::{CodexSteeringAuthority, ConsumedSteering, Store};
use std::sync::Arc;

/// Native acknowledgement is independent of terminal provider completion.
#[derive(Debug, PartialEq, Eq)]
pub enum SteeringProgress {
    Pending,
    Acknowledged,
    /// The native refused it: Core returned the input to its queue.
    Refused,
    /// Written, but Core could not record the native's answer.
    Unresolved,
}
/// Local transport availability only; Core must separately authorize each request.
/// Counts belong to the persistent child and survive accepted-turn transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SteeringReadiness {
    pub ready: bool,
    pub used: usize,
    pub remaining: usize,
}
pub(super) struct SteerWrite {
    delivery: Option<Box<ConsumedSteering>>,
    bytes: Vec<u8>,
    lineage: Arc<()>,
    proof: Option<PreparedRequest>,
    written: bool,
}
impl SteerWrite {
    pub(super) fn unprepared(&self) -> bool {
        self.proof.is_none() && !self.written
    }
    pub(super) fn prepare(&mut self, channel: &mut BrokerChannel) -> Result<(), Blocker> {
        if self.proof.is_some() || self.written {
            return Err(Blocker::Protocol);
        }
        self.proof = Some(channel.take_prepared()?);
        Ok(())
    }
}
impl CodexOutput {
    /// A steer whose frame is not on the provider's pipe in full.
    pub(super) fn steering_unwritten(&self) -> bool {
        self.steering.as_ref().is_some_and(|steer| !steer.written)
    }
    /// Stop waiting for the answer to a written steer. Core keeps the
    /// delivery as unknown; nothing writes it again.
    pub(super) fn forget_steering(&mut self) {
        if self.steering.take().is_some() {
            if let Some(channel) = self.broker.as_mut() {
                channel.forget_steering();
            }
        }
    }
}
impl CodexPump {
    /// Give up on the native's answer to a written steer; the turn goes on.
    /// A frame that is only partly on the pipe cannot be left behind.
    pub fn abandon_steering(&mut self) -> Result<(), Blocker> {
        if self.source.steering_unwritten() {
            self.source.child.quarantine();
            self.source.failed = Some(Blocker::Protocol);
            return Err(Blocker::Protocol);
        }
        self.source.forget_steering();
        Ok(())
    }

    /// Sampling never reserves an ID or creates authority. An exhausted child
    /// remains exhausted across accepted turns and successful lease renewal.
    pub fn steering_readiness(&self) -> SteeringReadiness {
        let (used, channel_ready) = self
            .source
            .broker
            .as_ref()
            .map_or((0, false), BrokerChannel::steering_capacity);
        SteeringReadiness {
            ready: channel_ready
                && self.source.failed.is_none()
                && !self.source.eof
                && self.source.writing.is_none()
                && self.source.steering.is_none()
                && self.source.workspace_write.is_none()
                && self.pending_workspace_exec().is_none()
                && self.cursor.pending().is_none(),
            used,
            remaining: 128_usize.saturating_sub(used),
        }
    }

    /// Capture the Core issuer before attachment; bind it only to the native
    /// turn actually observed on this owned channel. No caller turn ID exists.
    pub async fn bind_steering_turn(
        &self,
        store: &Store,
        authority: &CodexSteeringAuthority,
    ) -> Result<(), Blocker> {
        if authority.provider() != &self.admission
            || self.source.failed.is_some()
            || self.cursor.pending().is_some()
            || self.source.writing.is_some()
        {
            return Err(Blocker::Protocol);
        }
        let turn = self
            .source
            .broker
            .as_ref()
            .ok_or(Blocker::Unsupported)?
            .steering_turn()?;
        store
            .bind_codex_steering_turn(authority, turn)
            .await
            .map_err(|_| Blocker::Protocol)
    }
    /// Takes the already consumed Core capability on every outcome. Flush the
    /// broker pipe and drive step/poll_steering under the same per-run lock.
    pub fn begin_steering(&mut self, delivery: Box<ConsumedSteering>) -> Result<(), Blocker> {
        let result = (|| {
            if self.source.failed.is_some()
                || self.source.eof
                || self.source.writing.is_some()
                || self.source.steering.is_some()
                || self.source.workspace_write.is_some()
                || self.pending_workspace_exec().is_some()
                || self.cursor.pending().is_some()
                || delivery.provider() != &self.admission
                || delivery.written_bytes() != 0
            {
                return Err(Blocker::Protocol);
            }
            let channel = self.source.broker.as_mut().ok_or(Blocker::Unsupported)?;
            if channel.steering_turn()? != delivery.expected_turn_id() {
                return Err(Blocker::Protocol);
            }
            let frame = frame(&delivery);
            let mut bytes = serde_json::to_vec(&frame).map_err(|_| Blocker::Protocol)?;
            if !crate::containment::input_frame_fits(&bytes) {
                return Err(Blocker::Protocol);
            }
            bytes.push(b'\n');
            let (lineage, envelope) = channel.steering(
                delivery.request_id().to_string(),
                delivery.expected_turn_id(),
                frame,
            )?;
            self.source
                .child
                .enqueue_steering(&self.source.scope, &lineage, &envelope)
                .map_err(|_| Blocker::Protocol)?;
            self.source.steering = Some(SteerWrite {
                delivery: Some(delivery),
                bytes,
                lineage,
                proof: None,
                written: false,
            });
            Ok(())
        })();
        if result.is_err() {
            self.source.child.quarantine();
            self.source.failed = Some(Blocker::Protocol);
        }
        result
    }
    /// The turn ended with a steer on its way: read on until the native, or the
    /// broker, says what became of it. Nothing more is written.
    pub async fn settle_steering(&mut self, store: &Store) -> Result<SteeringProgress, Blocker> {
        if self.step(store).await.is_err() {
            return Err(Blocker::Protocol);
        }
        let unwritten = self.source.steering.as_ref().is_some_and(|steer| {
            steer.proof.is_some()
                && steer
                    .delivery
                    .as_ref()
                    .is_some_and(|d| d.written_bytes() == 0)
        });
        if !unwritten {
            let progress = self.poll_steering(store).await?;
            if progress == SteeringProgress::Pending && self.source.eof {
                // The native is gone: no answer can follow.
                return Err(Blocker::Protocol);
            }
            return Ok(progress);
        }
        let write = self.source.steering.take().ok_or(Blocker::Protocol)?;
        let (Some(proof), Some(delivery)) = (write.proof, write.delivery) else {
            return Err(Blocker::Protocol);
        };
        self.source
            .broker
            .as_mut()
            .ok_or(Blocker::Protocol)?
            .withdraw_steering(proof)?;
        recorded(
            store.acknowledge_codex_steering(*delivery, 0, false).await,
            false,
        )
    }

    /// One bounded nonblocking native suffix. Preparation/ACK waits occur
    /// outside SQLite. Any uncertainty about the written bytes burns the
    /// writer and quarantines the child; a missing answer does not.
    pub async fn poll_steering(&mut self, store: &Store) -> Result<SteeringProgress, Blocker> {
        let result = self.poll_steering_inner(store).await;
        if result.is_err() {
            self.source.child.quarantine();
            self.source.failed = Some(Blocker::Protocol);
        }
        result
    }
    async fn poll_steering_inner(&mut self, store: &Store) -> Result<SteeringProgress, Blocker> {
        let write = self.source.steering.as_mut().ok_or(Blocker::Protocol)?;
        let channel = self.source.broker.as_mut().ok_or(Blocker::Protocol)?;
        if write.unprepared() {
            // Only the broker's own refusal can answer a steer this early.
            if channel.take_steering_ack().is_none() {
                return Ok(SteeringProgress::Pending);
            }
            let delivery = write.delivery.take().ok_or(Blocker::Protocol)?;
            self.source.steering = None;
            return recorded(
                store.acknowledge_codex_steering(*delivery, 0, false).await,
                false,
            );
        }
        let delivery = write.delivery.as_mut().ok_or(Blocker::Protocol)?;
        if !write.written {
            let offset = delivery.written_bytes();
            if offset >= write.bytes.len() {
                return Err(Blocker::Protocol);
            }
            let end = (offset + 16384).min(write.bytes.len());
            self.source
                .child
                .write_steering_suffix(
                    store,
                    &self.source.scope,
                    &self.admission,
                    &write.lineage,
                    delivery,
                    &write.bytes[offset..end],
                )
                .map_err(|_| Blocker::Protocol)?;
            if delivery.written_bytes() != write.bytes.len() {
                return Ok(SteeringProgress::Pending);
            }
            channel.finish_provider_write(write.proof.take().ok_or(Blocker::Protocol)?)?;
            write.written = true;
        }
        let Some(accepted) = channel.take_steering_ack() else {
            return Ok(SteeringProgress::Pending);
        };
        let mut delivery = write.delivery.take().ok_or(Blocker::Protocol)?;
        // Nothing was read since the native took the input in (`poll`): a
        // message it was writing then is no answer to it.
        delivery.taken_while_writing(self.source.stream.writing());
        let result = store
            .acknowledge_codex_steering(*delivery, write.bytes.len(), accepted)
            .await;
        self.source.steering = None;
        recorded(result, accepted)
    }
}
fn recorded(
    result: Result<(), RuntimeStoreError>,
    accepted: bool,
) -> Result<SteeringProgress, Blocker> {
    match result {
        Ok(()) if accepted => Ok(SteeringProgress::Acknowledged),
        Ok(()) => Ok(SteeringProgress::Refused),
        Err(RuntimeStoreError::Busy | RuntimeStoreError::Unavailable) => {
            Ok(SteeringProgress::Unresolved)
        }
        Err(_) => Err(Blocker::Protocol),
    }
}
fn frame(delivery: &ConsumedSteering) -> serde_json::Value {
    let text = delivery.turn_text();
    let input = super::work_context::render(
        delivery.work_context(),
        delivery.provider().run.role,
        &text,
        text.clone(),
        super::house_rules::configured(),
    );
    json!({"id":delivery.request_id().to_string(),"method":"turn/steer","params":{
        "threadId":delivery.thread_id(),"expectedTurnId":delivery.expected_turn_id(),
        "input":input.codex()}})
}
