//! get_thread_status fields for native Core execution: state, failure class
//! and Deep/Fast role evidence, in the shape the connected assistant already
//! reads for threads whose work runs in Core. `remote-status.json` holds the
//! expected answers, generated from the pinned older bridge
//! (`thread-bridge-remote-status.js`) by `tests/v1_remote_status_oracle.mjs`.
use orkestr_v2_contracts::{ExecutionFailureClass, ExecutionPhase, ExecutionStatus};
use serde::Deserialize;
use serde_json::{json, Map, Value};

/// One native role (Deep or Fast) after V1's closed-value checks.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(super) struct Role {
    pub(super) phase: String,
    pub(super) run_id: Option<String>,
    pub(super) observed_at_ms: i64,
    pub(super) last_progress_at_ms: Option<i64>,
    pub(super) failure: Option<String>,
    pub(super) provider: Option<String>,
    pub(super) model: Option<String>,
}

const ACTIVE: [&str; 3] = ["starting", "running", "cancel_requested"];

fn run_id(value: Option<String>) -> Option<String> {
    value.filter(|id| {
        (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

/// V1 `modelName`: model names only, nothing path-like.
fn model_name(value: Option<String>) -> Option<String> {
    value.filter(|name| {
        let bytes = name.as_bytes();
        (1..=120).contains(&bytes.len())
            && bytes[0].is_ascii_alphanumeric()
            && bytes
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(b))
            && !name.contains("..")
            && !name.contains("//")
    })
}

fn provider(value: Option<String>) -> Option<String> {
    value.filter(|name| matches!(name.as_str(), "codex" | "claude"))
}

/// V1 knows these failure classes; any other class reports no class.
fn failure(value: Option<String>) -> Option<String> {
    value.filter(|class| {
        matches!(
            class.as_str(),
            "policy" | "authentication" | "quota" | "billing" | "provider" | "unknown"
        )
    })
}

impl Role {
    pub(super) fn checked(self) -> Self {
        Self {
            run_id: run_id(self.run_id),
            failure: failure(self.failure),
            provider: provider(self.provider),
            model: model_name(self.model),
            ..self
        }
    }

    /// The Deep role from Core's execution snapshot. `provider` and `model`
    /// fall back to the run's own record when the snapshot has no models.
    pub(super) fn deep(
        status: &ExecutionStatus,
        run_provider: Option<String>,
        run_model: Option<String>,
    ) -> Self {
        let models = status.models.as_ref();
        Self {
            phase: phase(status.phase).into(),
            run_id: status.run_id.as_ref().map(|run| run.0.to_string()),
            observed_at_ms: status.observed_at_ms,
            last_progress_at_ms: status.progress.as_ref().map(|p| p.observed_at_ms),
            failure: status
                .failure
                .as_ref()
                .map(|f| failure_class(&f.class).into()),
            provider: models
                .and_then(|m| m.provider)
                .map(|p| {
                    serde_json::to_value(p)
                        .ok()
                        .and_then(|v| v.as_str().map(str::to_owned))
                        .unwrap_or_default()
                })
                .or(run_provider),
            model: models
                .and_then(|m| m.actual_model.clone().or_else(|| m.resolved_model.clone()))
                .or(run_model),
        }
        .checked()
    }
}

fn phase(phase: ExecutionPhase) -> &'static str {
    match phase {
        ExecutionPhase::Queued => "queued",
        ExecutionPhase::Starting => "starting",
        ExecutionPhase::Running => "running",
        ExecutionPhase::CancelRequested => "cancel_requested",
        ExecutionPhase::Cancelled => "cancelled",
        ExecutionPhase::AwaitingAcceptance => "awaiting_acceptance",
        ExecutionPhase::Completed => "completed",
        ExecutionPhase::Failed => "failed",
        ExecutionPhase::Blocked => "blocked",
    }
}

fn failure_class(class: &ExecutionFailureClass) -> String {
    serde_json::to_value(class)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".into())
}

fn present(role: Option<&Role>) -> Value {
    role.map_or(Value::Null, |role| {
        json!({"phase":role.phase,"runId":role.run_id,"observedAtMs":role.observed_at_ms,
            "lastProgressAtMs":role.last_progress_at_ms,"failure":role.failure,
            "provider":role.provider,"model":role.model})
    })
}

/// V1 `remoteBridgeStatus` for native roles read from Core. Core counts its own
/// queue, so the queue is always observed; V1 forwarding never applies.
pub(super) fn fields(
    deep: Option<&Role>,
    fast: Option<&Role>,
    queue_age_ms: Option<u64>,
    queued_inputs: i64,
    observed_at_ms: i64,
) -> Map<String, Value> {
    let pending = deep.is_some() && queue_age_ms.is_some();
    let active = |role: Option<&Role>| role.is_some_and(|r| ACTIVE.contains(&r.phase.as_str()));
    let deep_phase = deep.map(|r| r.phase.as_str());
    let (state, last_error): (&str, Option<String>) = if active(deep) || active(fast) {
        ("working", None)
    } else if queued_inputs > 0 || deep_phase == Some("queued") || pending {
        ("queued", None)
    } else {
        let class = deep.and_then(|r| r.failure.clone());
        match deep_phase {
            Some("awaiting_acceptance") => ("awaiting_acceptance", None),
            Some("failed") => (
                "last_turn_failed",
                Some(class.unwrap_or_else(|| "native_run_failed".into())),
            ),
            Some("blocked") => (
                "blocked",
                Some(class.unwrap_or_else(|| "native_run_blocked".into())),
            ),
            Some("cancelled") => ("last_turn_cancelled", class),
            _ => ("idle", None),
        }
    };
    let active_role = if active(deep) {
        Some("deep")
    } else if active(fast) {
        Some("fast")
    } else {
        None
    };
    let reporting = match active_role {
        Some("fast") => fast,
        _ => deep.or(fast),
    };
    let queued_messages = (!pending && deep_phase != Some("queued")).then_some(queued_inputs);
    let mut out = Map::new();
    for (key, value) in [
        ("state", json!(state)),
        ("source", json!("core")),
        ("runtime", json!("rust-v2")),
        (
            "provider",
            json!(reporting.and_then(|r| r.provider.clone())),
        ),
        ("model", json!(reporting.and_then(|r| r.model.clone()))),
        ("observedAtMs", json!(observed_at_ms)),
        ("queuedMessages", json!(queued_messages)),
        ("pendingForwardMessages", json!(0)),
        ("taskOutcome", json!("unknown")),
        ("lastError", json!(last_error)),
        (
            "execution",
            json!({"available":true,"phase":deep_phase.unwrap_or("none"),"activeRole":active_role,
                "queuedInputs":queued_inputs,
                "pendingInput":{"observed":true,"pending":pending,"oldestAgeMs":if pending {queue_age_ms} else {None}},
                "roles":{"deep":present(deep),"fast":present(fast)}}),
        ),
    ] {
        out.insert(key.into(), value);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Input {
        deep: Option<Role>,
        fast: Option<Role>,
        queue_age_ms: Option<u64>,
        queued_inputs: i64,
        observed_at_ms: i64,
    }

    #[derive(Deserialize)]
    struct Case {
        name: String,
        input: Input,
        expected: Value,
    }

    #[test]
    fn native_status_matches_the_pinned_v1_bridge_for_every_phase() {
        let cases: Vec<Case> = serde_json::from_str(include_str!("../remote-status.json")).unwrap();
        assert_eq!(cases.len(), 18);
        for case in cases {
            let deep = case.input.deep.map(Role::checked);
            let fast = case.input.fast.map(Role::checked);
            let actual = fields(
                deep.as_ref(),
                fast.as_ref(),
                case.input.queue_age_ms,
                case.input.queued_inputs,
                case.input.observed_at_ms,
            );
            assert_eq!(Value::Object(actual), case.expected, "{}", case.name);
        }
    }

    #[test]
    fn closed_values_drop_what_v1_would_not_report() {
        let role = Role {
            phase: "failed".into(),
            run_id: Some("x".repeat(65)),
            failure: Some("model_unavailable".into()),
            provider: Some("other".into()),
            model: Some("../escape".into()),
            ..Role::default()
        }
        .checked();
        assert_eq!(
            (role.run_id, role.failure, role.provider, role.model),
            (None, None, None, None)
        );
    }
}
