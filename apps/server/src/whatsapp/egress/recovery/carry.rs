//! Messages a release cut held ride in the stopped turn's one continuation.
//!
//! Port of `held_carry.collect` and `held_carry.carry`: same-sender inputs
//! behind the stopped turn, each held at the Stop boundary of exactly the
//! Root-recorded run, are retired in Core and answered in the continuation.

use super::recover::{Hold, WindowRequest};
use super::state::InputState;
use super::{field, CoreView, Flow, Pass};
use serde_json::{json, Value};

/// `held_carry.CARRY_KEY` and `CARRY_REASON`.
const CARRY_KEY: &str = "adapter-carry:";
const CARRY_REASON: &str = "adapter_carried_into_release_continuation";
/// `held_carry.MAX_CARRY`.
pub const MAX_CARRY: usize = 11;
/// `held_carry.CARRY_TEXT_MAX_BYTES`.
pub const CARRY_TEXT_MAX_BYTES: usize = 32 * 1024;
/// `held_carry.CARRY_WAIT_S`.
pub const CARRY_WAIT_S: f64 = 200.0;
/// `held_carry.OPEN_WINDOW`.
const OPEN_WINDOW: [&str; 4] = ["opening", "active", "retiring", "reconciliation_required"];

/// `held_carry.carry`: the continuation text with the carried messages.
pub(crate) fn text(text: String, rows: &[InputState]) -> String {
    if rows.is_empty() {
        return text;
    }
    let mut out = format!(
        "{text}\n\n[{} later message(s) from the same sender arrived while the stopped turn was \
         working and were held during the update. They follow below in arrival order; answer them \
         in this same reply too.]",
        rows.len()
    );
    for (index, row) in rows.iter().enumerate() {
        out.push_str(&format!("\n\n{}. {}", index + 1, row.turn_text()));
    }
    out
}

impl<C: CoreView> Pass<'_, C> {
    /// `held_carry.candidates`: open chat inputs behind `head` that Core
    /// admitted, of the same sender, in queue order.
    async fn candidates(&mut self, head: &InputState) -> Vec<InputState> {
        let mut found = Vec::new();
        for row in self.core.rows_behind(&head.remote_id).await {
            if row.absorbed_into.as_deref().is_some_and(|a| !a.is_empty())
                || row.has_origin()
                || super::truthy(row.digest.as_ref())
            {
                continue;
            }
            let mine = head.same_sender(&row);
            if mine && (super::truthy(row.steer.as_ref()) || super::truthy(row.blocked.as_ref())) {
                break;
            }
            if row.intake_message().is_none_or(str::is_empty) {
                break;
            }
            // An expired one gets its own notice instead.
            if mine && !super::recover::too_old(&row, self.now) {
                found.push(row);
            }
        }
        found
    }

    /// `held_carry.wait`: nothing folds this pass (saved once).
    fn carry_wait(&mut self, head: &mut InputState) -> Option<Vec<InputState>> {
        if head.held_carry_wait != Some(true) {
            head.held_carry_wait = Some(true);
            self.save(head);
        }
        None
    }

    /// `held_carry.collect`: the inputs the cut of `deep` held, retired in
    /// Core for this carry; None to wait for the stopped turn's window.
    pub(crate) async fn collect(
        &mut self,
        head: &mut InputState,
        deep: &Value,
    ) -> Flow<Option<Vec<InputState>>> {
        let rows = self.candidates(head).await;
        if rows.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let waited = head
            .deep_stop_seen_ms
            .map_or(0.0, |seen| self.now - seen as f64 / 1000.0);
        let state = self.own_window_state_now(head).await?;
        if state.as_deref().is_some_and(|s| OPEN_WINDOW.contains(&s)) && waited < CARRY_WAIT_S {
            return Ok(self.carry_wait(head));
        }
        let cut = field(Some(deep), "run_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let (mut carried, mut size) = (Vec::new(), 0usize);
        for mut row in rows {
            match self.hold_row(&row).await? {
                Hold::Held(boundary) if boundary == cut => {}
                _ => break,
            }
            let turn = row.turn_text();
            if carried.len() >= MAX_CARRY || size + turn.len() > CARRY_TEXT_MAX_BYTES {
                break;
            }
            let message = row.intake_message().unwrap_or_default().to_owned();
            let Some(receipt) = self.retire(&message, CARRY_KEY, CARRY_REASON).await? else {
                if self.queued_for(&row).await? != WindowRequest::NotQueued {
                    break;
                }
                if !self.core.fast_watch_open(&row.remote_id).await {
                    break;
                }
                if waited < CARRY_WAIT_S {
                    return Ok(self.carry_wait(head));
                }
                break;
            };
            row.held_carry_of = Some(json!({
                "run_id": cut, "head": head.remote_id, "retired": receipt,
            }));
            carried.push(row);
            size += turn.len();
        }
        head.held_carry_wait = None;
        Ok(Some(carried))
    }
}
