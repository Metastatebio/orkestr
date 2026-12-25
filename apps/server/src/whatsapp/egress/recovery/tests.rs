//! Replays `egress/recovery.json`: every step's Core answers, clock and run
//! status go through the Rust decisions, which must make the same Core
//! mutations, write the same exports and leave the same input rows.

use super::export::NoticeExport;
use super::observe::{Observation, Outcome};
use super::*;
use crate::whatsapp::egress::notices::Lang;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};

fn fixture() -> Value {
    serde_json::from_str(include_str!(
        "../../../../../../tests/contracts/whatsapp/v1/egress/recovery.json"
    ))
    .expect("recovery fixture")
}

fn ident(group: u64, n: u64) -> String {
    format!("{group:08x}-0000-4000-8000-{n:012x}")
}

/// Core as the generator's stub client: reads answer the step snapshot,
/// mutations are recorded.
#[derive(Default)]
struct Stub {
    snapshot: Value,
    calls: Vec<Value>,
    rows: Vec<InputState>,
    alerts: BTreeMap<String, f64>,
    reserved: HashSet<String>,
    progress: BTreeMap<(String, String), Option<String>>,
    uncertain: HashSet<String>,
    finals: HashSet<String>,
    now: f64,
}

fn error(value: &Value) -> CoreError {
    match value {
        Value::String(code) if code == "transient" => CoreError::code("transport_failed"),
        Value::Number(status) => {
            let status = status.as_u64().unwrap() as u16;
            if status == 409 {
                CoreError {
                    code: "window_reconciling".into(),
                    status: Some(409),
                }
            } else {
                CoreError::status(status)
            }
        }
        other => panic!("unknown error {other}"),
    }
}

impl CoreView for Stub {
    async fn window(&mut self) -> Result<Option<Window>, CoreError> {
        let value = &self.snapshot["window"];
        if let Some(failure) = value.get("error") {
            return Err(error(failure));
        }
        if value.is_null() {
            return Ok(None);
        }
        Ok(Some(Window {
            window_id: value["window_id"].as_str().map(str::to_owned),
            state: value["state"].as_str().map(str::to_owned),
            work_deadline_ms: value["work_deadline_ms"].as_i64(),
        }))
    }

    async fn queued_events(&mut self) -> Result<Vec<String>, CoreError> {
        let value = &self.snapshot["queue"];
        if let Some(failure) = value.get("error") {
            let mut failure = error(failure);
            if failure.status == Some(409) {
                failure.code = "unexpected_status".into();
            }
            return Err(failure);
        }
        Ok(value
            .as_array()
            .into_iter()
            .flatten()
            .filter(|entry| entry["state"] == "queued")
            .filter_map(|entry| entry["input_event_id"].as_str().map(str::to_owned))
            .collect())
    }

    async fn hold(&mut self, message_id: &str) -> Result<Option<Option<String>>, CoreError> {
        let unknown = self.snapshot["held_unknown"].as_array();
        if unknown.is_some_and(|u| u.iter().any(|m| m == message_id)) {
            return Err(CoreError::status(403));
        }
        Ok(self.snapshot["held"]
            .get(message_id)
            .map(|hold| hold["boundary_run_id"].as_str().map(str::to_owned)))
    }

    async fn journal(&mut self, _: &InputState) -> Result<Journal, CoreError> {
        Ok(match self.snapshot["journal"].as_str() {
            Some("behind") => Journal::Behind,
            Some("unreadable") => Journal::Unreadable,
            _ => Journal::CaughtUp,
        })
    }

    async fn settings(&mut self) -> Result<Value, CoreError> {
        let value = &self.snapshot["settings"];
        if let Some(failure) = value.get("error") {
            return Err(error(failure));
        }
        Ok(value.clone())
    }

    async fn release_recorded(&mut self, run_id: &str) -> bool {
        self.snapshot["released"]
            .as_array()
            .is_some_and(|runs| runs.iter().any(|r| r == run_id))
    }

    async fn progress_outcome(
        &mut self,
        input: &InputState,
        payload_id: &str,
    ) -> Option<Option<String>> {
        self.progress
            .get(&(input.remote_id.clone(), payload_id.to_owned()))
            .cloned()
    }

    async fn blocking_export(&mut self, input: &InputState) -> bool {
        self.uncertain.contains(&input.remote_id) || self.finals.contains(&input.remote_id)
    }

    async fn timer_row(
        &mut self,
        _after: i64,
        message_id: &str,
    ) -> Result<Option<TimerRow>, CoreError> {
        let row = &self.snapshot["timer_row"];
        if row["message_id"] != message_id {
            return Ok(None);
        }
        Ok(Some(TimerRow {
            event_id: row["event_id"].as_str().unwrap_or_default().to_owned(),
            held: truthy(row.get("held")),
            cut_retry_pending: row["cut_retry_pending"] == true,
            window: row["window"].as_str().map(str::to_owned),
        }))
    }

    async fn retire(&mut self, message_id: &str, body: &Value) -> Result<Value, CoreError> {
        self.calls.push(json!({
            "method": "POST", "route": format!("/inputs/{message_id}/retire"), "body": body,
        }));
        let outcome = self.snapshot["retire"].get(message_id).cloned();
        match outcome {
            Some(Value::String(s))
                if s == "retired"
                    || s == "retired_by_cut"
                        && body["request_key"]
                            .as_str()
                            .is_some_and(|key| key.starts_with("cut-pass:")) =>
            {
                let n = u64::from_str_radix(&message_id[message_id.len() - 4..], 16).unwrap();
                Ok(json!({
                    "retirement_id": ident(0x6666_6666, n), "message_id": message_id,
                    "event_id": ident(0x7777_7777, n), "retired_at_ms": (self.now * 1000.0) as i64,
                    "state": "retired",
                }))
            }
            Some(Value::String(s)) if s == "retired_by_cut" => Err(CoreError::status(409)),
            Some(other) => Err(error(&other)),
            None => Err(CoreError::status(409)),
        }
    }

    /// The adapter retires at once: under its own key, then under the key of
    /// Core's cut pass.
    async fn closable(&mut self, message_id: &str) -> Result<bool, CoreError> {
        let boundary = self.snapshot["held"][message_id]["boundary_event_id"].clone();
        for (key, reason) in [
            (
                format!("adapter-release-close:{message_id}"),
                "adapter_closed_release_hold",
            ),
            (
                format!(
                    "cut-pass:{}:{message_id}",
                    boundary.as_str().unwrap_or_default()
                ),
                "held by a release cut and passed over; not replayed",
            ),
        ] {
            let body = json!({"request_key": key, "reason": reason});
            match self.retire(message_id, &body).await {
                Ok(_) => return Ok(true),
                Err(error) if error.transient() => return Err(error),
                Err(_) => {}
            }
        }
        Ok(false)
    }

    async fn switch_history(&mut self) -> Vec<Value> {
        self.snapshot["switch_history"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    async fn switch_model(&mut self, args: &[String]) {
        self.calls
            .push(json!({"method": "TOOL", "route": "model-switch", "body": args}));
        if let Some(after) = self.snapshot.get("settings_after_switch").cloned() {
            self.snapshot["settings"] = after;
        }
    }

    async fn deep_status(&mut self, run_id: &str) -> Result<Option<Value>, CoreError> {
        Ok(self.snapshot["runs"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|run| run["run_id"] == run_id)
            .cloned())
    }

    async fn steering(&mut self, _request_key: &str) -> Result<Option<Value>, CoreError> {
        Ok(self
            .snapshot
            .get("steering")
            .filter(|v| !v.is_null())
            .cloned())
    }

    async fn claim_model_alert(&mut self, model: &str, now: f64) -> bool {
        self.alerts.retain(|_, at| *at > now - ALERT_COOLDOWN_S);
        if self.alerts.contains_key(model) {
            return false;
        }
        self.alerts.insert(model.to_owned(), now);
        true
    }

    async fn reserve_model_recovery(&mut self, window_id: &str) -> bool {
        self.reserved.insert(window_id.to_owned())
    }

    async fn row(&mut self, remote_id: &str) -> Option<InputState> {
        self.rows.iter().find(|r| r.remote_id == remote_id).cloned()
    }

    async fn rows_behind(&mut self, remote_id: &str) -> Vec<InputState> {
        let Some(at) = self.rows.iter().position(|r| r.remote_id == remote_id) else {
            return Vec::new();
        };
        self.rows[at + 1..]
            .iter()
            .filter(|r| r.phase != "completed")
            .take(64)
            .cloned()
            .collect()
    }

    async fn save_row(&mut self, row: InputState) {
        if let Some(at) = self.rows.iter().position(|r| r.remote_id == row.remote_id) {
            self.rows[at] = row;
        }
    }

    async fn fast_watch_open(&mut self, _remote_id: &str) -> bool {
        false
    }
}

fn outcome(result: &Outcome) -> String {
    match result {
        Outcome::Completed => "completed".into(),
        Outcome::Unadmitted => "unadmitted".into(),
        Outcome::Handled => "handled".into(),
        Outcome::Open => "open".into(),
        Outcome::Refused(reason) => format!("refused:{reason}"),
        Outcome::Transient => "transient".into(),
        Outcome::Upstream(reason) => format!("upstream:{reason}"),
        Outcome::Blocked => "blocked".into(),
    }
}

fn export_json(export: &NoticeExport) -> Value {
    json!({
        "export_id": export.export_id.hyphenated().to_string(), "input_id": export.input_id,
        "kind": export.kind, "source_key": export.source_key, "message": export.message,
    })
}

fn merge(row: &InputState, changes: &Value) -> InputState {
    let mut value = serde_json::to_value(row).unwrap();
    for (key, change) in changes.as_object().unwrap() {
        value[key] = change.clone();
    }
    serde_json::from_value(value).unwrap()
}

async fn replay(timeline: &Value, t0: f64, conversation: &str) -> Result<(), String> {
    let name = timeline["name"].as_str().unwrap();
    let kind = timeline["kind"].as_str().unwrap();
    let config = &timeline["binding"];
    let binding = Binding {
        conversation: conversation.to_owned(),
        owner_only: config["owner_only"] == true,
        scrub_paths: config["scrub_paths"] == true,
        release_interruptions: config["release"] == true,
        recent: config["recent"]
            .as_array()
            .unwrap()
            .iter()
            .map(|lang| Lang::parse(lang.as_str().unwrap()).unwrap())
            .collect(),
    };
    let mut stub = Stub {
        rows: serde_json::from_value(timeline["rows"].clone()).expect("rows"),
        ..Stub::default()
    };
    for (model, at) in config["model_alerts"].as_object().unwrap() {
        stub.alerts.insert(model.clone(), t0 + at.as_f64().unwrap());
    }
    for (index, step) in timeline["steps"].as_array().unwrap().iter().enumerate() {
        let label = format!("{name} step {index} at {}", step["at"]);
        let now = t0 + step["at"].as_f64().unwrap();
        stub.snapshot = step["core"].clone();
        stub.calls.clear();
        stub.now = now;
        let target = step["row"].as_u64().unwrap() as usize;
        if step["admit"].is_object() {
            stub.rows[target] = merge(&stub.rows[target], &step["admit"]);
        }
        let remote = stub.rows[target].remote_id.clone();
        if let Some(progress) = step["progress"].as_object() {
            for (payload, outcome) in progress {
                let outcome = outcome.as_str().map(str::to_owned);
                stub.progress
                    .insert((remote.clone(), payload.clone()), outcome);
            }
        }
        if step["uncertain"] == true {
            stub.uncertain.insert(remote.clone());
        }
        let mut rows = std::mem::take(&mut stub.rows);
        let mut data = rows[target].clone();
        stub.rows = rows.clone();
        let mut pass = Pass::new(&mut stub, &binding, now);
        let result = match kind {
            "expire" => {
                let max_age = step["max_age_s"].as_f64().unwrap();
                let held = step["held"] == true;
                let expired = pass.expire_stale(&mut rows, max_age, held).await;
                json!({"expired": expired})
            }
            _ if data.phase == "completed" => json!({"outcome": "completed"}),
            "observe" => {
                let seen = Observation {
                    deep: Some(step["deep"].clone()).filter(|d| !d.is_null()),
                    ids: step["ids"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|id| id.as_str().unwrap().to_owned())
                        .collect::<BTreeSet<_>>(),
                    caught_up: step["caught_up"] == true,
                };
                json!({"outcome": outcome(&pass.drive(&mut data, &seen).await)})
            }
            "steer" => {
                let mut result = match pass.resolve_steer(&mut data).await {
                    Ok(()) => "resolved".to_owned(),
                    Err(error) => format!("error:{error:?}"),
                };
                if truthy(data.steer.as_ref())
                    && data.phase == "steering"
                    && pass.steer_hold_expired(&mut data).await
                {
                    result.push_str("+expired");
                }
                json!({"outcome": result})
            }
            other => panic!("unknown kind {other}"),
        };
        let exports = std::mem::take(&mut pass.exports);
        drop(pass);
        if kind == "expire" {
            stub.rows = rows;
        } else {
            stub.rows[target] = data;
        }
        for export in &exports {
            if export.kind == "final" {
                stub.finals.insert(export.input_id.clone());
            }
        }
        let mismatch = |what: &str, found: &Value, expected: &Value| {
            Err(format!(
                "{label}: {what}\n  rust:   {found}\n  python: {expected}"
            ))
        };
        if result != step["result"] {
            return mismatch("outcome", &result, &step["result"]);
        }
        let calls = Value::Array(stub.calls.clone());
        if calls != step["calls"] {
            return mismatch("Core calls", &calls, &step["calls"]);
        }
        let exports = Value::Array(exports.iter().map(export_json).collect());
        if exports != step["exports"] {
            return mismatch("exports", &exports, &step["exports"]);
        }
        for (number, row) in stub.rows.iter().enumerate() {
            let value = serde_json::to_value(row).unwrap();
            if value != step["rows"][number] {
                return mismatch(&format!("row {number}"), &value, &step["rows"][number]);
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn timelines_match_the_pinned_adapter() {
    let fixture = fixture();
    let constants = &fixture["constants"];
    let t0 = constants["t0"].as_f64().unwrap();
    let conversation = constants["conversation"].as_str().unwrap();
    let mut failures = Vec::new();
    for timeline in fixture["timelines"].as_array().unwrap() {
        if let Err(failure) = replay(timeline, t0, conversation).await {
            failures.push(failure);
        }
    }
    assert!(
        failures.is_empty(),
        "{} timelines differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn constants_match_the_pinned_adapter() {
    let fixture = fixture();
    let c = &fixture["constants"];
    assert_eq!(c["max_age_s"].as_f64(), Some(MAX_AGE_S));
    assert_eq!(
        c["legacy_continued_margin_s"].as_f64(),
        Some(LEGACY_CONTINUED_MARGIN_S)
    );
    let backoff: Vec<f64> = c["retry_backoff_s"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_f64().unwrap())
        .collect();
    assert_eq!(backoff, RETRY_BACKOFF_S);
    assert_eq!(c["retire_wait_s"].as_f64(), Some(RETIRE_WAIT_S));
    assert_eq!(c["ended_confirm_s"].as_f64(), Some(ENDED_CONFIRM_S));
    assert_eq!(c["orphan_grace_s"].as_f64(), Some(ORPHAN_GRACE_S));
    assert_eq!(c["deadline_slack_ms"].as_i64(), Some(DEADLINE_SLACK_MS));
    assert_eq!(
        c["progress_report_wait_s"].as_f64(),
        Some(PROGRESS_REPORT_WAIT_S)
    );
    assert_eq!(c["deep_terminal_phases"], json!(DEEP_TERMINAL_PHASES));
    assert_eq!(c["deadline_stop_phases"], json!(DEADLINE_STOP_PHASES));
    assert_eq!(c["continue_prefix"], CONTINUE_PREFIX);
    assert_eq!(c["release_prefix"], RELEASE_PREFIX);
    assert_eq!(c["server_prefix"], SERVER_PREFIX);
    assert_eq!(c["close_wait_s"].as_f64(), Some(CLOSE_WAIT_S));
    assert_eq!(c["alert_cooldown_s"].as_f64(), Some(ALERT_COOLDOWN_S));
    assert_eq!(c["carry_wait_s"].as_f64(), Some(carry::CARRY_WAIT_S));
    assert_eq!(c["max_carry"], carry::MAX_CARRY);
    assert_eq!(c["carry_text_max_bytes"], carry::CARRY_TEXT_MAX_BYTES);
    assert_eq!(
        c["default_max_input_age_s"].as_f64(),
        Some(DEFAULT_MAX_INPUT_AGE_S)
    );
    assert_eq!(
        c["live_head_activity_s"].as_f64(),
        Some(expiry::LIVE_HEAD_ACTIVITY_S)
    );
    assert_eq!(
        c["waiting_behind_stamp_s"].as_f64(),
        Some(expiry::WAITING_BEHIND_STAMP_S)
    );
    assert_eq!(
        c["steer_max_hold_s"].as_f64(),
        Some(steer::STEER_MAX_HOLD_S)
    );
    assert_eq!(
        c["reserved_grace_s"].as_f64(),
        Some(steer::RESERVED_GRACE_S)
    );
    // The model-facing carry notes are composed in place; pin their text.
    let carried = carry::text("x".into(), &[]);
    assert_eq!(carried, "x");
    assert!(c["carry_note"]
        .as_str()
        .unwrap()
        .starts_with("[%d later message(s) from the same sender"));
    assert_eq!(
        c["steer_carry_note"],
        "[Messages the owner added to the previous turn while it was running:]"
    );
    assert!(c["group_carry_note"]
        .as_str()
        .unwrap()
        .starts_with("[%d owner messages were answered together"));
}

#[path = "restart_tests.rs"]
mod restart_tests;
