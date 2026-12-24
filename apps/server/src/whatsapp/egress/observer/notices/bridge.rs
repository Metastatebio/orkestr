//! The recovery decisions' Core over the observer view, the slice's effects
//! and its cached rows.

use super::effects::Effects;
use super::{final_export, view_error, State};
use crate::whatsapp::egress::observer::{view, CoreView as View, Pass};
use crate::whatsapp::egress::recovery::{
    CoreError, CoreView, InputState, Journal, TimerRow, Window,
};
use serde_json::Value;

/// Events between an input's cursor and Core's head checked in one
/// decision (`recovery.HEAD_CHECK_PAGES`).
const HEAD_CHECK_PAGES: usize = 20;

pub(super) struct Bridge<'b, 'p, V, E> {
    pass: &'b Pass<'p, V>,
    state: &'b mut State,
    effects: &'b mut E,
}

impl<'b, 'p, V, E> Bridge<'b, 'p, V, E> {
    pub(super) fn new(pass: &'b Pass<'p, V>, state: &'b mut State, effects: &'b mut E) -> Self {
        Self {
            pass,
            state,
            effects,
        }
    }
}

impl<V: View, E: Effects> CoreView for Bridge<'_, '_, V, E> {
    async fn window(&mut self) -> Result<Option<Window>, CoreError> {
        let window = self.pass.view.window().await.map_err(view_error)?;
        Ok(window.map(|w| Window {
            window_id: w["window_id"].as_str().map(str::to_owned),
            state: w["state"].as_str().map(str::to_owned),
            work_deadline_ms: w["work_deadline_ms"].as_i64(),
        }))
    }

    async fn queued_events(&mut self) -> Result<Vec<String>, CoreError> {
        self.effects.queued_events().await
    }

    async fn hold(&mut self, message_id: &str) -> Result<Option<Option<String>>, CoreError> {
        self.effects.hold(message_id).await
    }

    async fn journal(&mut self, input: &InputState) -> Result<Journal, CoreError> {
        let snapshot = self.pass.view.snapshot(None, 1).await.map_err(view_error)?;
        let (Some(head), Some(mut cursor)) = (snapshot["last_sequence"].as_i64(), input.cursor)
        else {
            return Ok(Journal::Unreadable);
        };
        let (message, event) = (
            input.intake_message().unwrap_or_default(),
            input.intake_event().unwrap_or_default(),
        );
        for _ in 0..HEAD_CHECK_PAGES {
            if head <= cursor {
                return Ok(Journal::CaughtUp);
            }
            let events = self
                .pass
                .view
                .events(cursor, 100)
                .await
                .map_err(view_error)?;
            let Some(last) = events.last().and_then(|e| e["sequence"].as_i64()) else {
                return Ok(Journal::Unreadable);
            };
            if !view::matching_run_ids(&events, message, event).is_empty() {
                return Ok(Journal::Behind);
            }
            cursor = last;
        }
        Ok(if head <= cursor {
            Journal::CaughtUp
        } else {
            Journal::Behind
        })
    }

    async fn settings(&mut self) -> Result<Value, CoreError> {
        self.effects.settings().await
    }

    async fn release_recorded(&mut self, run_id: &str) -> bool {
        self.effects.release_recorded(run_id).await
    }

    async fn progress_outcome(
        &mut self,
        input: &InputState,
        payload: &str,
    ) -> Option<Option<String>> {
        self.pass
            .ledger
            .progress_outcome(&input.remote_id, payload)
            .map(|outcome| outcome.map(str::to_owned))
    }

    async fn blocking_export(&mut self, input: &InputState) -> bool {
        final_export(self.pass.ledger, &input.remote_id)
    }

    async fn timer_row(
        &mut self,
        after: i64,
        message_id: &str,
    ) -> Result<Option<TimerRow>, CoreError> {
        let page = self
            .pass
            .view
            .timer_inputs(after, 1, true)
            .await
            .map_err(view_error)?;
        let rows: Vec<&Value> = page["inputs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|row| row["message_id"] == message_id)
            .collect();
        let [row] = rows.as_slice() else {
            return Ok(None);
        };
        Ok(Some(TimerRow {
            event_id: row["event_id"].as_str().unwrap_or_default().to_owned(),
            held: row["held"].as_bool().unwrap_or(false),
            cut_retry_pending: row["cut_retry_pending"] == true,
            window: row["window"].as_str().map(str::to_owned),
        }))
    }

    async fn retire(&mut self, message_id: &str, body: &Value) -> Result<Value, CoreError> {
        self.effects.retire(message_id, body).await
    }

    async fn closable(&mut self, message_id: &str) -> Result<bool, CoreError> {
        self.effects.closable(message_id).await
    }

    async fn switch_history(&mut self) -> Vec<Value> {
        self.effects.switch_history().await
    }

    async fn switch_model(&mut self, args: &[String]) {
        self.effects.switch_model(args).await;
    }

    fn switch_pending(&self) -> bool {
        self.effects.switch_pending()
    }

    fn save_switch_plan(&mut self, plan: &Value) {
        self.effects.save_switch_plan(plan);
    }

    async fn stored_switch_plan(&mut self) -> Option<Value> {
        self.effects.stored_switch_plan().await
    }

    async fn deep_status(&mut self, run_id: &str) -> Result<Option<Value>, CoreError> {
        self.pass
            .view
            .execution(run_id, false)
            .await
            .map_err(view_error)
    }

    async fn steering(&mut self, _request_key: &str) -> Result<Option<Value>, CoreError> {
        // Core-owned bindings do not auto-steer: no steer is ever pending.
        Ok(None)
    }

    async fn claim_model_alert(&mut self, model: &str, now: f64) -> bool {
        let alerts = &mut self.state.alerts;
        alerts.retain(|_, at| *at > now - crate::whatsapp::egress::recovery::ALERT_COOLDOWN_S);
        if alerts.contains_key(model) {
            return false;
        }
        alerts.insert(model.to_owned(), now);
        true
    }

    async fn reserve_model_recovery(&mut self, window_id: &str) -> bool {
        self.state.reserved.insert(window_id.to_owned())
    }

    async fn row(&mut self, remote_id: &str) -> Option<InputState> {
        self.state
            .rows
            .iter()
            .find(|r| r.remote_id == remote_id)
            .cloned()
    }

    async fn rows_behind(&mut self, remote_id: &str) -> Vec<InputState> {
        let Some(at) = self
            .state
            .rows
            .iter()
            .position(|r| r.remote_id == remote_id)
        else {
            return Vec::new();
        };
        self.state.rows[at + 1..]
            .iter()
            .filter(|r| r.phase != "completed" || r.held_carry_of.is_some())
            .take(64)
            .cloned()
            .collect()
    }

    async fn save_row(&mut self, row: InputState) {
        if let Some(found) = self
            .state
            .rows
            .iter_mut()
            .find(|r| r.remote_id == row.remote_id)
        {
            *found = row;
        }
    }

    async fn fast_watch_open(&mut self, _remote_id: &str) -> bool {
        false
    }
}
