//! The Core reads a binding's egress observers make, in process.
//!
//! Each method answers what the adapter worker reads over HTTP from the
//! conversation routes, as the same JSON document the route
//! serves. Observers keep the adapter's checks on those documents, so the
//! production view ([`super::store_view::StoreView`]) and a scripted replay
//! ([`super::replay::ReplayView`]) are interchangeable.

use orkestr_v2_store_sqlite::whatsapp_egress::RecoveryEvidence;
use serde_json::Value;
use std::future::Future;

/// A refused or failed read, as the adapter's `ClientError` sees it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ViewError {
    /// HTTP status the route would answer; `None` for a transport failure.
    pub status: Option<u16>,
    pub code: String,
}

impl ViewError {
    pub fn status(status: u16, code: &str) -> Self {
        Self {
            status: Some(status),
            code: code.to_owned(),
        }
    }

    pub fn unavailable(code: &str) -> Self {
        Self {
            status: None,
            code: code.to_owned(),
        }
    }

    pub fn not_found() -> Self {
        Self::status(404, "not_found")
    }
}

pub type ViewResult<T> = Result<T, ViewError>;

/// The goal footer inputs a final reads (`/settings?include_goal_footer=true`
/// and the goals summary behind `goals_footer.FooterCache`).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct GoalFooter {
    /// The conversation's override of the binding's goal footer setting.
    pub override_setting: Option<bool>,
    /// The composed footer line, before the export scrub; `None` when empty
    /// or unavailable.
    pub line: Option<String>,
}

/// In-process Core reads for one conversation. Every document has the shape
/// the matching route serves.
pub trait CoreView: Sync {
    /// `GET /execution?run_id=` (Deep) or `/fast/execution?run_id=`;
    /// `Ok(None)` where the route answers 404.
    fn execution(
        &self,
        run_id: &str,
        fast: bool,
    ) -> impl Future<Output = ViewResult<Option<Value>>> + Send;

    /// The conversation's run leases, as the producer's work read saw them.
    fn runs(&self) -> orkestr_v2_store_sqlite::whatsapp_egress::RunLeases {
        Default::default()
    }

    /// The latest messages people wrote in the chat, oldest first.
    fn recent_chat_texts(
        &self,
        _limit: u16,
    ) -> impl Future<Output = ViewResult<Vec<String>>> + Send {
        async { Ok(Vec::new()) }
    }

    /// V1-local inputs with a group reply pinned at admission.
    fn local_inputs(
        &self,
        _after: i64,
        _limit: u16,
    ) -> impl Future<Output = ViewResult<Vec<orkestr_v2_store_sqlite::whatsapp_egress::LocalInput>>> + Send
    {
        async { Ok(Vec::new()) }
    }

    /// The host tool results and notes admitted since their start whose
    /// answers this chat may get.
    fn host_results(
        &self,
        _since: orkestr_v2_store_sqlite::whatsapp_egress::AnswersSince,
    ) -> impl Future<Output = ViewResult<Vec<orkestr_v2_store_sqlite::whatsapp_egress::HostResult>>> + Send
    {
        async { Ok(Vec::new()) }
    }

    /// The messages of connected apps admitted since their start, unless this
    /// is not the conversation's only chat.
    fn connected_app_messages(
        &self,
        _since: Option<i64>,
    ) -> impl Future<
        Output = ViewResult<Vec<orkestr_v2_store_sqlite::whatsapp_egress::ConnectedAppMessage>>,
    > + Send {
        async { Ok(Vec::new()) }
    }

    /// Whether the chat may see the text of such a message and its answer.
    fn sees_app_texts(&self) -> impl Future<Output = ViewResult<bool>> + Send {
        async { Ok(false) }
    }

    /// Whether `message` is an input the chat is never shown.
    fn internal_input(&self, _message: &str) -> impl Future<Output = ViewResult<bool>> + Send {
        async { Ok(false) }
    }

    /// The messages that wait for their turn, each with the messages it
    /// repeats, as the sender checks a waiting line; `None` where Core cannot
    /// say.
    fn queued_inputs(&self) -> impl Future<Output = ViewResult<Option<Vec<String>>>> + Send {
        async { Ok(None) }
    }

    /// What still becomes of `message`; `None` where Core cannot say.
    fn answer_state(
        &self,
        _message: &str,
    ) -> impl Future<
        Output = ViewResult<Option<orkestr_v2_store_sqlite::whatsapp_egress::AnswerState>>,
    > + Send {
        async { Ok(None) }
    }

    /// `GET /accepted-results?after_sequence=&limit=`.
    fn accepted_results(
        &self,
        after_sequence: i64,
        limit: u16,
    ) -> impl Future<Output = ViewResult<Value>> + Send;

    /// `GET /payloads/<id>`; a removed payload is `ViewError` 404.
    fn payload(&self, payload_id: &str) -> impl Future<Output = ViewResult<Value>> + Send;

    /// `GET /events?after=&limit=`: complete journal envelopes in order.
    fn events(&self, after: i64, limit: u16)
        -> impl Future<Output = ViewResult<Vec<Value>>> + Send;

    /// `GET /window`; `Ok(None)` where the route answers 204.
    fn window(&self) -> impl Future<Output = ViewResult<Option<Value>>> + Send;

    /// `GET /timer-inputs?after_sequence=&limit=[&include=ledger]`.
    fn timer_inputs(
        &self,
        after_sequence: i64,
        limit: u16,
        include_ledger: bool,
    ) -> impl Future<Output = ViewResult<Value>> + Send;

    /// `POST /timer-outcomes {claim_id, text}`: whether a timer answer is
    /// delivered. Core records the outcome idempotently per claim.
    fn timer_outcome(
        &self,
        claim_id: &str,
        text: &str,
    ) -> impl Future<Output = ViewResult<Value>> + Send;

    /// `GET /thread-ask-inputs?after_sequence=&limit=`.
    fn thread_ask_inputs(
        &self,
        after_sequence: i64,
        limit: u16,
    ) -> impl Future<Output = ViewResult<Value>> + Send;

    /// `GET ` (no cursor: the newest page with `last_sequence`) or
    /// `GET ?after=&limit=`: the conversation snapshot.
    fn snapshot(
        &self,
        after: Option<i64>,
        limit: u16,
    ) -> impl Future<Output = ViewResult<Value>> + Send;

    /// `POST /settings/render {text}` (`ConversationSettings::render_reply`).
    fn render_reply(&self, text: &str) -> impl Future<Output = ViewResult<Value>> + Send;

    /// `POST /ledger/whatsapp-footer {text}`: `{"footer": ...}`.
    fn whatsapp_footer(&self, text: &str) -> impl Future<Output = ViewResult<Value>> + Send;

    /// The goal footer setting override and line.
    fn goal_footer(&self) -> impl Future<Output = ViewResult<GoalFooter>> + Send;

    /// The person's WhatsApp messages Core admitted for this binding after
    /// conversation sequence `after_sequence`: `{"inputs": [{message_id,
    /// event_id, sequence, provider_message_id, author_role, author_label,
    /// participant_id, observed_at_ms, expects_media}]}` in sequence order.
    fn whatsapp_inputs(
        &self,
        after_sequence: i64,
        limit: u16,
    ) -> impl Future<Output = ViewResult<Value>> + Send;

    /// Durable attempts of an admitted WhatsApp input. Scripted views can
    /// provide their complete input in the observation instead.
    fn whatsapp_recovery(
        &self,
        _input: &str,
    ) -> impl Future<Output = ViewResult<Option<RecoveryEvidence>>> + Send {
        std::future::ready(Ok(None))
    }
}

/// `model_identity.token`.
fn token(value: Option<&Value>) -> Option<&str> {
    let value = value?.as_str()?;
    let valid = (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'));
    valid.then_some(value)
}

fn valid_run(run_id: &str) -> bool {
    uuid::Uuid::parse_str(run_id)
        .is_ok_and(|id| !id.is_nil() && id.hyphenated().to_string() == run_id)
}

/// `model_identity.observed_identity` over an execution document already
/// read (or read here when `status` is `None`). Returns the export identity
/// fields the adapter adds to a reply (`model`, `provider`,
/// `identitySource`, `runId`, `layer`, `observedReasoningEffort`).
pub async fn observed_identity<V: CoreView>(
    view: &V,
    run_id: Option<&str>,
    status: Option<&Value>,
    fast: bool,
) -> serde_json::Map<String, Value> {
    let read = match (run_id, status) {
        (Some(run), None) if valid_run(run) => view.execution(run, fast).await.ok().flatten(),
        _ => None,
    };
    let status = match run_id {
        Some(run) if valid_run(run) => status
            .or(read.as_ref())
            .filter(|s| s.get("run_id").and_then(Value::as_str) == Some(run)),
        _ => None,
    };
    identity_of(run_id, status, fast)
}

/// The pure part of [`observed_identity`].
pub fn identity_of(
    run_id: Option<&str>,
    status: Option<&Value>,
    fast: bool,
) -> serde_json::Map<String, Value> {
    let empty = serde_json::Map::new();
    let models = status
        .and_then(|s| s.get("models"))
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let provider = token(models.get("provider"));
    let mut model = token(models.get("actual_model")).or(token(models.get("resolved_model")));
    let policy = status
        .and_then(|s| s.get("failure"))
        .and_then(|f| f.get("class"))
        .and_then(Value::as_str)
        == Some("policy");
    if policy {
        model = token(models.get("refused_model")).or(token(models.get("resolved_model")));
    }
    let mut result = serde_json::Map::new();
    result.insert("model".into(), model.unwrap_or("unreported").into());
    if let (Some(status), Some(run)) = (status, run_id) {
        if status.get("run_id").and_then(Value::as_str) == Some(run) {
            result.insert("identitySource".into(), "run".into());
            result.insert("runId".into(), run.into());
            result.insert("layer".into(), if fast { "fast" } else { "deep" }.into());
            if let Some(effort) = models
                .get("actual_reasoning_effort")
                .and_then(Value::as_str)
                .filter(|e| matches!(*e, "low" | "medium" | "high" | "xhigh" | "max" | "ultra"))
            {
                result.insert("observedReasoningEffort".into(), effort.into());
            }
        }
    }
    if let Some(provider) = provider {
        result.insert("provider".into(), provider.into());
    }
    result
}

/// `RustClient.matching_run_ids`: run IDs of `provider_observed` events
/// (schema 5 or 8) whose source tuple is this intake's message and event.
pub fn matching_run_ids(events: &[Value], message_id: &str, event_id: &str) -> Vec<String> {
    let mut runs: Vec<String> = events
        .iter()
        .filter(|event| {
            event.get("source_message_id").and_then(Value::as_str) == Some(message_id)
                && event.get("source_event_id").and_then(Value::as_str) == Some(event_id)
        })
        .filter_map(|event| {
            let payload = event.get("payload_ref_or_safe_payload")?;
            let schema = event.get("schema_version").and_then(Value::as_i64);
            (payload.get("kind").and_then(Value::as_str) == Some("provider_observed")
                && matches!(schema, Some(5 | 8)))
            .then(|| {
                payload
                    .get("run_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .flatten()
        })
        .collect();
    runs.sort();
    runs.dedup();
    runs
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn identity_follows_model_identity() {
        let run = "6f1b0d2e-1c3a-4b5d-8e6f-7a8b9c0d1e2f";
        let status = json!({"run_id": run, "models": {"provider": "codex",
            "resolved_model": "gpt-6", "actual_reasoning_effort": "high"}});
        let identity = identity_of(Some(run), Some(&status), false);
        assert_eq!(
            Value::Object(identity),
            json!({"model": "gpt-6", "provider": "codex", "identitySource": "run",
                   "runId": run, "layer": "deep", "observedReasoningEffort": "high"})
        );
        assert_eq!(
            Value::Object(identity_of(None, None, false)),
            json!({"model": "unreported"})
        );
    }

    #[test]
    fn runs_match_only_the_exact_source_tuple() {
        let event = |message: &str, schema: i64, run: &str| {
            json!({"source_message_id": message, "source_event_id": "e",
                   "schema_version": schema,
                   "payload_ref_or_safe_payload": {"kind": "provider_observed", "run_id": run}})
        };
        let events = [
            event("m", 8, "b"),
            event("m", 5, "a"),
            event("m", 7, "c"),
            event("x", 8, "d"),
            event("m", 8, "a"),
        ];
        assert_eq!(matching_run_ids(&events, "m", "e"), vec!["a", "b"]);
    }
}
