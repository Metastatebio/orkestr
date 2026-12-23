//! The Core reads and the retirement the notice slice needs beyond
//! [`super::super::CoreView`], through the store functions their routes call.
//!
//! [`StoreEffects`] reads with the owner credential of the binding and
//! retires an input only after the binding's Core ownership check
//! (`Store::whatsapp_core_route`), so a binding the adapter still serves is
//! never touched. Model recovery uses the same durable Root call as chat commands.

use super::super::{apply_core, Binding};
use crate::whatsapp::egress::{host_tools, recovery::CoreError};
use orkestr_v2_application::runtime::{Result as StoreResult, RuntimeStoreError};
use orkestr_v2_contracts::{ConversationProvider, MessageId, OwnerInputRetirementRequest, RunId};
use orkestr_v2_store_sqlite::capability_registry::core_calls::CallSource;
use orkestr_v2_store_sqlite::ResourceError;
use serde_json::Value;
use uuid::Uuid;

/// Reads and mutations of the notice slice beyond the observer view.
#[allow(async_fn_in_trait)]
pub trait Effects {
    /// Root-recorded release interruptions are readable.
    fn release_interruptions(&self) -> bool;
    /// Root recorded `run` as interrupted by a release.
    async fn release_recorded(&mut self, run: &str) -> bool;
    /// `GET /held-inputs?message_id=`: the hold's boundary run when held.
    async fn hold(&mut self, message: &str) -> Result<Option<Option<String>>, CoreError>;
    /// `GET /window/queue`: input events with a queued window request.
    async fn queued_events(&mut self) -> Result<Vec<String>, CoreError>;
    /// `GET /settings?include_default_model=true`.
    async fn settings(&mut self) -> Result<Value, CoreError>;
    /// `POST /inputs/<message>/retire`.
    async fn retire(&mut self, message: &str, body: &Value) -> Result<Value, CoreError>;
    /// Whether the held input can be closed with a notice (nothing is written).
    async fn closable(&mut self, message: &str) -> Result<bool, CoreError>;
    /// Fence a pending input before emitting its expiry notice.
    async fn expire(&mut self, _message: &str, _cutoff_ms: i64) -> StoreResult<bool> {
        Ok(false)
    }
    fn recovery_source(&mut self, _message: &str) {}
    fn switch_pending(&self) -> bool {
        false
    }
    fn save_switch_plan(&mut self, _plan: &Value) {}
    async fn stored_switch_plan(&self) -> Option<Value> {
        None
    }
    /// The model switch tool's settings history.
    async fn switch_history(&mut self) -> Vec<Value>;
    /// Run the model switch tool.
    async fn switch_model(&mut self, args: &[String]);
}

/// The production effects of one Core-owned binding.
pub struct StoreEffects<'a> {
    binding: &'a Binding<'a>,
    core: &'a apply_core::CoreEffects<'a>,
    source: Option<MessageId>,
    plan: Option<Value>,
    pending: bool,
}

impl<'a> StoreEffects<'a> {
    pub fn new(binding: &'a Binding<'a>, core: &'a apply_core::CoreEffects<'a>) -> Self {
        Self {
            binding,
            core,
            source: None,
            plan: None,
            pending: false,
        }
    }

    async fn switch_call(
        &mut self,
        name: &'static str,
        arguments: Value,
        timeout_seconds: u64,
    ) -> Option<Value> {
        let binding = self.binding;
        let source = self.source.as_ref()?;
        let result = host_tools::request(
            binding.store,
            &binding.owner,
            &binding.conversation,
            &binding.scope.binding_id,
            source,
            CallSource::ModelRecovery,
            &host_tools::Operation {
                capability: host_tools::MODEL_SWITCH,
                name,
                arguments,
                timeout_seconds,
            },
        )
        .await;
        match result {
            Ok(Some(value)) => value.ok(),
            Ok(None) | Err(_) => {
                self.pending = true;
                None
            }
        }
    }
}

fn store_error(error: RuntimeStoreError) -> CoreError {
    CoreError::status(match error {
        RuntimeStoreError::NotFound => 404,
        RuntimeStoreError::Unauthorized => 401,
        RuntimeStoreError::InvalidInput => 400,
        RuntimeStoreError::Conflict | RuntimeStoreError::Fenced => 409,
        _ => 503,
    })
}

fn message_id(message: &str) -> Result<MessageId, CoreError> {
    Uuid::parse_str(message)
        .ok()
        .filter(|id| !id.is_nil())
        .map(MessageId)
        .ok_or(CoreError::status(400))
}

impl Effects for StoreEffects<'_> {
    async fn expire(&mut self, message: &str, cutoff_ms: i64) -> StoreResult<bool> {
        let binding = self.binding;
        if !binding
            .core_sends()
            .await
            .map_err(|_| RuntimeStoreError::Unavailable)?
        {
            return Err(RuntimeStoreError::Fenced);
        }
        // The expiry is a write already: record the current holds with it.
        self.core
            .sync_native_holds(binding, &mut None, crate::deploy_drain::now_ms())
            .await?;
        let id = Uuid::parse_str(message).map_err(|_| RuntimeStoreError::InvalidInput)?;
        binding
            .store
            .expire_whatsapp_attempt(
                binding.credential,
                &binding.conversation,
                &MessageId(id),
                cutoff_ms,
            )
            .await
    }

    fn release_interruptions(&self) -> bool {
        self.core.releases.is_some()
    }

    async fn release_recorded(&mut self, run: &str) -> bool {
        self.core
            .releases
            .zip(Uuid::parse_str(run).ok())
            .is_some_and(|(records, id)| {
                records
                    .recorded(&self.binding.conversation, &RunId(id))
                    .is_some()
            })
    }

    async fn hold(&mut self, message: &str) -> Result<Option<Option<String>>, CoreError> {
        let id = message_id(message)?;
        let page = self
            .binding
            .store
            .held_owner_input_for_browser(self.binding.credential, &self.binding.conversation, &id)
            .await
            .map_err(store_error)?;
        if page.next_after_sequence.is_some() || page.held.iter().any(|h| h.message_id != id) {
            return Err(CoreError::status(503));
        }
        Ok(page
            .held
            .first()
            .map(|hold| Some(hold.boundary_run_id.to_string())))
    }

    async fn queued_events(&mut self) -> Result<Vec<String>, CoreError> {
        let controller = self.core.window.ok_or(CoreError::status(404))?;
        let queue = controller
            .queue_status(self.binding.credential, &self.binding.conversation)
            .await
            .map_err(store_error)?;
        Ok(queue
            .entries
            .into_iter()
            .map(|entry| entry.input_event_id.to_string())
            .collect())
    }

    async fn settings(&mut self) -> Result<Value, CoreError> {
        let binding = self.binding;
        let mut settings = binding
            .store
            .conversation_settings(binding.credential, &binding.owner, &binding.conversation)
            .await
            .map_err(|error| {
                CoreError::status(match error {
                    ResourceError::Unauthorized => 401,
                    ResourceError::NotFound => 404,
                    ResourceError::Invalid => 400,
                    ResourceError::Conflict(_) => 409,
                    ResourceError::Unavailable => 503,
                })
            })?;
        if settings.provider == ConversationProvider::Codex {
            settings.default_model = Some(orkestr_v2_store_sqlite::codex_default_model());
        }
        settings.goal_footer = None;
        serde_json::to_value(settings).map_err(|_| CoreError::status(503))
    }

    async fn retire(&mut self, message: &str, body: &Value) -> Result<Value, CoreError> {
        let request = OwnerInputRetirementRequest {
            request_key: body["request_key"].as_str().unwrap_or_default().to_owned(),
            reason: body["reason"].as_str().unwrap_or_default().to_owned(),
        };
        let receipt = apply_core::retire(self.core, self.binding, message, &request)
            .await
            .map_err(store_error)?;
        serde_json::to_value(receipt).map_err(|_| CoreError::status(503))
    }

    async fn closable(&mut self, message: &str) -> Result<bool, CoreError> {
        let id = message_id(message)?;
        self.binding
            .store
            .cut_input_closable(self.binding.credential, &self.binding.conversation, &id)
            .await
            .map_err(store_error)
    }

    fn recovery_source(&mut self, message: &str) {
        self.source = message_id(message).ok();
    }

    fn switch_pending(&self) -> bool {
        self.pending
    }

    fn save_switch_plan(&mut self, plan: &Value) {
        self.plan = Some(plan.clone());
    }

    async fn stored_switch_plan(&self) -> Option<Value> {
        let binding = self.binding;
        binding
            .store
            .model_recovery_plan(&binding.owner, &binding.conversation, self.source.as_ref()?)
            .await
            .ok()
            .flatten()
    }

    async fn switch_history(&mut self) -> Vec<Value> {
        self.switch_call("history", serde_json::json!({}), 45)
            .await
            .and_then(|mut value| {
                value
                    .get_mut("records")
                    .and_then(|items| items.as_array_mut())
                    .map(std::mem::take)
            })
            .unwrap_or_default()
    }

    async fn switch_model(&mut self, args: &[String]) {
        self.switch_call(
            "run",
            serde_json::json!({"args":args,"recovery_plan": self.plan}),
            45,
        )
        .await;
    }
}
