//! One retry of a Codex chat turn the provider rejected for its model.
//!
//! Port of `model_recovery.handle`, `retry`, `plan_reset` and `finish`. Core
//! owns run evidence and window closure; the decision waits for the window
//! to close, switches the chat's Deep model once through the switch tool,
//! confirms the settings change and continues the input, or closes it with
//! the English model notice.

use super::export::{Notice, Refuse};
use super::observe::{own, reset};
use super::recover::too_old;
use super::state::{object, InputState};
use super::{field, text, truthy, CoreView, Flow, Pass, CLOSE_WAIT_S};
use crate::whatsapp::egress::notices::{model_unavailable_text, technical_audience, Continuation};
use serde_json::{json, Value};
use std::collections::BTreeSet;

const KIND: &str = "model_unavailable";
/// `switch_command.EFFORTS`.
const EFFORTS: [&str; 8] = [
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];

/// `model_recovery.model_name`: a model the switch tool accepts.
fn model_name(value: Option<&str>) -> Option<&str> {
    value.filter(|v| {
        *v != "default"
            && v.chars().count() <= 120
            && v.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
            && v.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
            && !v.to_lowercase().contains("fable")
    })
}

/// Python `a or b` over two JSON values.
fn either<'v>(a: Option<&'v Value>, b: Option<&'v Value>) -> Option<&'v Value> {
    if truthy(a) {
        a
    } else {
        b
    }
}

impl<C: CoreView> Pass<'_, C> {
    /// `model_recovery.handle`: True when the rejection is settled (or
    /// still waiting for the window to close).
    pub(crate) async fn model_recovery(
        &mut self,
        data: &mut InputState,
        deep: Option<&Value>,
        ids: &BTreeSet<String>,
        caught_up: bool,
    ) -> Flow<bool> {
        let Some(deep) = own(deep, ids) else {
            return Ok(false);
        };
        if !matches!(text(Some(deep), "phase"), Some("failed" | "cancelled"))
            || text(field(Some(deep), "failure"), "class") != Some(KIND)
        {
            return Ok(false);
        }
        if !caught_up {
            return Ok(true);
        }
        let models = field(Some(deep), "models");
        let rejected = text(field(Some(deep), "failure"), "requested_model")
            .or_else(|| text(models, "refused_model"))
            .map(str::to_owned);
        let known = [
            rejected.as_deref(),
            text(models, "resolved_model"),
            data.model_recovery_target.as_deref(),
        ]
        .into_iter()
        .find_map(model_name)
        .unwrap_or("unknown")
        .to_owned();
        let window = data.own_window().map(str::to_owned);
        let now = self.now;
        let before = self.since(data, |d| &mut d.model_failure_seen_at);
        let current = match self.own_window_state_now(data).await {
            Ok(state) => state,
            Err(error) if error.code == "window_reconciling" => {
                Some("reconciliation_required".into())
            }
            Err(error) => return Err(error.into()),
        };
        if current.as_deref().is_some_and(|s| s != "closed") && now - before < CLOSE_WAIT_S {
            return Ok(true);
        }
        if text(data.continued.as_ref(), "cause") == Some(KIND) {
            return self.finish(data, &known).await;
        }
        let technical = technical_audience(data.timer(), data.role(), self.binding.owner_only);
        if window.is_none()
            || text(models, "provider") != Some("codex")
            || model_name(rejected.as_deref()).is_none()
            || truthy(field(Some(deep), "progress"))
            || data.has_origin()
            || data.continued()
            || data.readmitted()
            || !technical
            || too_old(data, now)
            || self.core.blocking_export(data).await
        {
            return self.finish(data, &known).await;
        }
        if current.as_deref() != Some("closed") {
            return self.finish(data, &known).await;
        }
        let rejected = rejected.unwrap_or_default();
        self.retry(data, deep, &rejected, window.as_deref().unwrap_or_default())
            .await
    }

    /// `model_recovery.finish`: the English model notice.
    async fn finish(&mut self, data: &mut InputState, model: &str) -> Flow<bool> {
        let how = Refuse {
            alert: false,
            notice: Some(Notice::text(model_unavailable_text(model))),
            alert_model: Some(model.to_owned()),
        };
        self.refuse(data, &format!("{KIND}:{model}"), how).await;
        Ok(true)
    }

    /// `model_recovery.retry`: switch the chat once, confirm, continue.
    async fn retry(
        &mut self,
        data: &mut InputState,
        deep: &Value,
        rejected: &str,
        window: &str,
    ) -> Flow<bool> {
        let mut settings = self.core.settings().await?;
        let run = text(Some(deep), "run_id").unwrap_or_default().to_owned();
        let prior = data.model_recovery_plan.clone().filter(|p| truthy(Some(p)));
        let prior = match prior {
            Some(plan) => Some(plan),
            None => self.core.stored_switch_plan().await,
        };
        let plan = match prior {
            Some(plan) => plan,
            None => {
                let Some(plan) = self.plan_reset(window, &run, rejected, &settings).await else {
                    if self.core.switch_pending() {
                        return Ok(true);
                    }
                    return self.finish(data, rejected).await;
                };
                if !self.core.reserve_model_recovery(window).await {
                    return self.finish(data, rejected).await;
                }
                data.model_recovery_plan = Some(plan.clone());
                self.save(data);
                plan
            }
        };
        let codex = Some(&json!("codex"));
        if field(Some(&plan), "run") != Some(&json!(run))
            || field(Some(&plan), "window") != Some(&json!(window))
            || field(Some(&settings), "provider") != codex
            || field(Some(&settings), "provider_generation") != field(Some(&plan), "generation")
        {
            return self.finish(data, rejected).await;
        }
        if field(Some(&settings), "revision") == field(Some(&plan), "revision")
            && text(Some(&settings), "model") == Some(rejected)
        {
            let args: Vec<String> = field(Some(&plan), "args")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            self.core.save_switch_plan(&plan);
            self.core.switch_model(&args).await;
            if self.core.switch_pending() {
                return Ok(true);
            }
            settings = self.core.settings().await?;
        }
        let target = field(Some(&plan), "target").cloned().unwrap_or(Value::Null);
        let generation = field(Some(&plan), "generation")
            .cloned()
            .unwrap_or(Value::Null);
        let next = field(Some(&plan), "revision")
            .and_then(Value::as_i64)
            .map(|r| json!(r + 1));
        let model = field(Some(&settings), "model");
        if model.unwrap_or(&Value::Null) != field(Some(&plan), "override").unwrap_or(&Value::Null)
            || field(Some(&settings), "provider") != codex
            || field(Some(&settings), "provider_generation") != Some(&generation)
            || field(Some(&settings), "revision") != next.as_ref()
            || either(model, field(Some(&settings), "default_model")) != Some(&target)
        {
            return self.finish(data, rejected).await;
        }
        let text = self.group_carry(data, data.turn_text()).await;
        let text = self.steer_carry(data, text).await;
        let prior = data.intake_message().map(str::to_owned);
        reset(data);
        data.window_refusal = None;
        data.model_recovery_plan = None;
        data.model_failure_seen_at = None;
        data.phase = "queued".into();
        data.queued_at = Some(self.now);
        data.intake_text = Some(text);
        data.continuation_guard = Some(json!({
            "provider": "codex", "provider_generation": generation, "source_run_id": run,
        }));
        data.continued = Some(json!({"cause": KIND, "at": self.now, "previous_message_id": prior}));
        data.model_recovery_target = target.as_str().map(str::to_owned);
        data.model_recovery_revision = field(Some(&settings), "revision").cloned();
        let target = target.as_str().unwrap_or_default().to_owned();
        let kind = Continuation::ModelRecovery {
            rejected,
            target: &target,
        };
        self.continue_notice(data, kind, None, Vec::new()).await;
        Ok(true)
    }

    /// `model_recovery.plan_reset`: back to the chat's previous override, or
    /// its default model.
    async fn plan_reset(
        &mut self,
        window: &str,
        run: &str,
        rejected: &str,
        settings: &Value,
    ) -> Option<Value> {
        if text(Some(settings), "provider") != Some("codex")
            || text(Some(settings), "model") != Some(rejected)
        {
            return None;
        }
        let history = self.core.switch_history().await;
        if self.core.switch_pending() {
            return None;
        }
        let previous = previous_override(&history, &self.binding.conversation, settings);
        let override_model = model_name(text(Some(&previous), "model"))
            .filter(|m| m.to_lowercase() != rejected.to_lowercase())
            .map(str::to_owned);
        let target = override_model
            .clone()
            .or_else(|| text(Some(settings), "default_model").map(str::to_owned));
        let target = model_name(target.as_deref())
            .filter(|t| t.to_lowercase() != rejected.to_lowercase())?
            .to_owned();
        let mut args: Vec<String> = [
            "--layer",
            "deep",
            "--scope",
            &self.binding.conversation,
            "--from",
            rejected,
            "--to",
            override_model.as_deref().unwrap_or("default"),
            "--reason",
            &format!("model-unavailable:{run}"),
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let effort = text(Some(&previous), "effort");
        if let (Some(_), Some(effort)) = (&override_model, effort.filter(|e| EFFORTS.contains(e))) {
            args.extend(["--effort".to_owned(), effort.to_owned()]);
        }
        Some(object([
            (
                "revision",
                field(Some(settings), "revision")
                    .cloned()
                    .unwrap_or(Value::Null),
            ),
            (
                "generation",
                field(Some(settings), "provider_generation")
                    .cloned()
                    .unwrap_or(Value::Null),
            ),
            ("override", json!(override_model)),
            ("target", json!(target)),
            ("run", json!(run)),
            ("window", json!(window)),
            ("args", json!(args)),
        ]))
    }
}

/// `model_recovery.previous_override`: the Codex setting the rejected model
/// replaced, from the switch tool's history.
fn previous_override(records: &[Value], conversation: &str, settings: &Value) -> Value {
    let expected = json!({
        "provider": "codex",
        "model": field(Some(settings), "model").cloned().unwrap_or(Value::Null),
        "effort": field(Some(settings), "reasoning_effort").cloned().unwrap_or(Value::Null),
    });
    for record in records {
        if text(Some(record), "kind") != Some("switch")
            || text(Some(record), "layer") != Some("deep")
        {
            continue;
        }
        let reason = match field(Some(record), "reason") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => String::new(),
            Some(other) => other.to_string(),
        };
        if reason.starts_with("model-unavailable:") {
            continue;
        }
        let changes = field(Some(record), "changed").and_then(Value::as_array);
        for change in changes.into_iter().flatten() {
            if text(Some(change), "conversation") == Some(conversation)
                && field(Some(change), "after") == Some(&expected)
                && field(Some(change), "revision") == field(Some(settings), "revision")
            {
                let before = field(Some(change), "before")
                    .filter(|b| truthy(Some(b)))
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                return if text(Some(&before), "provider") == Some("codex") {
                    before
                } else {
                    json!({})
                };
            }
        }
    }
    json!({})
}
