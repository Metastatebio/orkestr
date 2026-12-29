//! The production [`CoreView`]: the store reads behind each route, without
//! HTTP.
//!
//! Every method calls the store function its route handler calls with the
//! owner's credential and serializes the same document. Live run controls
//! (the execution route's `controls`) are not part of any observer input and
//! are left out.

use super::super::runtime::connected_apps::AppAudience;
use super::view::{CoreView, GoalFooter, ViewError, ViewResult};
use orkestr_v2_application::{runtime::RuntimeStoreError, IntakeStore, StoreError};
use orkestr_v2_contracts::{ConversationId, OwnerId, PayloadId, RenderReplyResponse, RunId};
use orkestr_v2_store_sqlite::{timers::access::HistoryError, whatsapp_egress::RunLeases, Store};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

/// Core reads for one owner conversation through its owner credential.
pub struct StoreView<'a> {
    pub store: &'a Store,
    pub credential: &'a str,
    pub owner: OwnerId,
    pub conversation: ConversationId,
    /// The WhatsApp binding whose admitted inputs [`CoreView::whatsapp_inputs`] lists.
    pub binding_id: Option<String>,
    /// Who is in the binding's chat now; without it a connected app's text
    /// stays out of the chat.
    pub apps: Option<AppAudience<'a>>,
    /// From the work read that woke this pass.
    pub runs: RunLeases,
}

fn json(value: impl Serialize) -> ViewResult<Value> {
    serde_json::to_value(value).map_err(|_| ViewError::unavailable("invalid_projection"))
}

fn runtime(error: RuntimeStoreError) -> ViewError {
    match error {
        RuntimeStoreError::NotFound => ViewError::not_found(),
        RuntimeStoreError::Unauthorized => ViewError::status(401, "unauthorized"),
        RuntimeStoreError::InvalidInput => ViewError::status(400, "invalid_query"),
        RuntimeStoreError::Conflict => ViewError::status(409, "conflict"),
        _ => ViewError::status(503, "store_unavailable"),
    }
}

fn http(error: crate::Error) -> ViewError {
    ViewError::status(error.0.as_u16(), error.1)
}

fn history(error: HistoryError) -> ViewError {
    match error {
        HistoryError::NotFound => ViewError::status(404, "timer_not_found"),
        HistoryError::Unauthorized => ViewError::status(401, "unauthorized"),
        HistoryError::Invalid | HistoryError::UnknownMailbox => {
            ViewError::status(400, "invalid_timer")
        }
        HistoryError::Conflict => ViewError::status(409, "timer_conflict"),
        HistoryError::Archived => ViewError::status(409, "conversation_archived"),
        HistoryError::Unavailable => ViewError::status(503, "timer_unavailable"),
    }
}

fn intake(error: StoreError) -> ViewError {
    match error {
        StoreError::Invalid => ViewError::status(409, "resync_required"),
        _ => ViewError::status(503, "store_unavailable"),
    }
}

impl CoreView for StoreView<'_> {
    fn runs(&self) -> RunLeases {
        self.runs
    }

    async fn recent_chat_texts(&self, limit: u16) -> ViewResult<Vec<String>> {
        self.store
            .whatsapp_recent_chat_texts(
                &self.owner.to_string(),
                &self.conversation.to_string(),
                limit,
            )
            .await
            .map_err(runtime)
    }

    async fn local_inputs(
        &self,
        after: i64,
        limit: u16,
    ) -> ViewResult<Vec<orkestr_v2_store_sqlite::whatsapp_egress::LocalInput>> {
        let Some(binding) = self.binding_id.as_deref() else {
            return Ok(Vec::new());
        };
        self.store
            .whatsapp_local_inputs(&self.owner, &self.conversation, binding, after, limit)
            .await
            .map_err(runtime)
    }

    async fn host_results(
        &self,
        since: orkestr_v2_store_sqlite::whatsapp_egress::AnswersSince,
    ) -> ViewResult<Vec<orkestr_v2_store_sqlite::whatsapp_egress::HostResult>> {
        let Some(binding) = self.binding_id.as_deref() else {
            return Ok(Vec::new());
        };
        self.store
            .whatsapp_host_results(
                &self.owner.to_string(),
                &self.conversation.to_string(),
                binding,
                since,
            )
            .await
            .map_err(runtime)
    }

    async fn connected_app_messages(
        &self,
        since: Option<i64>,
    ) -> ViewResult<Vec<orkestr_v2_store_sqlite::whatsapp_egress::ConnectedAppMessage>> {
        let Some(binding) = self.binding_id.as_deref() else {
            return Ok(Vec::new());
        };
        let (owner, conversation) = (self.owner.to_string(), self.conversation.to_string());
        self.store
            .whatsapp_connected_app_messages(&owner, &conversation, binding, since)
            .await
            .map_err(runtime)
    }

    async fn sees_app_texts(&self) -> ViewResult<bool> {
        match &self.apps {
            Some(apps) => apps.sees_text(self.store, &self.conversation).await,
            None => Ok(false),
        }
    }

    async fn internal_input(&self, message: &str) -> ViewResult<bool> {
        self.store
            .whatsapp_internal_input(
                &self.owner.to_string(),
                &self.conversation.to_string(),
                message,
            )
            .await
            .map_err(runtime)
    }

    async fn queued_inputs(&self) -> ViewResult<Option<Vec<String>>> {
        self.store
            .whatsapp_status_state(&self.owner.to_string(), &self.conversation.to_string())
            .await
            .map(|state| Some(state.waiting))
            .map_err(runtime)
    }

    async fn answer_state(
        &self,
        message: &str,
    ) -> ViewResult<Option<orkestr_v2_store_sqlite::whatsapp_egress::AnswerState>> {
        self.store
            .whatsapp_answer_state(
                &self.owner.to_string(),
                &self.conversation.to_string(),
                message,
            )
            .await
            .map(Some)
            .map_err(runtime)
    }

    async fn whatsapp_recovery(
        &self,
        input: &str,
    ) -> ViewResult<Option<orkestr_v2_store_sqlite::whatsapp_egress::RecoveryEvidence>> {
        let Some(binding) = self.binding_id.as_deref() else {
            return Ok(None);
        };
        self.store
            .whatsapp_recovery_evidence(
                self.credential,
                (&self.owner.to_string(), &self.conversation.to_string()),
                binding,
                input,
            )
            .await
            .map(Some)
            .map_err(runtime)
    }

    async fn whatsapp_inputs(&self, after_sequence: i64, limit: u16) -> ViewResult<Value> {
        let Some(binding) = self.binding_id.as_deref() else {
            return Ok(serde_json::json!({ "inputs": [] }));
        };
        let owner = self.owner.to_string();
        let conversation = self.conversation.to_string();
        let inputs = self
            .store
            .whatsapp_ingress_inputs(
                self.credential,
                (&owner, &conversation),
                binding,
                after_sequence,
                limit,
            )
            .await
            .map_err(runtime)?;
        let inputs: Vec<Value> = inputs
            .into_iter()
            .map(|input| {
                serde_json::json!({
                    "message_id": input.message_id,
                    "event_id": input.event_id,
                    "sequence": input.sequence,
                    "provider_message_id": input.provider_message_id,
                    "author_role": input.author_role,
                    "author_label": input.author_label,
                    "participant_id": input.participant_id,
                    "observed_at_ms": input.observed_at_ms,
                    "expects_media": input.expects_media,
                })
            })
            .collect();
        Ok(serde_json::json!({ "inputs": inputs }))
    }

    async fn execution(&self, run_id: &str, fast: bool) -> ViewResult<Option<Value>> {
        let run = Uuid::parse_str(run_id)
            .ok()
            .filter(|id| !id.is_nil())
            .map(RunId)
            .ok_or(ViewError::status(400, "invalid_query"))?;
        let status = self
            .store
            .execution_run_history_authenticated(
                self.credential,
                &self.owner,
                &self.conversation,
                &run,
                fast,
            )
            .await
            .map_err(|error| match error {
                RuntimeStoreError::NotFound => ViewError::not_found(),
                other => runtime(other),
            })?;
        match status {
            None => Ok(None),
            Some(status)
                if status.conversation_id == self.conversation
                    && status.is_valid()
                    && status.run_id.as_ref() == Some(&run) =>
            {
                json(status).map(Some)
            }
            Some(_) => Err(ViewError::status(503, "invalid_projection")),
        }
    }

    async fn accepted_results(&self, after_sequence: i64, limit: u16) -> ViewResult<Value> {
        if after_sequence < 0 || !(1..=50).contains(&limit) {
            return Err(ViewError::status(400, "invalid_query"));
        }
        let result = self
            .store
            .accepted_results_authenticated(
                self.credential,
                &self.conversation,
                after_sequence,
                limit,
            )
            .await
            .map_err(runtime)?;
        if result.conversation_id != self.conversation
            || !result.is_valid()
            || result
                .results
                .first()
                .is_some_and(|row| row.acceptance_sequence <= after_sequence)
        {
            return Err(ViewError::status(503, "invalid_projection"));
        }
        json(result)
    }

    async fn payload(&self, payload_id: &str) -> ViewResult<Value> {
        let id = Uuid::parse_str(payload_id)
            .ok()
            .map(PayloadId)
            .ok_or(ViewError::status(400, "invalid_id"))?;
        let payload = self
            .store
            .provider_payload(&self.owner, &self.conversation, &id)
            .await
            .map_err(|error| match error {
                RuntimeStoreError::NotFound | RuntimeStoreError::Unauthorized => {
                    ViewError::not_found()
                }
                _ => ViewError::status(503, "store_unavailable"),
            })?;
        if payload.conversation_id != self.conversation || payload.payload_id != id {
            return Err(ViewError::status(503, "invalid_projection"));
        }
        json(payload)
    }

    async fn events(&self, after: i64, limit: u16) -> ViewResult<Vec<Value>> {
        let limit = limit.clamp(1, 100);
        let events = IntakeStore::events(
            self.store,
            &self.owner,
            &self.conversation,
            after,
            u32::from(limit),
        )
        .await
        .map_err(intake)?;
        events.iter().map(json).collect()
    }

    async fn window(&self) -> ViewResult<Option<Value>> {
        let status = self
            .store
            .execution_window_status_authenticated(self.credential, &self.conversation)
            .await
            .map_err(runtime)?;
        status.map(json).transpose()
    }

    async fn timer_inputs(
        &self,
        after_sequence: i64,
        limit: u16,
        include_ledger: bool,
    ) -> ViewResult<Value> {
        let document = crate::timer_http::timer_inputs_document(
            self.store,
            (self.credential, &self.owner),
            self.conversation.clone(),
            (after_sequence, limit),
            include_ledger,
        )
        .await
        .map_err(http)?;
        json(document)
    }

    async fn timer_outcome(&self, claim_id: &str, text: &str) -> ViewResult<Value> {
        let claim =
            Uuid::parse_str(claim_id).map_err(|_| ViewError::status(400, "invalid_timer"))?;
        let recorded = self
            .store
            .record_timer_outcome(
                self.credential,
                &self.owner,
                &self.conversation,
                claim,
                text,
            )
            .await
            .map_err(history)?;
        Ok(serde_json::json!({
            "outcome": recorded.kind.text(),
            "deliver": recorded.kind.deliver(),
            "summary": recorded.summary,
            "replay": recorded.replay,
        }))
    }

    async fn thread_ask_inputs(&self, after_sequence: i64, limit: u16) -> ViewResult<Value> {
        let value = self
            .store
            .thread_ask_reply_inputs(
                self.credential,
                &self.owner,
                &self.conversation,
                after_sequence,
                limit,
            )
            .await
            .map_err(|_| ViewError::status(503, "thread_ask_unavailable"))?;
        json(value)
    }

    async fn snapshot(&self, after: Option<i64>, limit: u16) -> ViewResult<Value> {
        let snapshot = IntakeStore::snapshot(
            self.store,
            &self.owner,
            &self.conversation,
            after.unwrap_or(0),
            u32::from(limit),
        )
        .await
        .map_err(intake)?;
        json(snapshot)
    }

    async fn render_reply(&self, text: &str) -> ViewResult<Value> {
        let settings = self
            .store
            .conversation_settings(self.credential, &self.owner, &self.conversation)
            .await
            .map_err(|_| ViewError::status(503, "settings_unavailable"))?;
        json(RenderReplyResponse {
            settings_revision: settings.revision,
            reply: settings.render_reply(text),
        })
    }

    async fn whatsapp_footer(&self, text: &str) -> ViewResult<Value> {
        let footer = self
            .store
            .ledger_whatsapp_footer(self.credential, &self.owner, &self.conversation, text)
            .await
            .map_err(|_| ViewError::status(503, "ledger_unavailable"))?;
        Ok(serde_json::json!({ "footer": footer }))
    }

    async fn goal_footer(&self) -> ViewResult<GoalFooter> {
        let settings = self
            .store
            .conversation_settings(self.credential, &self.owner, &self.conversation)
            .await
            .map_err(|_| ViewError::status(503, "settings_unavailable"))?;
        // The goals summary line is composed by the caller's footer snapshot.
        Ok(GoalFooter {
            override_setting: settings.goal_footer,
            line: None,
        })
    }
}
