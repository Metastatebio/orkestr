//! What the in-run rules remember about one input between passes.
//!
//! The fields mirror the adapter's per-input record: the input's own facts
//! (origin, author, admission and arrival, phase, matched runs, journal
//! cursor) and the clocks and markers each rule keeps (the quiet-spell clock,
//! progress-note marks, update runs, scanned questions).

use super::run::RunIdentity;
use std::collections::BTreeMap;

/// The author roles of locally made requests (`ledger.LOCAL_ROLES`).
pub const LOCAL_ROLES: [&str; 3] = ["v1_owner", "v1_agent", "v1_external"];
/// The roles of a person waiting in the chat (`activity.HUMAN_ROLES`).
pub const HUMAN_ROLES: [&str; 2] = ["owner", "member"];

/// A snapshot held until it settles (`progress_hold`, `deep_updates` `held`).
#[derive(Clone, Debug, PartialEq)]
pub struct Hold {
    pub payload_id: String,
    pub since: f64,
    pub complete: bool,
}

/// The quiet-spell clock and status-line marks (`data.activity`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Activity {
    pub observed_at: Option<f64>,
    pub paused_s: Option<f64>,
    pub progress_at: Option<f64>,
    pub resumed_at: Option<f64>,
    pub payload_id: Option<String>,
    pub problem: bool,
    pub heartbeat_at: Option<f64>,
    pub heartbeats: i64,
    pub healthy_notices: i64,
    pub missing_notice_at: Option<f64>,
    pub match_lag_since: Option<f64>,
    pub match_lag_alerted: bool,
}

impl Activity {
    pub fn paused(&self) -> f64 {
        self.paused_s.unwrap_or(0.0)
    }
}

/// The last status read of the input's own Deep run (`transport_activity`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Transport {
    pub observed_at_ms: i64,
    pub deep_running: bool,
    /// The running run's identity, when it was verified.
    pub deep_identity: Option<RunIdentity>,
}

/// One run's `Update:` clock (`deep_updates.runs[run]`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UpdateRun {
    pub started_at: f64,
    pub sent_at: Option<f64>,
    pub sent: i64,
    pub digest: Option<String>,
    pub payload: Option<String>,
    pub examined: Option<String>,
    pub held: Option<Hold>,
}

/// `data.deep_updates`: present once any run of the input was noted.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Updates {
    pub runs: BTreeMap<String, UpdateRun>,
    pub digests: Vec<String>,
}

/// Question bookkeeping of the input.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Questions {
    /// Payloads exported as questions (`question_payloads`).
    pub payloads: Vec<String>,
    /// Normalized question texts (`question_texts`).
    pub texts: Vec<String>,
    /// Journal payloads already read (`questions_scanned`).
    pub scanned: Vec<String>,
    pub payload_cap_logged: bool,
    pub scan_cap_logged: bool,
}

/// The chat added a message to the running turn: its next text answers that.
#[derive(Clone, Debug, PartialEq)]
pub enum Added {
    Noticed,
    /// What the turn had last written before it.
    After(String),
}

/// One input of the binding.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct InputState {
    /// The input identity outputs are keyed by.
    pub id: String,
    /// `None` for chat input; `Some("timer")` for a timer occurrence.
    pub origin: Option<String>,
    /// The author role (`owner`, `member`, a local role) when known.
    pub role: Option<String>,
    /// `author.group_mirror is True`.
    pub group_mirror: bool,
    /// The timer occurrence record is present (`data.timer`).
    pub timer: bool,
    /// The input's own text (language of its notices).
    pub text: Option<String>,
    pub admitted_at: Option<f64>,
    /// `arrived_at`, else `queued_at`.
    pub arrived_at: Option<f64>,
    pub phase: Option<String>,
    /// `deep_final_ready_at`.
    pub final_ready_at: Option<f64>,
    /// Another final marker is set (`substantive_deep_final_prepared`,
    /// `deep_final_completion`, `settled`).
    pub final_marked: bool,
    pub absorbed: bool,
    pub refused: bool,
    pub blocked: bool,
    pub steered: bool,
    pub matched_runs: Vec<String>,
    pub cursor: i64,
    pub activity: Option<Activity>,
    pub transport: Option<Transport>,
    pub progress_seen: Vec<String>,
    pub progress_at: Option<f64>,
    pub progress_hold: Option<Hold>,
    pub added: Option<Added>,
    pub questions: Questions,
    pub updates: Option<Updates>,
}

impl InputState {
    pub fn completed(&self) -> bool {
        self.phase.as_deref() == Some("completed")
    }

    pub fn local(&self) -> bool {
        self.role
            .as_deref()
            .is_some_and(|role| LOCAL_ROLES.contains(&role))
    }

    pub fn human(&self) -> bool {
        self.role
            .as_deref()
            .is_some_and(|role| HUMAN_ROLES.contains(&role))
    }

    /// The input's final is ready or recorded (the flag half of
    /// `activity.has_final`, also `deep_updates.capture`'s guard).
    pub fn final_flagged(&self) -> bool {
        self.completed() || self.final_ready_at.is_some() || self.final_marked
    }

    pub fn activity(&mut self) -> &mut Activity {
        self.activity.get_or_insert_with(Activity::default)
    }

    /// `deep_updates.route`: `"input"` when the chat sees the input's own
    /// progress, `"copy"` when only a group copy reaches it, else none.
    pub fn update_route(&self) -> Option<Route> {
        match self.origin.as_deref() {
            None if self.human() => Some(Route::Input),
            None if self.local() && self.group_mirror => Some(Route::Copy),
            None => None,
            Some("timer") if self.timer => Some(Route::Copy),
            Some(_) => None,
        }
    }
}

/// Where an `Update:` line goes (`deep_updates.route`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Input,
    Copy,
}

/// An awaited web, thread-ask or internal answer whose progress notes the
/// chat gets (`web_watch` row).
#[derive(Clone, Debug, PartialEq)]
pub struct WebWatchState {
    pub watch: super::super::adapter_exports::Watch,
    pub since: f64,
    /// Payloads examined (`progress`).
    pub seen: Vec<String>,
    pub progress_at: Option<f64>,
    pub hold: Option<Hold>,
}
