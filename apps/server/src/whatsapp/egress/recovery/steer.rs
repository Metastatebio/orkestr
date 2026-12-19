//! The outcome of a message steered into a running turn, and its notices.
//!
//! Port of `auto_steer.resolve` for a steer Core already admitted,
//! `auto_steer.retire_queued`, `auto_steer.hold_expired` and the ledger
//! transitions `steered` and `unsteer`. Only Core's delivery state decides:
//! acknowledged folds the message into the head, rejected or never written
//! returns it to the queue, written but unconfirmed (or a hold past
//! `STEER_MAX_HOLD_S`) closes it with the localized `steer_unknown` notice,
//! and a queued admission Core refuses to retire closes it with
//! `steer_queued`.

use super::export::{Notice, Refuse};
use super::state::InputState;
use super::{field, int, text, truthy, CoreView, Pass, Stop};
use crate::whatsapp::egress::notices::{Lang, Template};
use serde_json::{json, Map, Value};

/// `auto_steer.STEER_MAX_HOLD_S`.
pub const STEER_MAX_HOLD_S: f64 = 20.0 * 60.0;
/// `auto_steer.RESERVED_GRACE_S`.
pub const RESERVED_GRACE_S: f64 = 30.0;
/// `auto_steer.TERMINAL_RUN_PHASES`.
const TERMINAL_RUN_PHASES: [&str; 8] = [
    "awaiting_acceptance",
    "completed",
    "failed",
    "lost",
    "cancelled",
    "blocked",
    "stopped",
    "interrupted",
];
const STATES: [&str; 5] = [
    "queued",
    "reserved",
    "delivery_unknown",
    "acknowledged",
    "rejected",
];

/// Why a steer pass stopped before deciding (retried next pass).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SteerError {
    Core(super::CoreError),
    /// A Core answer of the wrong shape.
    Shape(&'static str),
    /// Not admitted yet while the run still runs: the submission path owns it.
    Unadmitted,
}

impl From<Stop> for SteerError {
    fn from(stop: Stop) -> Self {
        match stop {
            Stop::Core(error) => Self::Core(error),
            Stop::Refused(_) => Self::Shape("refused"),
        }
    }
}

fn steer_field<'v>(row: &'v InputState, key: &str) -> Option<&'v Value> {
    field(row.steer.as_ref(), key)
}

impl<C: CoreView> Pass<'_, C> {
    /// `auto_steer.resolve`: advance one pending steer.
    pub async fn resolve_steer(&mut self, row: &mut InputState) -> Result<(), SteerError> {
        if steer_field(row, "receipt").is_none() {
            return match self.steer_status(row).await? {
                Some(value) => {
                    let receipt = value.get("receipt").cloned().unwrap_or(Value::Null);
                    Box::pin(self.adopt_steer(row, receipt)).await
                }
                None if self.run_running(row).await? => Err(SteerError::Unadmitted),
                None => {
                    self.unsteer(row, "run_ended_before_steer", None);
                    Ok(())
                }
            };
        }
        if truthy(steer_field(row, "retire")) {
            return self.retire_queued(row).await;
        }
        let value = self
            .steer_status(row)
            .await?
            .ok_or(SteerError::Shape("steer_status_missing"))?;
        let state = text(Some(&value), "state").unwrap_or_default().to_owned();
        let written = int(field(Some(&value), "written_bytes")).unwrap_or(0);
        let pick = |key: &str| steer_field(row, key).cloned().unwrap_or(Value::Null);
        let audit = json!({
            "state": state, "written_bytes": written, "receipt": pick("receipt"),
            "run_id": pick("run_id"), "mode": pick("mode"), "decided_at": pick("decided_at"),
            "resolved_at": self.now,
        });
        match state.as_str() {
            "acknowledged" => {
                self.steered(row, audit).await;
                return Ok(());
            }
            "rejected" => {
                self.unsteer(row, "steer_rejected", Some(audit));
                return Ok(());
            }
            "queued" => return self.retire_queued(row).await,
            _ => {}
        }
        let running = self.run_running(row).await?;
        if state == "reserved" {
            let since = steer_field(row, "receipt_at")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            if !(running && self.now - since < RESERVED_GRACE_S) {
                self.unsteer(row, "steer_not_consumed", Some(audit));
            }
            return Ok(());
        }
        if running {
            return Ok(());
        }
        if written == 0 {
            self.unsteer(row, "steer_not_written", Some(audit));
            return Ok(());
        }
        self.refuse_steer(row, audit, "steer_delivery_unknown", Template::SteerUnknown)
            .await;
        Ok(())
    }

    /// `auto_steer.adopt`: record Core's receipt, then decide.
    async fn adopt_steer(
        &mut self,
        row: &mut InputState,
        receipt: Value,
    ) -> Result<(), SteerError> {
        if let Some(Value::Object(steer)) = &mut row.steer {
            steer.insert("receipt".into(), receipt.clone());
            steer.insert("receipt_at".into(), json!(self.now));
        }
        if text(Some(&receipt), "disposition") != Some("reserved") {
            return self.retire_queued(row).await;
        }
        self.resolve_steer(row).await
    }

    /// `auto_steer.status`: Core's delivery state of the steer.
    async fn steer_status(&mut self, row: &InputState) -> Result<Option<Value>, SteerError> {
        let key = text(field(steer_field(row, "request"), "control"), "request_key")
            .unwrap_or_default()
            .to_owned();
        let Some(value) = self.core.steering(&key).await.map_err(SteerError::Core)? else {
            return Ok(None);
        };
        if text(field(Some(&value), "receipt"), "request_key") != Some(key.as_str())
            || !STATES.contains(&text(Some(&value), "state").unwrap_or_default())
            || int(field(Some(&value), "written_bytes")).is_none()
        {
            return Err(SteerError::Shape("steer_status_shape"));
        }
        Ok(Some(value))
    }

    /// `auto_steer.run_running`.
    async fn run_running(&mut self, row: &InputState) -> Result<bool, SteerError> {
        let run = text(row.steer.as_ref(), "run_id")
            .unwrap_or_default()
            .to_owned();
        let deep = self
            .core
            .deep_status(&run)
            .await
            .map_err(SteerError::Core)?;
        Ok(deep.is_some_and(|d| {
            text(Some(&d), "run_id") == Some(run.as_str())
                && !TERMINAL_RUN_PHASES.contains(&text(Some(&d), "phase").unwrap_or_default())
        }))
    }

    /// `auto_steer.retire_queued`: a queued (not native) admission is
    /// retired, then the input queues the ordinary way.
    async fn retire_queued(&mut self, row: &mut InputState) -> Result<(), SteerError> {
        let receipt = steer_field(row, "receipt").cloned().unwrap_or(Value::Null);
        if !truthy(steer_field(row, "retire")) {
            let retire = json!({
                "request_key": format!("auto-steer-retire:{}", row.remote_id),
                "reason": "auto_steer_not_native",
            });
            if let Some(Value::Object(steer)) = &mut row.steer {
                steer.insert("retire".into(), retire);
            }
        }
        let message = text(Some(&receipt), "message_id")
            .unwrap_or_default()
            .to_owned();
        let body = steer_field(row, "retire").cloned().unwrap_or(Value::Null);
        let value = match self.core.retire(&message, &body).await {
            Ok(value) => value,
            Err(error) if error.transient() => return Err(SteerError::Core(error)),
            Err(error) => {
                let audit = json!({"receipt": receipt, "retire_status": error.status});
                self.refuse_steer(row, audit, "steer_queued_unretired", Template::SteerQueued)
                    .await;
                return Ok(());
            }
        };
        if text(Some(&value), "message_id") != Some(message.as_str())
            || text(Some(&value), "state") != Some("retired")
        {
            return Err(SteerError::Shape("retire_receipt_shape"));
        }
        let disposition = match field(Some(&receipt), "disposition") {
            Some(Value::String(s)) => s.clone(),
            _ => "None".to_owned(),
        };
        self.unsteer(
            row,
            &format!("steer_queued_{disposition}"),
            Some(json!({"receipt": receipt, "retired": value})),
        );
        Ok(())
    }

    /// `auto_steer.hold_expired`: close a held input that found no definite
    /// outcome in time.
    pub async fn steer_hold_expired(&mut self, row: &mut InputState) -> bool {
        let decided = steer_field(row, "decided_at").and_then(Value::as_f64);
        if decided.is_none_or(|decided| self.now - decided < STEER_MAX_HOLD_S) {
            return false;
        }
        let audit = json!({
            "reason": "hold_expired",
            "receipt": steer_field(row, "receipt").cloned().unwrap_or(Value::Null),
        });
        self.refuse_steer(row, audit, "steer_hold_expired", Template::SteerUnknown)
            .await;
        true
    }

    /// Refuse a copy of the row carrying the uncertainty audit; the copy is
    /// what the ledger keeps.
    async fn refuse_steer(
        &mut self,
        row: &mut InputState,
        audit: Value,
        reason: &str,
        template: Template,
    ) {
        let mut copy = row.clone();
        copy.steered_uncertain = Some(audit);
        let how = Refuse {
            alert: true,
            notice: Some(Notice::text(template.text(Lang::En))),
            alert_model: None,
        };
        self.refuse(&mut copy, reason, how).await;
        *row = copy;
    }

    /// `auto_steer_store.unsteer`: back to the ordinary queue.
    fn unsteer(&mut self, row: &mut InputState, reason: &str, audit: Option<Value>) {
        let mut record = match row.steer.take() {
            Some(Value::Object(steer)) => steer,
            _ => Map::new(),
        };
        let reason: String = reason.chars().take(200).collect();
        record.insert("reason".into(), json!(reason));
        record.insert("at".into(), json!(self.now));
        if let Some(audit) = audit.filter(|a| truthy(Some(a))) {
            record.insert("audit".into(), audit);
        }
        row.steer_fallback = Some(Value::Object(record));
        row.phase = "queued".into();
        row.queued_at = Some(self.now);
    }

    /// `auto_steer_store.steered`: the running turn acknowledged it.
    async fn steered(&mut self, row: &mut InputState, audit: Value) {
        let head_id = text(row.steer.as_ref(), "head")
            .unwrap_or_default()
            .to_owned();
        let mut record = match row.steer.take() {
            Some(Value::Object(steer)) => steer,
            _ => Map::new(),
        };
        if let Value::Object(audit) = audit {
            record.extend(audit);
        }
        row.phase = "completed".into();
        row.absorbed_into = Some(head_id.clone());
        row.steered = Some(Value::Object(record));
        if let Some(mut head) = self.core.row(&head_id).await {
            if let Some(outcome) = head
                .settled
                .as_ref()
                .map(|s| text(Some(s), "outcome").unwrap_or("delivered").to_owned())
            {
                self.settle(row, &outcome).await;
            } else {
                let mut steered = match head.steered.take() {
                    Some(Value::Array(ids)) => ids,
                    _ => Vec::new(),
                };
                steered.push(json!(row.remote_id));
                head.steered = Some(Value::Array(steered));
                self.core.save_row(head).await;
            }
        }
    }
}
