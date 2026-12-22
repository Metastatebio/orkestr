//! The refusal and continuation exports, and silent settlement.
//!
//! Port of `Ledger.refuse`, `Ledger.continue_notice`, `Ledger.finish_silently`
//! with `Ledger._settle`, `layer_identity.attach_scope` and
//! `model_identity.run_identity`. Texts come from [`super::super::notices`].

use super::state::{object, InputState};
use super::{canonical_uuid, field, int, text, token, truthy, CoreView, Pass};
use crate::whatsapp::egress::adapter_exports::{scrub, Audience};
use crate::whatsapp::egress::identity::{uuid5, NOTICE};
use crate::whatsapp::egress::notices::{
    self, language_for, refusal_code, technical_audience, Continuation, Lang, NoticeOverride,
    Refusal, SetupExhausted, Template, Value as Fmt,
};
use serde_json::{json, Value};
use uuid::Uuid;

/// One export row the adapter would write.
#[derive(Clone, Debug, PartialEq)]
pub struct NoticeExport {
    pub export_id: Uuid,
    pub input_id: String,
    /// `final` (refusal notice) or `progress` (continuation notice).
    pub kind: &'static str,
    pub source_key: String,
    /// The exported message, scrubbed and scoped.
    pub message: Value,
}

/// The `notice` argument of `Ledger.refuse`.
#[derive(Clone, Debug, Default)]
pub struct Notice {
    /// A `TEMPLATES` key rendered in the chat language, with its values.
    pub template: Option<(Template, Vec<(String, NoticeValue)>)>,
    /// Plain text, localized when it is a known English notice.
    pub text: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
}

#[derive(Clone, Debug)]
pub enum NoticeValue {
    Str(String),
    Int(i64),
}

impl Notice {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: Some(text.into()),
            ..Self::default()
        }
    }

    pub fn template(template: Template) -> Self {
        Self {
            template: Some((template, Vec::new())),
            ..Self::default()
        }
    }
}

/// How `Ledger.refuse` alerts.
#[derive(Clone, Debug, Default)]
pub struct Refuse {
    pub alert: bool,
    pub notice: Option<Notice>,
    /// Claim the model's per-chat alert cooldown instead of `alert`.
    pub alert_model: Option<String>,
}

/// `notices.language_for` of the input.
pub fn language<C>(pass: &Pass<'_, C>, data: &InputState) -> Lang {
    language_for(
        data.text.as_deref(),
        data.origin.is_none(),
        &pass.binding.recent,
    )
}

impl<C: CoreView> Pass<'_, C> {
    /// `Ledger.refuse`: close the input with one notice exported as its
    /// final. Returns the message, or None when the input already completed.
    pub async fn refuse(
        &mut self,
        data: &mut InputState,
        reason: &str,
        how: Refuse,
    ) -> Option<Value> {
        let reason = refusal_code(reason);
        if data.phase == "completed" {
            return None;
        }
        let lang = language(self, data);
        let technical = technical_audience(data.timer(), data.role(), self.binding.owner_only);
        let exhausted = data
            .setup_retries_exhausted
            .as_ref()
            .filter(|v| v.is_object())
            .map(|v| SetupExhausted {
                minutes: int(field(Some(v), "minutes")).unwrap_or(0),
                attempts: int(field(Some(v), "attempts")).unwrap_or(0),
            });
        let label = data
            .timer
            .as_ref()
            .and_then(|t| t.get("label"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let values: Vec<(String, NoticeValue)> = how
            .notice
            .as_ref()
            .and_then(|n| n.template.as_ref())
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        let formatted: Vec<(&str, Fmt<'_>)> = values
            .iter()
            .map(|(name, value)| {
                (
                    name.as_str(),
                    match value {
                        NoticeValue::Str(s) => Fmt::Str(s),
                        NoticeValue::Int(i) => Fmt::Int(*i),
                    },
                )
            })
            .collect();
        let notice = how
            .notice
            .as_ref()
            .and_then(|n| match (&n.template, &n.text) {
                (Some((template, _)), _) => Some(NoticeOverride::Template(*template, &formatted)),
                (None, Some(text)) => Some(NoticeOverride::Text(text)),
                (None, None) => None,
            });
        let capacity = text(data.deep_failure_cause.as_ref(), "cause") == Some("model_capacity");
        let input = Refusal {
            reason: &reason,
            timer: data.timer(),
            post: truthy(data.post.as_ref()),
            digest: truthy(data.digest.as_ref()),
            timer_label: label.as_deref(),
            retry_withheld: data
                .retry_withheld
                .as_deref()
                .is_some_and(|w| !w.is_empty()),
            continued: data.continued(),
            steered: data.steered_ids().len(),
            carried: data.carried_ids().len(),
            setup_retries_exhausted: exhausted,
            technical,
            model_capacity: capacity,
            notice,
        };
        let body = notices::refusal_text(&input, lang);
        let mut message = object([
            (
                "id",
                json!(uuid5(NOTICE, &data.remote_id).hyphenated().to_string()),
            ),
            ("role", json!("assistant")),
            ("state", json!("completed")),
            ("phase", json!("final_answer")),
            ("kind", json!("notice")),
            ("source", json!("rust-v2-adapter")),
            ("parentMessageId", json!(data.remote_id)),
            ("refusal", json!(reason)),
            ("text", json!(body)),
        ]);
        if let Some(notice) = &how.notice {
            for (key, value) in [("provider", &notice.provider), ("model", &notice.model)] {
                if let Some(value) = value {
                    message[key] = json!(value);
                }
            }
        }
        data.notice_language = Some(lang.as_str().to_owned());
        data.blocked = None;
        let mut alert = how.alert;
        if let Some(model) = &how.alert_model {
            alert = self.core.claim_model_alert(model, self.now).await;
        }
        if alert {
            data.stalled = Some(json!({
                "at": self.now, "phase": data.phase, "since": data.arrived(self.now), "failed": reason,
            }));
        }
        data.refused = Some(json!({"reason": reason, "phase": data.phase, "atMs": self.now_ms()}));
        data.phase = "completed".into();
        self.save(data);
        let export = self.export(data, "final", format!("final:{}", data.remote_id), message);
        Some(export)
    }

    /// `Ledger.continue_notice`: the re-queued input tells the owner, with
    /// the identity of the stopped run. `carried` rows fold into the input.
    pub async fn continue_notice(
        &mut self,
        data: &mut InputState,
        kind: Continuation<'_>,
        identity: Option<Value>,
        carried: Vec<InputState>,
    ) -> Value {
        if !carried.is_empty() {
            let mut folded = Vec::new();
            let run = field(carried[0].held_carry_of.as_ref(), "run_id").cloned();
            for row in carried {
                let Some(mut current) = self.core.row(&row.remote_id).await else {
                    continue;
                };
                current.phase = "completed".into();
                current.absorbed_into = Some(data.remote_id.clone());
                current.held_carry_of = row.held_carry_of.clone();
                folded.push(current.remote_id.clone());
                self.core.save_row(current).await;
            }
            if !folded.is_empty() {
                data.held_carry = Some(json!({"run_id": run, "inputs": folded}));
            }
        }
        self.save(data);
        let lang = language(self, data);
        let mut message = object([
            (
                "id",
                json!(uuid5(NOTICE, &format!("continued:{}", data.remote_id))
                    .hyphenated()
                    .to_string()),
            ),
            ("role", json!("assistant")),
            ("state", json!("completed")),
            ("phase", json!("commentary")),
            ("kind", json!("progress")),
            ("source", json!("rust-v2-adapter")),
            ("parentMessageId", json!(data.remote_id)),
            ("text", json!(notices::continuation_text(kind, lang))),
        ]);
        if let Some(Value::Object(identity)) = identity {
            for (key, value) in identity {
                if IDENTITY_FIELDS.contains(&key.as_str()) && truthy(Some(&value)) {
                    message[key.as_str()] = value;
                }
            }
        }
        let source = format!("continued:{}", data.remote_id);
        self.export(data, "progress", source, message)
    }

    /// `Ledger._export`: scope, scrub and record the message.
    fn export(
        &mut self,
        data: &InputState,
        kind: &'static str,
        source_key: String,
        mut message: Value,
    ) -> Value {
        attach_scope(&mut message, data);
        if let Some(text) = message["text"].as_str() {
            let scrubbed = scrub(
                text,
                Audience {
                    scrub_paths: self.binding.scrub_paths,
                },
            );
            message["text"] = json!(scrubbed);
        }
        let export_id = message["id"]
            .as_str()
            .and_then(|id| Uuid::parse_str(id).ok())
            .unwrap_or_default();
        if !self.exports.iter().any(|e| e.export_id == export_id) {
            self.exports.push(NoticeExport {
                export_id,
                input_id: data.remote_id.clone(),
                kind,
                source_key,
                message: message.clone(),
            });
        }
        message
    }

    /// `Ledger.finish_silently`: the input closes with no export.
    pub async fn finish_silently(&mut self, data: &mut InputState, outcome: &str) {
        data.phase = "completed".into();
        self.settle(data, outcome).await;
        self.save(data);
    }

    /// `Ledger._settle`: prune the texts and settle the inputs folded into it.
    pub(crate) async fn settle(&mut self, data: &mut InputState, outcome: &str) {
        data.text = None;
        data.intake_text = None;
        if let Some(Value::Object(digest)) = &mut data.digest {
            digest.remove("text");
        }
        data.settled = Some(json!({"outcome": outcome, "atMs": self.now_ms()}));
        let mut folded = data.steered_ids();
        folded.extend(data.grouped_ids());
        folded.extend(data.carried_ids());
        for remote_id in folded {
            if let Some(mut row) = self.core.row(&remote_id).await {
                if row.settled.is_none() {
                    Box::pin(self.settle(&mut row, outcome)).await;
                    self.core.save_row(row).await;
                }
            }
        }
    }
}

/// `layer_identity.IDENTITY_FIELDS`.
const IDENTITY_FIELDS: [&str; 7] = [
    "provider",
    "model",
    "layer",
    "runId",
    "identitySource",
    "observedReasoningEffort",
    "sourceInputId",
];

/// `layer_identity.attach_scope`.
fn attach_scope(message: &mut Value, data: &InputState) {
    if truthy(message.get("sourceInputId")) || truthy(data.post.as_ref()) {
        return;
    }
    let original = text(data.first_response_for.as_ref(), "input_id")
        .filter(|id| !id.is_empty())
        .unwrap_or(&data.remote_id);
    if canonical_uuid(original) {
        message["sourceInputId"] = json!(original);
    }
}

/// `model_identity.run_identity`: the stopped run's own model evidence.
pub fn run_identity(status: Option<&Value>) -> Value {
    let Some(run) = text(status, "run_id") else {
        return json!({});
    };
    if !canonical_uuid(run) {
        return json!({});
    }
    let models = field(status, "models").filter(|m| m.is_object());
    let provider = token(field(models, "provider"));
    let mut model = token(field(models, "actual_model")).or(token(field(models, "resolved_model")));
    if text(field(status, "failure"), "class") == Some("policy") {
        model = token(field(models, "refused_model")).or(token(field(models, "resolved_model")));
    }
    let mut result = object([
        ("model", json!(model.unwrap_or("unreported"))),
        ("identitySource", json!("run")),
        ("runId", json!(run)),
        ("layer", json!("deep")),
    ]);
    let effort = text(models, "actual_reasoning_effort");
    if let Some(effort) =
        effort.filter(|e| ["low", "medium", "high", "xhigh", "max", "ultra"].contains(e))
    {
        result["observedReasoningEffort"] = json!(effort);
    }
    if let Some(provider) = provider {
        result["provider"] = json!(provider);
    }
    result
}
