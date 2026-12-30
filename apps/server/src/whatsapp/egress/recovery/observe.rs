//! One serial pass over an admitted input whose answer is not accepted yet.
//!
//! Port of `foreground.drive` around the tail of `Worker.observe`: the timer
//! without a Deep run, model recovery, the provider policy notice, the
//! deadline, release and server continuation, an ended Deep run (with the
//! softened notice after delivered progress) and an input whose window ended
//! before any run started.

use super::export::{run_identity, Notice, NoticeValue, Refuse};
use super::recover::{Hold, Started};
use super::state::{object, InputState};
use super::{
    carry, field, int, text, token, CoreView, Flow, Pass, Stop, DEADLINE_SLACK_MS,
    DEADLINE_STOP_PHASES, DEEP_TERMINAL_PHASES, ORPHAN_GRACE_S, PROGRESS_REPORT_WAIT_S,
};
use crate::whatsapp::egress::notices::{render, Continuation, Lang, Template, Value as Fmt};
use crate::whatsapp::egress::text::py_strip;
use serde_json::{json, Value};
use std::collections::BTreeSet;

/// What the pass observed for the input: its own Deep status and run IDs.
#[derive(Clone, Debug, Default)]
pub struct Observation {
    /// The status of the input's own Deep run, if Core reports one.
    pub deep: Option<Value>,
    /// Every run ID matched to the input's source so far.
    pub ids: BTreeSet<String>,
    /// The journal read reached Core's head.
    pub caught_up: bool,
}

/// The result of one pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Already closed; never stepped again.
    Completed,
    /// Waiting for Core admission (no window yet).
    Unadmitted,
    /// Decided or waiting this pass.
    Handled,
    /// Nothing decided here; the acceptance path continues.
    Open,
    /// Closed with one notice.
    Refused(String),
    /// A transient Core failure: the same pass runs again.
    Transient,
    /// A definite Core refusal: closed with one notice.
    Upstream(String),
    /// A legacy blocked row closed with one notice.
    Blocked,
}

/// Keys dropped when an input is sent again as a new turn (`worker.RESET_KEYS`).
pub(crate) fn reset(data: &mut InputState) {
    data.intake = None;
    data.cursor = None;
    data.window = None;
    data.window_request = None;
    data.matched_runs = None;
    data.accepted = None;
    data.deep_accept_request = None;
    data.admitted_at = None;
    data.transport_activity = None;
    data.deep_stop_seen_ms = None;
    data.progress_report_wait_since = None;
}

impl<C: CoreView> Pass<'_, C> {
    /// `foreground.drive` of one input.
    pub async fn drive(&mut self, data: &mut InputState, seen: &Observation) -> Outcome {
        if data.phase == "completed" {
            return Outcome::Completed;
        }
        let original = data.clone();
        self.saved = None;
        if data.window.is_some() {
            data.matched_runs = Some(seen.ids.iter().cloned().collect());
            self.save(data);
        }
        let outcome = self.step(data, seen).await;
        *data = self.saved.take().unwrap_or(original);
        outcome
    }

    /// One pass after the matched runs are saved.
    async fn step(&mut self, data: &mut InputState, seen: &Observation) -> Outcome {
        if super::truthy(data.blocked.as_ref()) {
            let reason = match &data.blocked {
                Some(Value::String(reason)) => reason.clone(),
                Some(other) => other.to_string(),
                None => String::new(),
            };
            self.refuse(data, &reason, Refuse::default()).await;
            return Outcome::Blocked;
        }
        if data.window.is_none() {
            return Outcome::Unadmitted;
        }
        let timer = data.timer();
        match self.tail(data, seen).await {
            Ok(true) => Outcome::Handled,
            Ok(false) => Outcome::Open,
            Err(Stop::Refused(reason)) => {
                let how = Refuse {
                    alert: timer,
                    ..Refuse::default()
                };
                self.refuse(data, &reason, how).await;
                Outcome::Refused(reason)
            }
            Err(Stop::Core(error)) if error.transient() => Outcome::Transient,
            Err(Stop::Core(error)) => {
                let reason = error.refusal_reason();
                let how = Refuse {
                    alert: timer,
                    ..Refuse::default()
                };
                self.refuse(data, &reason, how).await;
                Outcome::Upstream(reason)
            }
        }
    }

    /// `Worker.observe` from the timer check to `refuse_orphaned`.
    async fn tail(&mut self, data: &mut InputState, seen: &Observation) -> Flow<bool> {
        let deep = seen.deep.as_ref();
        if data.timer() && self.timer_without_deep(data, deep, seen.caught_up).await? {
            return Ok(true);
        }
        if self
            .model_unavailable(data, deep, &seen.ids, seen.caught_up)
            .await?
        {
            return Ok(true);
        }
        if let Some(notice) = policy_notice(deep, &seen.ids) {
            let how = Refuse {
                alert: data.timer(),
                notice: Some(notice),
                alert_model: None,
            };
            self.refuse(data, "provider_policy_refusal", how).await;
            return Ok(true);
        }
        data.accepted.get_or_insert_with(|| json!({}));
        if self.continue_after_deadline(data, deep, &seen.ids).await? {
            return Ok(true);
        }
        if self
            .deep_terminal(data, deep, &seen.ids, seen.caught_up)
            .await?
        {
            return Ok(true);
        }
        self.refuse_orphaned(data, &seen.ids, seen.caught_up).await
    }

    /// `Worker.timer_without_deep`: True to keep waiting.
    async fn timer_without_deep(
        &mut self,
        data: &mut InputState,
        deep: Option<&Value>,
        caught_up: bool,
    ) -> Flow<bool> {
        if deep.is_some_and(Value::is_object) {
            data.deep_missing_since = None;
            return Ok(false);
        }
        let now = self.now;
        let since = self.since(data, |d| &mut d.deep_missing_since);
        if !caught_up || now - since < ORPHAN_GRACE_S {
            return Ok(true);
        }
        let current = self.core.window().await?;
        if current.is_some_and(|w| w.state.as_deref() != Some("closed")) {
            return Ok(true);
        }
        if self.retry_wait(data).await? {
            data.deep_missing_since = Some(now);
            if !matches!(
                data.phase.as_str(),
                "waiting_for_cut_release" | "waiting_for_timer_retry"
            ) {
                data.phase = "waiting_for_timer_retry".into();
            }
            self.save(data);
            return Ok(true);
        }
        if self.never_runs(data).await? {
            self.finish_silently(data, "held").await;
            return Ok(true);
        }
        self.recover(data, "timer_window_ended_without_run", Started::No)
            .await
    }

    /// `timer_cut_hold.never_runs`: listed held, but no Stop holds it.
    async fn never_runs(&mut self, data: &InputState) -> Flow<bool> {
        let (Some(sequence), Some(message)) = (data.intake_sequence(), data.intake_message())
        else {
            return Ok(false);
        };
        let row = self.core.timer_row(sequence - 1, message).await?;
        Ok(row.is_some_and(|row| row.held) && self.hold_row(data).await? == Hold::NotHeld)
    }

    /// `timer_cut_hold.retry_wait`: Core queued the occurrence again.
    async fn retry_wait(&mut self, data: &InputState) -> Flow<bool> {
        let (Some(sequence), Some(message)) = (data.intake_sequence(), data.intake_message())
        else {
            return Ok(false);
        };
        let Some(row) = self.core.timer_row(sequence - 1, message).await? else {
            return Ok(false);
        };
        if Some(row.event_id.as_str()) != data.intake_event() {
            return Ok(false);
        }
        if row.held && row.cut_retry_pending {
            // A release cut's hold of the retry: its wait (timer_cut_hold.waits)
            // keeps the occurrence open.
            return Ok(true);
        }
        Ok(row.window.as_deref() == Some("queued"))
    }

    /// `Worker.deep_terminal`: settle an ended Deep run, or a window that
    /// ended before the input's Deep started.
    async fn deep_terminal(
        &mut self,
        data: &mut InputState,
        deep: Option<&Value>,
        ids: &BTreeSet<String>,
        caught_up: bool,
    ) -> Flow<bool> {
        if data.accepted_deep() {
            return Ok(false);
        }
        let (reason, started) = if let Some(deep) = own(deep, ids) {
            let phase = text(Some(deep), "phase").unwrap_or_default();
            if !DEEP_TERMINAL_PHASES.contains(&phase) {
                data.deep_missing_since = None;
                return Ok(false);
            }
            if !caught_up {
                return Ok(true);
            }
            let mut reason = format!("deep_run_{phase}");
            if let Some(class) = text(field(Some(deep), "failure"), "class").filter(|c| {
                (1..=32).contains(&c.len())
                    && c.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
            }) {
                reason = format!("{reason}:{class}");
            }
            note_cause(data, deep);
            (reason, true)
        } else if data.timer() {
            return Ok(false);
        } else if !ids.is_empty() {
            let now = self.now;
            let since = self.since(data, |d| &mut d.deep_missing_since);
            if now - since < ORPHAN_GRACE_S || !caught_up || !self.window_ended(data).await? {
                return Ok(false);
            }
            ("window_ended_without_deep".to_owned(), false)
        } else {
            return Ok(false);
        };
        if started {
            if let Some(deep) = deep {
                if self.answered_by_progress(data, deep).await? {
                    return Ok(true);
                }
            }
        }
        let started = if started { Started::Yes } else { Started::No };
        self.recover(data, &reason, started).await
    }

    /// `Worker.answered_by_progress`: the ended run's last progress reached
    /// the chat, so the input closes with the softened notice.
    async fn answered_by_progress(&mut self, data: &mut InputState, deep: &Value) -> Flow<bool> {
        if data.timer() {
            return Ok(false);
        }
        let Some(payload) =
            text(field(Some(deep), "progress"), "payload_id").filter(|p| !p.is_empty())
        else {
            return Ok(false);
        };
        let outcome = self.core.progress_outcome(data, payload).await;
        match outcome {
            Some(None) => {
                let now = self.now;
                let since = self.since(data, |d| &mut d.progress_report_wait_since);
                Ok(now - since < PROGRESS_REPORT_WAIT_S)
            }
            Some(Some(outcome)) if outcome == "delivered" => {
                let how = Refuse {
                    notice: Some(Notice::template(Template::StoppedAfterAnswer)),
                    ..Refuse::default()
                };
                self.refuse(data, "answered_by_progress", how).await;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// `Worker.window_ended`: closed or retiring, past its work deadline,
    /// replaced, or gone.
    pub(crate) async fn window_ended(&mut self, data: &InputState) -> Flow<bool> {
        let own = data.own_window().map(str::to_owned);
        let Some(current) = self.core.window().await? else {
            return Ok(true);
        };
        if own.is_some() && current.window_id != own {
            return Ok(true);
        }
        let state = current.state.as_deref();
        if matches!(state, Some("retiring" | "closed")) {
            return Ok(true);
        }
        Ok(state == Some("active")
            && current
                .work_deadline_ms
                .is_some_and(|deadline| (deadline as f64) <= self.now * 1000.0))
    }

    /// `Worker.refuse_orphaned`: an admitted input whose window ended
    /// before any run of it started.
    async fn refuse_orphaned(
        &mut self,
        data: &mut InputState,
        ids: &BTreeSet<String>,
        caught_up: bool,
    ) -> Flow<bool> {
        if !ids.is_empty() || data.timer() || data.window.is_none() {
            return Ok(false);
        }
        if !caught_up {
            if data.unstarted_since.take().is_some() {
                self.save(data);
            }
            return Ok(true);
        }
        let now = self.now;
        let since = self.since(data, |d| &mut d.unstarted_since);
        if now - since < ORPHAN_GRACE_S || !self.window_ended(data).await? {
            return Ok(false);
        }
        self.recover(data, "window_setup_failed", Started::No).await
    }

    /// `Worker.deadline_stopped`: the work deadline had passed when the stop
    /// was first seen.
    async fn deadline_stopped(&mut self, data: &InputState) -> Flow<bool> {
        let own = data.own_window().map(str::to_owned);
        let Some(current) = self.core.window().await? else {
            return Ok(false);
        };
        if own.is_some() && current.window_id != own {
            return Ok(false);
        }
        Ok(matches!(
            current.state.as_deref(),
            Some("active" | "retiring" | "closed")
        ) && match (current.work_deadline_ms, data.deep_stop_seen_ms) {
            (Some(deadline), Some(seen)) => deadline <= seen + DEADLINE_SLACK_MS,
            _ => false,
        })
    }

    /// `Worker.own_window_state_now`: the state of the input's own window
    /// when it is the current one.
    pub(crate) async fn own_window_state_now(
        &mut self,
        data: &InputState,
    ) -> Result<Option<String>, super::CoreError> {
        let own = data.own_window().map(str::to_owned);
        let current = self.core.window().await?;
        match (own, current) {
            (Some(own), Some(current)) if current.window_id.as_deref() == Some(own.as_str()) => {
                Ok(current.state)
            }
            _ => Ok(None),
        }
    }

    /// `Worker.server_interrupted`: the window was (or is) in reconciliation.
    async fn server_interrupted(&mut self, data: &InputState) -> Flow<bool> {
        if data.stop_window_state.as_ref().and_then(Option::as_deref)
            == Some("reconciliation_required")
        {
            return Ok(true);
        }
        Ok(self.own_window_state_now(data).await?.as_deref() == Some("reconciliation_required"))
    }

    /// `Worker.continue_after_deadline`: re-queue the input when a window
    /// deadline, a Root-recorded release or a server interruption stopped its
    /// Deep turn: once, but after every release that cut it (each cut run has
    /// its own record and its own continuation). True when re-queued (or waiting for the
    /// stopped turn's window to close).
    async fn continue_after_deadline(
        &mut self,
        data: &mut InputState,
        deep: Option<&Value>,
        ids: &BTreeSet<String>,
    ) -> Flow<bool> {
        let Some(deep) = own(deep, ids) else {
            return Ok(false);
        };
        if data.accepted_deep()
            || data.timer()
            || !DEADLINE_STOP_PHASES.contains(&text(Some(deep), "phase").unwrap_or_default())
        {
            return Ok(false);
        }
        let run = text(Some(deep), "run_id").unwrap_or_default().to_owned();
        let released = self.binding.release_interruptions && self.core.release_recorded(&run).await;
        if !released && (data.continued() || data.readmitted()) {
            return Ok(false);
        }
        if data.deep_stop_seen_ms.is_none() {
            data.deep_stop_seen_ms = Some(self.now_ms());
            data.stop_window_state = Some(self.own_window_state_now(data).await?);
            self.save(data);
        }
        let mut server = false;
        if !released && !self.deadline_stopped(data).await? {
            if !self.server_interrupted(data).await? {
                return Ok(false);
            }
            server = true;
        }
        let guard = self.freeze(deep).await?;
        let carried = if released {
            match self.collect(data, deep).await? {
                Some(rows) => rows,
                None => return Ok(true),
            }
        } else {
            Vec::new()
        };
        let mut text = data.turn_text();
        for prefix in [
            super::RELEASE_PREFIX,
            super::SERVER_PREFIX,
            super::CONTINUE_PREFIX,
        ] {
            // The turn that is cut now continued an earlier one.
            if let Some(rest) = text.strip_prefix(prefix) {
                text = rest.to_owned();
            }
        }
        let text = self.group_carry(data, text).await;
        let text = self.steer_carry(data, text).await;
        let text = carry::text(text, &carried);
        let previous = data.intake_message().map(str::to_owned);
        reset(data);
        let mut continued = object([
            ("previous_message_id", json!(previous)),
            ("at", json!(self.now)),
        ]);
        let (prefix, kind) = if released {
            continued["cause"] = json!("release");
            (super::RELEASE_PREFIX, Continuation::Release)
        } else if server {
            continued["cause"] = json!("server_error");
            (super::SERVER_PREFIX, Continuation::ServerError)
        } else {
            (super::CONTINUE_PREFIX, Continuation::Deadline)
        };
        data.intake_text = Some(format!("{prefix}{text}"));
        data.phase = "queued".into();
        data.queued_at = Some(self.now);
        data.continued = Some(continued);
        data.continuation_guard = Some(guard);
        self.continue_notice(data, kind, Some(run_identity(Some(deep))), carried)
            .await;
        Ok(true)
    }

    /// `continuation_guard.freeze`: the stopped run's provider lineage.
    async fn freeze(&mut self, deep: &Value) -> Flow<Value> {
        let models = field(Some(deep), "models").filter(|m| m.is_object());
        let provider = text(models, "provider")
            .filter(|p| matches!(*p, "codex" | "claude"))
            .ok_or_else(|| Stop::Refused("continuation_lineage_unknown".into()))?
            .to_owned();
        let settings = self.core.settings().await?;
        if text(Some(&settings), "provider") != Some(provider.as_str()) {
            return Err(Stop::Refused("continuation_provider_changed".into()));
        }
        let generation = int(field(Some(&settings), "provider_generation"))
            .filter(|g| (0..9_007_199_254_740_992).contains(g))
            .ok_or_else(|| Stop::Refused("continuation_lineage_unknown".into()))?;
        Ok(json!({
            "provider": provider, "provider_generation": generation, "source_run_id": deep["run_id"],
        }))
    }

    /// `auto_steer.carry`: messages steered into the stopped turn ride along.
    pub(crate) async fn steer_carry(&mut self, head: &InputState, text: String) -> String {
        let mut texts = Vec::new();
        for remote_id in head.steered_ids() {
            if let Some(row) = self.core.row(&remote_id).await {
                if row.text.as_deref().is_some_and(|t| !py_strip(t).is_empty()) {
                    texts.push(row.compose());
                }
            }
        }
        if texts.is_empty() {
            return text;
        }
        format!(
            "{text}\n\n[Messages the owner added to the previous turn while it was running:]\n\n{}",
            texts.join("\n\n")
        )
    }

    /// `deep_group.carry`: a grouped turn continues with every grouped message.
    pub(crate) async fn group_carry(&mut self, head: &InputState, text: String) -> String {
        let mut items = vec![text.clone()];
        for remote_id in head.grouped_ids() {
            let Some(row) = self.core.row(&remote_id).await else {
                continue;
            };
            let has_intake = row.intake_text.as_deref().is_some_and(|t| !t.is_empty());
            if has_intake || row.text.as_deref().is_some_and(|t| !py_strip(t).is_empty()) {
                items.push(row.turn_text());
            }
        }
        if items.len() == 1 {
            return text;
        }
        let mut out = format!(
            "[{} owner messages were answered together by the stopped turn and continue together. \
             Answer every numbered item explicitly in this one reply, in order.]",
            items.len()
        );
        for (index, item) in items.iter().enumerate() {
            out.push_str(&format!("\n\n{}. {item}", index + 1));
        }
        out
    }
}

/// The status when it is the input's own run.
pub(crate) fn own<'v>(deep: Option<&'v Value>, ids: &BTreeSet<String>) -> Option<&'v Value> {
    deep.filter(|d| text(Some(d), "run_id").is_some_and(|run| ids.contains(run)))
}

/// `failure_cause.note`: keep the capacity cause of this exact run.
fn note_cause(data: &mut InputState, status: &Value) {
    let run = field(Some(status), "run_id")
        .cloned()
        .unwrap_or(Value::Null);
    let class = text(field(Some(status), "failure"), "class");
    let provider = text(field(Some(status), "models"), "provider");
    let capacity =
        class == Some("capacity") || (class == Some("provider") && provider == Some("codex"));
    if capacity {
        data.deep_failure_cause = Some(json!({"cause": "model_capacity", "run_id": run}));
    } else if super::truthy(data.deep_failure_cause.as_ref())
        && field(data.deep_failure_cause.as_ref(), "run_id") != Some(&run)
    {
        data.deep_failure_cause = None;
    }
}

/// `policy_refusal.notice`: a closed policy failure of the input's own run.
pub fn policy_notice(status: Option<&Value>, ids: &BTreeSet<String>) -> Option<Notice> {
    let status = own(status, ids)?;
    if !matches!(text(Some(status), "phase"), Some("failed" | "cancelled"))
        || text(field(Some(status), "failure"), "class") != Some("policy")
    {
        return None;
    }
    let models = field(Some(status), "models").filter(|m| m.is_object());
    let model = token(field(models, "refused_model"))
        .or(token(field(models, "resolved_model")))
        .unwrap_or("unreported")
        .to_owned();
    let shown = if model == "unreported" {
        "unreported model".to_owned()
    } else {
        model.clone()
    };
    Some(Notice {
        text: Some(render(
            Lang::En,
            Template::Policy,
            &[("model", Fmt::Str(&shown))],
        )),
        template: Some((
            Template::Policy,
            vec![("model".to_owned(), NoticeValue::Str(shown))],
        )),
        model: Some(model),
        provider: token(field(models, "provider")).map(str::to_owned),
    })
}
