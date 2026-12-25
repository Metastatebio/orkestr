//! An input's attempt ended for good: retry it with backoff, or close it.
//!
//! Port of `recovery.recover`. A stranded input is admitted again only when
//! Core proves that nothing of the original ran or can still run (the
//! original is retired first); a started run, a timer, a continued input or
//! an existing final is never retried and closes with one notice.

use super::observe::reset;
use super::state::{object, InputState};
use super::{
    field, int, text, CoreView, Flow, Journal, Pass, Stop, ENDED_CONFIRM_S,
    LEGACY_CONTINUED_MARGIN_S, MAX_AGE_S, RELEASE_HOLD_WAIT_S, RETIRE_WAIT_S, RETRY_BACKOFF_S,
};
use crate::whatsapp::egress::notices::RELEASE_UNANSWERED;
use serde_json::{json, Value};

/// Whether a Deep run of the input exists or may have acted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Started {
    Yes,
    No,
}

/// `recovery.held`: whether an owner stop holds the input's Core message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Hold {
    /// Held at the Stop boundary of this run (when Core names it).
    Held(Option<String>),
    NotHeld,
    Unknown,
}

/// `recovery.queued_for`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WindowRequest {
    Queued,
    NotQueued,
    Unknown,
}

/// `recovery.own_window_state`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WindowState {
    ReconciliationRequired,
    Live,
    SuccessorOpen,
    SuccessorQueued,
    Ended,
}

impl WindowState {
    fn name(self) -> &'static str {
        match self {
            Self::ReconciliationRequired => "reconciliation_required",
            Self::Live => "live",
            Self::SuccessorOpen => "successor_open",
            Self::SuccessorQueued => "successor_queued",
            Self::Ended => "ended",
        }
    }
}

/// `recovery.arrival`: the original arrival, conservative for legacy rows.
pub(crate) fn arrival(data: &InputState) -> Option<f64> {
    if data.arrived_at.is_some() {
        return data.arrived_at;
    }
    let continued_at = field(data.continued.as_ref(), "at").and_then(Value::as_f64);
    let earliest = [data.queued_at, data.admitted_at, continued_at]
        .into_iter()
        .flatten()
        .reduce(f64::min)?;
    Some(
        earliest
            - if data.continued() {
                LEGACY_CONTINUED_MARGIN_S
            } else {
                0.0
            },
    )
}

/// `recovery.too_old`.
pub(crate) fn too_old(data: &InputState, now: f64) -> bool {
    arrival(data).is_none_or(|since| now - since >= MAX_AGE_S)
}

/// `recovery.readmissions`: re-admissions the input already had.
fn readmissions(data: &InputState) -> usize {
    if !data.readmitted() {
        return 0;
    }
    int(field(data.readmitted.as_ref(), "attempt"))
        .filter(|attempt| *attempt > 0)
        .map_or(1, |attempt| attempt as usize)
}

/// `release_interruption.RUN_NAME`.
fn run_name(run: &str) -> bool {
    let mut chars = run.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && run.len() <= 64
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '-')
}

impl<C: CoreView> Pass<'_, C> {
    /// `release_interruption.recorded` for this binding.
    pub(crate) async fn released(&mut self, run: Option<&str>) -> bool {
        match run {
            Some(run) if self.binding.release_interruptions && run_name(run) => {
                self.core.release_recorded(run).await
            }
            _ => false,
        }
    }

    /// `recovery.recover`: True when handled (retried, briefly waiting or
    /// settled); a refusal closes the input with one notice.
    pub(crate) async fn recover(
        &mut self,
        data: &mut InputState,
        reason: &str,
        started: Started,
    ) -> Flow<bool> {
        let now = self.now;
        let refused = || Err(Stop::Refused(reason.to_owned()));
        if too_old(data, now) {
            self.finish_silently(data, "suppressed").await;
            return Ok(true);
        }
        let timer = data.timer();
        let hold = if timer {
            Hold::NotHeld
        } else {
            self.hold_row(data).await?
        };
        if let Hold::Held(boundary) = hold {
            if self.released(boundary.as_deref()).await {
                return self.recover_release_hold(data, reason, started).await;
            }
            self.finish_silently(data, "held").await;
            return Ok(true);
        }
        if started == Started::Yes || (data.arrived_at.is_none() && !timer) {
            data.retry_withheld = Some(
                if started == Started::Yes {
                    "run_started"
                } else {
                    "pre_upgrade_row"
                }
                .into(),
            );
            return refused();
        }
        if timer || data.continued() || self.core.blocking_export(data).await {
            return refused();
        }
        let done = readmissions(data);
        if done >= RETRY_BACKOFF_S.len() {
            if reason == "window_setup_failed" {
                let since = arrival(data).unwrap_or(now);
                let minutes = (((now - since) / 60.0).floor() as i64).max(1);
                data.setup_retries_exhausted =
                    Some(json!({"attempts": done + 1, "minutes": minutes}));
            }
            return refused();
        }
        if done > 0 {
            let due = match data.retry_due_at {
                Some(due) => due,
                None => {
                    let due = now + RETRY_BACKOFF_S[done];
                    data.retry_due_at = Some(due);
                    self.save(data);
                    due
                }
            };
            if now < due {
                return Ok(true);
            }
        }
        match self.core.journal(data).await? {
            Journal::Unreadable => return self.wait_or_close(data, reason, "journal_unreadable"),
            Journal::Behind => {
                if data.journal_behind_logged != Some(true) {
                    data.journal_behind_logged = Some(true);
                    self.save(data);
                }
                return Ok(true);
            }
            Journal::CaughtUp => {}
        }
        let state = self.own_window_state(data).await?;
        match state {
            WindowState::SuccessorOpen => {
                data.ended_seen_at = None;
                if self.released_input_retired(data).await? {
                    self.readmit(data, "automatic", reason).await;
                    return Ok(true);
                }
                return self.wait_or_close(data, reason, state.name());
            }
            WindowState::SuccessorQueued | WindowState::ReconciliationRequired => {
                data.ended_seen_at = None;
                return self.wait_or_close(data, reason, state.name());
            }
            WindowState::Live => return refused(),
            WindowState::Ended => {}
        }
        let seen = self.since(data, |d| &mut d.ended_seen_at);
        if now - seen < ENDED_CONFIRM_S {
            return Ok(true);
        }
        let runs = data.matched_runs.as_ref().is_some_and(|r| !r.is_empty());
        if runs || self.held(data).await? != Hold::NotHeld {
            data.retry_withheld = Some(if runs { "run_exists" } else { "hold_unknown" }.into());
            return refused();
        }
        if !self.retire_original(data).await? {
            return self.wait_or_close(data, reason, "retire_refused");
        }
        self.readmit(data, "automatic", reason).await;
        Ok(true)
    }

    /// `recovery.recover_release_hold`: a release cut held the input. Core
    /// puts it back in line within minutes (`cut_release`). One that was in the
    /// closed window cannot run again: the chat is asked to send it again, but
    /// only once Core can prove that the original never runs.
    async fn recover_release_hold(
        &mut self,
        data: &mut InputState,
        reason: &str,
        started: Started,
    ) -> Flow<bool> {
        if started == Started::Yes {
            data.retry_withheld = Some("run_started".into());
            return Err(Stop::Refused(reason.to_owned()));
        }
        let since = self.since(data, |d| &mut d.retry_wait_since);
        if self.now - since < RELEASE_HOLD_WAIT_S {
            return Ok(true);
        }
        if self.queued_for(data).await? == WindowRequest::NotQueued {
            let Some(message) = data.intake_message().map(str::to_owned) else {
                return Err(Stop::Refused(reason.to_owned()));
            };
            match self.core.closable(&message).await {
                Ok(true) => return Err(Stop::Refused(RELEASE_UNANSWERED.to_owned())),
                Err(error) if error.transient() => return Err(Stop::Core(error)),
                Ok(false) | Err(_) => {}
            }
        }
        if self.now - since >= RETIRE_WAIT_S {
            // It may still run: the notice must not ask for it again.
            data.retry_withheld = Some("core_owns_input".into());
        }
        self.wait_or_close(data, reason, "release_hold")
    }

    /// `recovery.wait_or_close`: wait while Core may still run the input
    /// itself, at most `RETIRE_WAIT_S`, then close it.
    fn wait_or_close(&mut self, data: &mut InputState, reason: &str, _why: &str) -> Flow<bool> {
        let since = self.since(data, |d| &mut d.retry_wait_since);
        if self.now - since < RETIRE_WAIT_S {
            return Ok(true);
        }
        Err(Stop::Refused(reason.to_owned()))
    }

    /// `recovery.hold_row`.
    pub(crate) async fn hold_row(&mut self, data: &InputState) -> Flow<Hold> {
        let Some(message) = data.intake_message().filter(|m| !m.is_empty()) else {
            return Ok(Hold::NotHeld);
        };
        match self.core.hold(message).await {
            Ok(Some(boundary)) => Ok(Hold::Held(boundary)),
            Ok(None) => Ok(Hold::NotHeld),
            Err(error) if error.transient() => Err(Stop::Core(error)),
            Err(_) => Ok(Hold::Unknown),
        }
    }

    async fn held(&mut self, data: &InputState) -> Flow<Hold> {
        self.hold_row(data).await
    }

    /// `recovery.queued_for`: a window request for the input's own event
    /// waits in Core's window queue.
    pub(crate) async fn queued_for(&mut self, data: &InputState) -> Flow<WindowRequest> {
        let Some(event) = data.intake_event().filter(|e| !e.is_empty()) else {
            return Ok(WindowRequest::NotQueued);
        };
        match self.core.queued_events().await {
            Ok(events) if events.iter().any(|e| e == event) => Ok(WindowRequest::Queued),
            Ok(_) => Ok(WindowRequest::NotQueued),
            Err(error) if error.transient() => Err(Stop::Core(error)),
            Err(error) if error.status == Some(404) => Ok(WindowRequest::NotQueued),
            Err(_) => Ok(WindowRequest::Unknown),
        }
    }

    /// `recovery.own_window_state`.
    async fn own_window_state(&mut self, data: &InputState) -> Flow<WindowState> {
        let own = data.own_window().map(str::to_owned);
        let current = self.core.window().await?;
        if let Some(current) = &current {
            if current.state.as_deref() == Some("reconciliation_required")
                && (own.is_none() || current.window_id == own)
            {
                return Ok(WindowState::ReconciliationRequired);
            }
        }
        if !self.window_ended(data).await? {
            return Ok(WindowState::Live);
        }
        if let (Some(current), Some(_)) = (&current, &own) {
            if current.window_id != own
                && matches!(current.state.as_deref(), Some("opening" | "active"))
            {
                return Ok(WindowState::SuccessorOpen);
            }
        }
        if self.queued_for(data).await? != WindowRequest::NotQueued {
            return Ok(WindowState::SuccessorQueued);
        }
        Ok(WindowState::Ended)
    }

    /// `recovery.released_input_retired`.
    async fn released_input_retired(&mut self, data: &mut InputState) -> Flow<bool> {
        if data.matched_runs.as_ref().is_some_and(|r| !r.is_empty())
            || self.held(data).await? != Hold::NotHeld
        {
            return Ok(false);
        }
        if self.queued_for(data).await? != WindowRequest::NotQueued {
            return Ok(false);
        }
        self.retire_original(data).await
    }

    /// `recovery.retire_original`: True when Core retired the original.
    async fn retire_original(&mut self, data: &mut InputState) -> Flow<bool> {
        let Some(message) = data
            .intake_message()
            .filter(|m| !m.is_empty())
            .map(str::to_owned)
        else {
            return Ok(data.intake.is_none() && data.window.is_none());
        };
        match self
            .retire(&message, "adapter-readmit:", "adapter_readmit")
            .await?
        {
            Some(receipt) => {
                data.retired_original = Some(receipt);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// `recovery.retire`: retire one Core input through the owner route
    /// under `<prefix><message>`. The receipt, or None when Core refused.
    pub(crate) async fn retire(
        &mut self,
        message: &str,
        prefix: &str,
        reason: &str,
    ) -> Flow<Option<Value>> {
        let key: String = format!("{prefix}{message}").chars().take(128).collect();
        let body = json!({"request_key": key, "reason": reason});
        let value = match self.core.retire(message, &body).await {
            Ok(value) => value,
            Err(error) if error.transient() => return Err(Stop::Core(error)),
            Err(_) => return Ok(None),
        };
        if text(Some(&value), "message_id") != Some(message)
            || text(Some(&value), "state") != Some("retired")
        {
            return Ok(None);
        }
        let pick = |key: &str| field(Some(&value), key).cloned().unwrap_or(Value::Null);
        Ok(Some(object([
            ("retirement_id", pick("retirement_id")),
            ("message_id", pick("message_id")),
            ("event_id", pick("event_id")),
            ("retired_at_ms", pick("retired_at_ms")),
        ])))
    }

    /// `recovery.readmit`: the input becomes a fresh, unadmitted turn.
    pub(crate) async fn readmit(&mut self, data: &mut InputState, trigger: &str, reason: &str) {
        let previous = object([
            ("message_id", json!(data.intake_message())),
            ("event_id", json!(data.intake_event())),
            ("window_id", json!(data.own_window())),
            ("runs", json!(data.matched_runs.clone().unwrap_or_default())),
            ("phase", json!(data.phase)),
        ]);
        let attempt = readmissions(data) + 1;
        let mut record = object([
            ("at", json!(self.now)),
            ("trigger", json!(trigger)),
            ("reason", json!(reason)),
            ("previous", previous),
            ("attempt", json!(attempt)),
        ]);
        if data.readmitted() {
            let earlier = data.readmitted.clone().unwrap_or(Value::Null);
            data.readmissions.get_or_insert_with(Vec::new).push(earlier);
        }
        if data.continued() {
            record["continued"] = data.continued.take().unwrap_or(Value::Null);
        }
        data.continuation_guard = None;
        if !data.steered_ids().is_empty() {
            let text = data.turn_text();
            data.intake_text = Some(self.steer_carry(data, text).await);
        }
        if data.arrived_at.is_none() {
            data.arrived_at = arrival(data);
        }
        reset(data);
        data.deep_missing_since = None;
        data.unstarted_since = None;
        data.retry_wait_since = None;
        data.ended_seen_at = None;
        data.journal_behind_logged = None;
        data.retry_due_at = None;
        data.phase = "queued".into();
        data.queued_at = Some(self.now);
        data.readmitted = Some(record);
        self.save(data);
    }
}
