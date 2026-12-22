//! Inputs that waited too long without a window close with one notice.
//!
//! Port of `Ledger.expire_stale` and `Ledger._live_head_rowid`. An input
//! queued behind a head whose Deep run Core still reports running, or while
//! the owner's terminal holds the session, does not age; its clock restarts
//! when that wait ends.

use super::export::Refuse;
use super::state::InputState;
use super::{field, int, CoreView, Pass, DEFAULT_MAX_INPUT_AGE_S};
use serde_json::Value;

/// `ledger.NOT_STARTED`: phases without a Rust window.
pub const NOT_STARTED: [&str; 3] = ["queued", "admitted", "waiting_for_window"];
/// `ledger.LIVE_HEAD_ACTIVITY_S`.
pub const LIVE_HEAD_ACTIVITY_S: f64 = 120.0;
/// `ledger.WAITING_BEHIND_STAMP_S`.
pub const WAITING_BEHIND_STAMP_S: f64 = 60.0;
/// Running rows `_live_head_rowid` looks at.
const LIVE_HEAD_ROWS: usize = 8;

/// The binding's `max_input_age_seconds`, default 30 minutes.
pub fn max_age(configured: Option<f64>) -> f64 {
    configured.unwrap_or(DEFAULT_MAX_INPUT_AGE_S)
}

/// `Ledger._live_head_rowid`: the earliest running input whose own Deep run
/// was observed running within `LIVE_HEAD_ACTIVITY_S`.
fn live_head(rows: &[InputState], now: f64) -> Option<usize> {
    rows.iter()
        .enumerate()
        .filter(|(_, row)| row.phase == "running")
        .take(LIVE_HEAD_ROWS)
        .find(|(_, row)| {
            let activity = row.transport_activity.as_ref();
            let observed = int(field(activity, "observed_at_ms"));
            let since = observed.map(|o| now * 1000.0 - o as f64);
            field(activity, "deep_running") == Some(&Value::Bool(true))
                && since.is_some_and(|s| (0.0..=LIVE_HEAD_ACTIVITY_S * 1000.0).contains(&s))
                && !super::truthy(row.refused.as_ref())
                && row.absorbed_into.as_deref().is_none_or(str::is_empty)
        })
        .map(|(index, _)| index)
}

impl<C: CoreView> Pass<'_, C> {
    /// `Ledger.expire_stale` over every row of the binding in queue order.
    /// Returns the remote IDs of the inputs it closed.
    pub async fn expire_stale(
        &mut self,
        rows: &mut [InputState],
        max_age_s: f64,
        held: bool,
    ) -> Vec<String> {
        let now = self.now;
        let head = live_head(rows, now);
        let mut expired = Vec::new();
        for (index, row) in rows.iter_mut().enumerate() {
            if row.phase == "completed" || !NOT_STARTED.contains(&row.phase.as_str()) {
                continue;
            }
            if row.timer() || row.window.is_some() || super::truthy(row.blocked.as_ref()) {
                continue;
            }
            if super::truthy(row.window_refusal.as_ref()) && row.window_request.is_some() {
                continue;
            }
            if row.window_request.is_some() && row.phase != "waiting_for_window" {
                continue;
            }
            let Some(mut since) = row.queued_at.or(row.admitted_at) else {
                row.queued_at = Some(now);
                continue;
            };
            if held || head.is_some_and(|head| head < index) {
                if now - row.waiting_behind_at.unwrap_or(0.0) >= WAITING_BEHIND_STAMP_S {
                    row.waiting_behind_at = Some(now);
                }
                continue;
            }
            if let Some(waited) = row.waiting_behind_at {
                since = since.max(waited);
            }
            if now - since > max_age_s
                && self
                    .refuse(row, "input_expired", Refuse::default())
                    .await
                    .is_some()
            {
                expired.push(row.remote_id.clone());
            }
        }
        expired
    }
}
