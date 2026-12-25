//! Apply observer decisions through Core's authenticated execution and intake APIs.

use super::{notices, Binding, CoreAction, DriveReport, ObserverError, ObserverState};
use crate::release_interruption::ReleaseInterruptions;
use crate::window_runtime::{Controller, WindowOutcome};
use crate::AppState;
use orkestr_v2_application::runtime::{Result, RuntimeStoreError};
use orkestr_v2_application::StoreError;
use orkestr_v2_contracts::{
    EventId, ExecutionAcceptanceRequest, ExecutionWindowRequest, ExecutionWindowState, MessageId,
    MessageRequest, OwnerInputRetirementReceipt, OwnerInputRetirementRequest, Receipt, RunId,
};
use orkestr_v2_store_sqlite::{
    whatsapp_egress::NativeHoldInterval, whatsapp_ingress::READMIT_REQUEST_PREFIX, Store,
};
use uuid::Uuid;

/// The execution authority and release evidence available to the observer.
pub struct CoreEffects<'a> {
    pub(super) store: &'a Store,
    app: Option<&'a AppState>,
    pub(super) window: Option<&'a Controller>,
    pub(super) releases: Option<&'a ReleaseInterruptions>,
}

impl<'a> CoreEffects<'a> {
    pub fn new(state: &'a AppState) -> Self {
        Self {
            store: &state.store,
            app: Some(state),
            window: state.window_controller.as_deref(),
            releases: state.release_interruptions.as_deref(),
        }
    }

    /// Record the conversation's native hold intervals, only when they
    /// differ from the ones this binding last recorded (`recorded`), so an
    /// unchanged hold opens no write transaction.
    pub(super) async fn sync_native_holds(
        &self,
        binding: &Binding<'_>,
        recorded: &mut Option<Vec<NativeHoldInterval>>,
        now_ms: i64,
    ) -> Result<()> {
        if let Some(holds) = self.app.and_then(|app| app.native_attach.as_deref()) {
            let intervals = holds
                .intervals(&binding.conversation, now_ms)
                .map_err(|_| RuntimeStoreError::Unavailable)?;
            if recorded.as_ref() == Some(&intervals) {
                return Ok(());
            }
            self.store
                .record_whatsapp_hold_intervals(&binding.owner, &binding.conversation, &intervals)
                .await?;
            *recorded = Some(intervals);
        }
        Ok(())
    }

    /// Core effects through the store alone: no window controller, release
    /// records or native holds.
    pub fn store_only(store: &'a Store) -> Self {
        Self {
            store,
            app: None,
            window: None,
            releases: None,
        }
    }
}

struct Readmitted {
    receipt: Receipt,
    window: Option<Uuid>,
}

trait Effects {
    async fn check_route(&self) -> Result<()>;
    async fn accept(&self, request: &ExecutionAcceptanceRequest) -> Result<()>;
    /// `None`: Core refuses the continuation for good.
    async fn readmit(
        &self,
        admission: &notices::Admission,
        now_ms: i64,
    ) -> Result<Option<Readmitted>>;
    async fn retire(
        &self,
        message: &MessageId,
        request: &OwnerInputRetirementRequest,
    ) -> Result<OwnerInputRetirementReceipt>;
}

struct BoundEffects<'a, 'b> {
    core: &'a CoreEffects<'b>,
    binding: &'a Binding<'b>,
}

impl Effects for BoundEffects<'_, '_> {
    async fn check_route(&self) -> Result<()> {
        let binding = self.binding;
        if !binding
            .producer
            .is_for(&binding.owner, &binding.conversation)
        {
            return Err(RuntimeStoreError::Fenced);
        }
        binding
            .producer_store
            .whatsapp_core_route(binding.credential, binding.producer, &binding.scope)
            .await
    }

    async fn accept(&self, request: &ExecutionAcceptanceRequest) -> Result<()> {
        let binding = self.binding;
        if !request.is_valid() {
            return Err(RuntimeStoreError::InvalidInput);
        }
        let receipt = self
            .core
            .store
            .accept_execution_authenticated(binding.credential, &binding.conversation, request)
            .await?;
        if !receipt.is_valid()
            || receipt.conversation_id != binding.conversation
            || receipt.run_id != request.run_id
            || receipt.completion_event_id != request.completion_event_id
            || receipt.request_key != request.request_key
            || receipt.requested_revision != request.expected_revision
        {
            return Err(RuntimeStoreError::Unavailable);
        }
        Ok(())
    }

    async fn readmit(
        &self,
        admission: &notices::Admission,
        now_ms: i64,
    ) -> Result<Option<Readmitted>> {
        let binding = self.binding;
        let retry = admission
            .retry_of
            .as_deref()
            .map(parse_id)
            .transpose()?
            .map(MessageId);
        let source = admission
            .continuation_source_run_id
            .as_deref()
            .map(parse_id)
            .transpose()?
            .map(RunId);
        let attempt = source
            .as_ref()
            .map(|run| run.0)
            .or_else(|| retry.as_ref().map(|message| message.0))
            .ok_or(RuntimeStoreError::InvalidInput)?;
        let key = format!(
            "{READMIT_REQUEST_PREFIX}{}:{attempt}",
            parse_id(&admission.input)?
        );
        let request = MessageRequest {
            client_message_id: key.clone(),
            text: admission.text.clone(),
            reply_to: None,
            expected_provider_generation: admission.expected_provider_generation,
            continuation_source_run_id: source.clone(),
            author: admission.author,
            owner_input_source: None,
            retry_of: retry.clone(),
            local_origin: None,
            whatsapp_ledger_reply: None,
        };
        let released = self
            .core
            .releases
            .zip(source.as_ref())
            .and_then(|(records, run)| records.grant(&binding.conversation, run, now_ms));
        let admitted = match self
            .core
            .store
            .admit_message_request(
                binding.credential,
                &binding.owner,
                &binding.conversation,
                request,
                released.as_ref(),
            )
            .await
        {
            Ok(admitted) => admitted,
            // The conversation moved on, or no release cut the run: the same
            // request is refused on every later pass too.
            Err(StoreError::SourceSuperseded | StoreError::ProviderGenerationMismatch)
                if source.is_some() =>
            {
                return Ok(None);
            }
            Err(error) => return Err(admission_error(error)),
        };
        let receipt = admitted.receipt;
        if let Some(retry) = &retry {
            self.core
                .store
                .link_message_retry(
                    &binding.owner,
                    &binding.conversation,
                    &receipt.message_id,
                    retry,
                )
                .await
                .map_err(admission_error)?;
        }
        if let (Some(_), Some(controller)) = (&source, self.core.window) {
            controller.wake_source_continuation(binding.credential);
        }
        if let Some(app) = self.core.app {
            let _ = crate::conversation_grants::ensure(
                app,
                binding.credential,
                &binding.owner,
                &binding.conversation,
            )
            .await;
        }
        let window = if receipt.disposition.is_some() {
            None
        } else {
            // Intake may already have queued a source continuation. Its own
            // queue intent takes precedence over a second window request.
            self.check_route().await?;
            self.core.request_window(binding, &receipt, &key).await?
        };
        Ok(Some(Readmitted { receipt, window }))
    }

    async fn retire(
        &self,
        message: &MessageId,
        request: &OwnerInputRetirementRequest,
    ) -> Result<OwnerInputRetirementReceipt> {
        let binding = self.binding;
        self.core
            .store
            .retire_owner_input_for_browser(
                binding.credential,
                &binding.conversation,
                message,
                request,
            )
            .await
    }
}

impl CoreEffects<'_> {
    async fn request_window(
        &self,
        binding: &Binding<'_>,
        receipt: &Receipt,
        key: &str,
    ) -> Result<Option<Uuid>> {
        let conversation = &binding.conversation;
        let credential = binding.credential;
        if let Some(controller) = self.window {
            let queue = controller.queue_status(credential, conversation).await?;
            if let Some(entry) = queue.entries.iter().find(|entry| {
                entry.input_message_id == receipt.message_id
                    && entry.input_event_id == receipt.event_id
            }) {
                return Ok(entry.window_id);
            }
        }
        let current = match self.window {
            Some(controller) => controller.status(credential, conversation).await?,
            None => {
                self.store
                    .execution_window_status_authenticated(credential, conversation)
                    .await?
            }
        };
        let mut request = ExecutionWindowRequest {
            request_key: format!("window:{key}"),
            input_message_id: receipt.message_id.clone(),
            input_event_id: receipt.event_id.clone(),
            input_request_key: key.to_owned(),
            expected_generation: 0,
            window_id: None,
            predecessor_window_id: None,
        };
        if let Some(current) = current {
            if current.input_message_id == receipt.message_id
                && current.input_event_id == receipt.event_id
            {
                return Ok(Some(current.window_id));
            }
            request.expected_generation = current.generation;
            match current.state {
                ExecutionWindowState::Active => request.window_id = Some(current.window_id),
                ExecutionWindowState::Closed => {
                    request.predecessor_window_id = Some(current.window_id)
                }
                _ => return Err(RuntimeStoreError::Busy),
            }
        }
        if self
            .store
            .is_restricted_conversation(conversation)
            .await
            .unwrap_or(true)
        {
            return Err(RuntimeStoreError::Conflict);
        }
        let outcome = match self.window {
            Some(controller) => controller
                .process(credential, &binding.owner, conversation, &request)
                .await
                .map_err(|_| RuntimeStoreError::Unavailable)?,
            None => WindowOutcome::Admitted(
                self.store
                    .admit_execution_window_authenticated(credential, conversation, &request)
                    .await?,
            ),
        };
        match outcome {
            WindowOutcome::Admitted(admission) => Ok(Some(admission.status.window_id)),
            WindowOutcome::Queued(entry) => Ok(entry.window_id),
            WindowOutcome::Fenced { .. } => Err(RuntimeStoreError::Conflict),
        }
    }
}

fn admission_error(error: StoreError) -> RuntimeStoreError {
    match error {
        StoreError::Invalid => RuntimeStoreError::InvalidInput,
        StoreError::NotFound => RuntimeStoreError::NotFound,
        StoreError::Unavailable => RuntimeStoreError::Unavailable,
        _ => RuntimeStoreError::Conflict,
    }
}

fn parse_id(id: &str) -> Result<Uuid> {
    Uuid::parse_str(id)
        .ok()
        .filter(|id| !id.is_nil())
        .ok_or(RuntimeStoreError::InvalidInput)
}

/// Recovery needs the retire receipt before it can decide on a retry.
pub(super) async fn retire(
    effects: &CoreEffects<'_>,
    binding: &Binding<'_>,
    message: &str,
    request: &OwnerInputRetirementRequest,
) -> Result<OwnerInputRetirementReceipt> {
    retire_checked(
        &BoundEffects {
            core: effects,
            binding,
        },
        message,
        request,
    )
    .await
}

async fn retire_checked(
    effects: &impl Effects,
    message: &str,
    request: &OwnerInputRetirementRequest,
) -> Result<OwnerInputRetirementReceipt> {
    effects.check_route().await?;
    effects
        .retire(&MessageId(parse_id(message)?), request)
        .await
}

pub(super) async fn apply(
    effects: &CoreEffects<'_>,
    binding: &Binding<'_>,
    state: &mut ObserverState,
    report: &mut DriveReport,
    now_ms: i64,
) {
    apply_actions(
        &BoundEffects {
            core: effects,
            binding,
        },
        state,
        report,
        now_ms,
    )
    .await;
}

async fn apply_actions(
    effects: &impl Effects,
    state: &mut ObserverState,
    report: &mut DriveReport,
    now_ms: i64,
) {
    if report.fenced {
        state.answers.clear_requested_accepts();
        return;
    }
    for (index, action) in report.core.iter().enumerate() {
        if report.core[..index].contains(action) {
            continue;
        }
        match apply_one(effects, state, action, now_ms).await {
            Ok(()) => {}
            Err(RuntimeStoreError::Fenced) => {
                report.fenced = true;
                break;
            }
            Err(error) => {
                state.answers.retry_accept(action);
                report
                    .errors
                    .push(("apply_core", ObserverError::Store(error)));
            }
        }
    }
    if report.fenced {
        for action in &report.core {
            state.answers.retry_accept(action);
        }
    }
}

async fn apply_one(
    effects: &impl Effects,
    state: &mut ObserverState,
    action: &CoreAction,
    now_ms: i64,
) -> Result<()> {
    match action {
        CoreAction::Accept {
            run_id,
            completion_event_id,
            expected_revision,
        } => {
            effects.check_route().await?;
            let run = parse_id(run_id)?;
            let completion = parse_id(completion_event_id)?;
            effects
                .accept(&ExecutionAcceptanceRequest {
                    run_id: RunId(run),
                    completion_event_id: EventId(completion),
                    expected_revision: *expected_revision,
                    request_key: format!("whatsapp:accept:{completion}:{expected_revision}"),
                })
                .await
        }
        CoreAction::Readmit { message_id, .. } => {
            effects.check_route().await?;
            let Some(admission) = state
                .notices
                .admissions
                .iter()
                .find(|a| a.input == *message_id)
            else {
                return Ok(());
            };
            let Some(Readmitted { receipt, window }) = effects.readmit(admission, now_ms).await?
            else {
                state.notices.refused_continuation(message_id);
                return Ok(());
            };
            let message = receipt.message_id.to_string();
            let event = receipt.event_id.to_string();
            state.notices.admitted(
                message_id,
                &message,
                &event,
                receipt.sequence,
                window.map(|id| id.to_string()).as_deref(),
                now_ms,
            );
            if receipt.disposition.is_some() {
                if let Some(row) = state
                    .notices
                    .rows
                    .iter_mut()
                    .find(|row| row.remote_id == *message_id)
                {
                    row.phase = "completed".into();
                }
            } else {
                state.answers.follow_readmitted(
                    message_id,
                    &message,
                    &event,
                    receipt.sequence,
                    now_ms,
                    state.notices.local_inputs.get(message_id),
                );
            }
            Ok(())
        }
        CoreAction::Retire { message_id, reason } => {
            retire_checked(
                effects,
                message_id,
                &OwnerInputRetirementRequest {
                    request_key: format!("whatsapp:retire:{message_id}"),
                    reason: reason.clone(),
                },
            )
            .await?;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests;
