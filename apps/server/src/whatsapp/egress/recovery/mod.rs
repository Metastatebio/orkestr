//! Decide what becomes of a WhatsApp input whose run ended without an
//! accepted answer: wait, retry it, continue it in a new turn, close it with
//! one notice, or settle it silently.
//!
//! Port of the adapter's recovery state machine: the observe tail of
//! `worker.py` (`timer_without_deep`, `continue_after_deadline`,
//! `deep_terminal`, `answered_by_progress`, `refuse_orphaned`), the policy
//! notice, `foreground.drive`, `recovery.recover`, `model_recovery`,
//! `held_carry.collect`, `Ledger.expire_stale` and the notice paths of
//! `auto_steer`. The decisions read Core through [`CoreView`]; the Core
//! mutations a decision depends on (input retirement, the model switch) go
//! through it as well, so every call happens in the adapter's order. The
//! notices it exports carry the adapter's export identity and the texts of
//! [`super::notices`]. The `egress/recovery.json` contract fixture, generated
//! from the pinned Python by `gen_recovery.py`, replays every timeline.

mod carry;
pub mod expiry;
pub mod export;
mod model;
pub mod observe;
mod recover;
pub mod state;
pub mod steer;
#[cfg(test)]
mod tests;

use super::notices::Lang;
use serde_json::Value;
pub use state::InputState;

/// `recovery.MAX_AGE_S`: an input older than this settles without a notice.
pub const MAX_AGE_S: f64 = 24.0 * 3600.0;
/// `recovery.LEGACY_CONTINUED_MARGIN_S`.
pub const LEGACY_CONTINUED_MARGIN_S: f64 = 5.0 * 3600.0;
/// `recovery.RETRY_BACKOFF_S`: the wait before automatic re-admission n+1.
pub const RETRY_BACKOFF_S: [f64; 4] = [0.0, 60.0, 120.0, 240.0];
/// `recovery.RETIRE_WAIT_S`: the longest wait while Core may still run it.
pub const RETIRE_WAIT_S: f64 = 600.0;
/// `recovery.RELEASE_HOLD_WAIT_S`: how long Core has to put an input a release
/// cut held back in line, above its own wait (`cut_release::RESUME_WAIT_MS`).
pub const RELEASE_HOLD_WAIT_S: f64 = 400.0;
/// `recovery.ENDED_CONFIRM_S`: "ended, no successor" holds this long.
pub const ENDED_CONFIRM_S: f64 = 30.0;
/// `worker.ORPHAN_GRACE_S`.
pub const ORPHAN_GRACE_S: f64 = 60.0;
/// `worker.DEADLINE_SLACK_MS`.
pub const DEADLINE_SLACK_MS: i64 = 30_000;
/// `worker.PROGRESS_REPORT_WAIT_S`.
pub const PROGRESS_REPORT_WAIT_S: f64 = 120.0;
/// `worker.DEEP_TERMINAL_PHASES`.
pub const DEEP_TERMINAL_PHASES: [&str; 6] = [
    "failed",
    "lost",
    "cancelled",
    "blocked",
    "stopped",
    "interrupted",
];
/// `worker.DEADLINE_STOP_PHASES`.
pub const DEADLINE_STOP_PHASES: [&str; 3] = ["cancelled", "stopped", "interrupted"];
/// `worker.CONTINUE_PREFIX`: model-facing text of a deadline continuation.
pub const CONTINUE_PREFIX: &str = "[The previous turn for this message reached its time limit \
and was stopped before it finished. Continue the same task from where it stopped; do not repeat \
steps that already succeeded.]\n\n";
/// `worker.RELEASE_PREFIX`.
pub const RELEASE_PREFIX: &str = "[The previous turn for this message was stopped by an Orkestr \
update before it finished. Continue the same task from where it stopped; do not repeat steps \
that already succeeded.]\n\n";
/// `worker.SERVER_PREFIX`.
pub const SERVER_PREFIX: &str = "[The previous turn for this message was interrupted by a \
server error before it finished. Continue the same task from where it stopped; check what \
already happened and do not repeat steps that already succeeded.]\n\n";
/// `model_recovery.CLOSE_WAIT_S`.
pub const CLOSE_WAIT_S: f64 = 150.0;
/// `model_recovery.COOLDOWN_S`: one model alert per chat and model per hour.
pub const ALERT_COOLDOWN_S: f64 = 3600.0;
/// `ledger.DEFAULT_MAX_INPUT_AGE_S`.
pub const DEFAULT_MAX_INPUT_AGE_S: f64 = 1800.0;
/// `worker.TRANSIENT_CODES`.
const TRANSIENT_CODES: [&str; 4] = [
    "transport_failed",
    "transport_outcome_unknown",
    "session_revoked",
    "window_reconciling",
];

/// The binding facts the decisions read.
#[derive(Clone, Debug, Default)]
pub struct Binding {
    /// The Core conversation of the binding.
    pub conversation: String,
    /// `fast_reply_policy == "owner_only"`: a role-less row is the owner.
    pub owner_only: bool,
    /// `registry.scrubs_paths` of the binding.
    pub scrub_paths: bool,
    /// Root-recorded release interruptions continue a stopped run.
    pub release_interruptions: bool,
    /// The chat language memory (`notices.remember`), oldest first.
    pub recent: Vec<Lang>,
}

/// A failed Core call, as the adapter's client reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoreError {
    pub code: String,
    pub status: Option<u16>,
}

impl CoreError {
    pub fn status(status: u16) -> Self {
        Self {
            code: "unexpected_status".into(),
            status: Some(status),
        }
    }

    pub fn code(code: &str) -> Self {
        Self {
            code: code.into(),
            status: None,
        }
    }

    /// `worker.transient`: retried with the same frozen request.
    pub fn transient(&self) -> bool {
        TRANSIENT_CODES.contains(&self.code.as_str())
            || (self.code == "unexpected_status"
                && self
                    .status
                    .is_some_and(|s| s >= 500 || matches!(s, 408 | 425 | 429)))
    }

    /// `worker.refusal_reason`.
    pub fn refusal_reason(&self) -> String {
        match self.status {
            Some(status) => format!("upstream_refused:{status}"),
            None => format!("upstream_refused:{}", self.code),
        }
    }
}

/// Why a decision stopped: a definite refusal (one notice) or a Core error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stop {
    Refused(String),
    Core(CoreError),
}

impl From<CoreError> for Stop {
    fn from(error: CoreError) -> Self {
        Self::Core(error)
    }
}

pub type Flow<T> = Result<T, Stop>;

/// `GET /window`: the conversation's current window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Window {
    pub window_id: Option<String>,
    pub state: Option<String>,
    pub work_deadline_ms: Option<i64>,
}

/// Whether unread run evidence of the input remains (`recovery.journal_caught_up`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Journal {
    CaughtUp,
    Behind,
    Unreadable,
}

/// One row of Core's timer-input listing (`timer_cut_hold.listed`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TimerRow {
    pub event_id: String,
    pub held: bool,
    pub cut_retry_pending: bool,
    pub window: Option<String>,
}

/// Core reads, the Core mutations a decision depends on, and the binding's
/// other input rows. Every read answers Core's current state.
#[allow(async_fn_in_trait)]
pub trait CoreView {
    /// `GET /window` (None: no window).
    async fn window(&mut self) -> Result<Option<Window>, CoreError>;
    /// `GET /window/queue`: input event IDs with a queued window request
    /// (`state == "queued"` only).
    async fn queued_events(&mut self) -> Result<Vec<String>, CoreError>;
    /// The owner-stop hold of one Core message: its `boundary_run_id` when
    /// held (the run whose Stop boundary holds it, if any).
    async fn hold(&mut self, message_id: &str) -> Result<Option<Option<String>>, CoreError>;
    /// Unread run evidence of `input` up to Core's head.
    async fn journal(&mut self, input: &InputState) -> Result<Journal, CoreError>;
    /// `GET /settings` with the default model.
    async fn settings(&mut self) -> Result<Value, CoreError>;
    /// Root recorded `run_id` as interrupted by a release.
    async fn release_recorded(&mut self, run_id: &str) -> bool;
    /// The transport outcome of the input's progress export of `payload_id`:
    /// None when never exported, `Some(None)` while unreported.
    async fn progress_outcome(
        &mut self,
        input: &InputState,
        payload_id: &str,
    ) -> Option<Option<String>>;
    /// A final reply or an uncertain delivery exists for the input.
    async fn blocking_export(&mut self, input: &InputState) -> bool;
    /// The timer occurrence's row in Core's timer-input listing.
    async fn timer_row(
        &mut self,
        after: i64,
        message_id: &str,
    ) -> Result<Option<TimerRow>, CoreError>;
    /// `POST /inputs/<message>/retire`: Core's receipt.
    async fn retire(&mut self, message_id: &str, body: &Value) -> Result<Value, CoreError>;
    /// Whether the input a release cut holds can be closed. Its retirement
    /// commits with the notice, so this writes nothing.
    async fn closable(&mut self, message_id: &str) -> Result<bool, CoreError>;
    /// The settings history the model switch tool reports.
    async fn switch_history(&mut self) -> Vec<Value>;
    /// Run the model switch tool with `args`.
    async fn switch_model(&mut self, args: &[String]);
    fn switch_pending(&self) -> bool {
        false
    }
    fn save_switch_plan(&mut self, _plan: &Value) {}
    async fn stored_switch_plan(&mut self) -> Option<Value> {
        None
    }
    /// `GET /execution?run_id=`: the Deep status of one run.
    async fn deep_status(&mut self, run_id: &str) -> Result<Option<Value>, CoreError>;
    /// `GET /steering/<key>`: Core's delivery state of one steer.
    async fn steering(&mut self, request_key: &str) -> Result<Option<Value>, CoreError>;
    /// Claim the per-chat alert cooldown of `model` (one per hour).
    async fn claim_model_alert(&mut self, model: &str, now: f64) -> bool;
    /// Reserve the one model recovery of a window.
    async fn reserve_model_recovery(&mut self, window_id: &str) -> bool;
    /// One input row of the binding.
    async fn row(&mut self, remote_id: &str) -> Option<InputState>;
    /// Open rows queued behind `remote_id`, in queue order (at most 64).
    async fn rows_behind(&mut self, remote_id: &str) -> Vec<InputState>;
    /// Store a changed row of another input.
    async fn save_row(&mut self, row: InputState);
    /// The input's own Fast watch is still open.
    async fn fast_watch_open(&mut self, remote_id: &str) -> bool;
}

/// One decision pass over one input.
pub struct Pass<'a, C> {
    pub core: &'a mut C,
    pub binding: &'a Binding,
    /// Wall clock, seconds (`time.time()`).
    pub now: f64,
    /// Notices to queue, in order.
    pub exports: Vec<export::NoticeExport>,
    /// The input as last saved this pass (the adapter persists a row only
    /// when it saves it; other changes of a pass are dropped).
    saved: Option<InputState>,
}

impl<'a, C: CoreView> Pass<'a, C> {
    pub fn new(core: &'a mut C, binding: &'a Binding, now: f64) -> Self {
        Self {
            core,
            binding,
            now,
            exports: Vec::new(),
            saved: None,
        }
    }

    /// `Ledger.save`: the input's state now is what persists.
    fn save(&mut self, data: &InputState) {
        self.saved = Some(data.clone());
    }

    /// `data.setdefault(key, now)` with the adapter's save of a new value.
    fn since(
        &mut self,
        data: &mut InputState,
        slot: fn(&mut InputState) -> &mut Option<f64>,
    ) -> f64 {
        if let Some(since) = *slot(data) {
            return since;
        }
        *slot(data) = Some(self.now);
        self.save(data);
        self.now
    }

    fn now_ms(&self) -> i64 {
        (self.now * 1000.0) as i64
    }
}

/// Python truthiness of a JSON value.
pub(crate) fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// `value.get(key)` of a JSON object.
pub(crate) fn field<'v>(value: Option<&'v Value>, key: &str) -> Option<&'v Value> {
    value.and_then(|v| v.as_object()).and_then(|o| o.get(key))
}

/// A string field of a JSON object.
pub(crate) fn text<'v>(value: Option<&'v Value>, key: &str) -> Option<&'v str> {
    field(value, key).and_then(Value::as_str)
}

/// Python `type(x) is int` for a JSON value.
pub(crate) fn int(value: Option<&Value>) -> Option<i64> {
    value
        .filter(|v| v.is_i64() || v.is_u64())
        .and_then(Value::as_i64)
}

/// `model_identity.token`.
pub(crate) fn token(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str).filter(|v| {
        (1..=64).contains(&v.chars().count())
            && v.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
    })
}

/// `layer_identity.canonical_uuid`.
pub(crate) fn canonical_uuid(value: &str) -> bool {
    uuid::Uuid::parse_str(value)
        .is_ok_and(|parsed| !parsed.is_nil() && parsed.hyphenated().to_string() == value)
}
