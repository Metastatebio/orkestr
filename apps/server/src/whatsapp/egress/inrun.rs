//! Lines a running turn produces before its answer: progress notes, long-run
//! `Update:` lines and their group copies, mid-run questions, heartbeats and
//! activity notices, and web progress notes.
//!
//! Each rule is a pure function over the input's remembered state
//! ([`state::InputState`]), the run status and payloads Core reports
//! ([`RunReads`]), the chat's outputs so far ([`ledger::Record`]) and the
//! time. A pass appends [`Action`]s to the [`Chat`]: outputs to queue, with
//! the export ID, text and parent the Python adapter would have written,
//! outputs to retire and operator alerts. The `egress/inrun.json` contract
//! fixture replays the pinned adapter's timelines step by step and pins every
//! decision, identity and text.

pub mod activity;
pub mod ledger;
pub mod pass;
pub mod progress;
pub mod pytext;
pub mod questions;
pub mod run;
pub mod state;
pub mod updates;

#[cfg(test)]
mod tests;

use super::notices::Lang;
use ledger::{Record, RecordKind};
use run::{PayloadRead, RunIdentity, RunStatus};
use uuid::Uuid;

/// The binding settings the in-run rules read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Policy {
    /// `progress_updates`: progress notes (input and web).
    pub progress_updates: bool,
    /// `deep_heartbeat` (default on): heartbeats instead of the 10-minute
    /// activity notice.
    pub deep_heartbeat: bool,
    /// `deep_updates`, resolved by [`Policy::deep_updates_default`].
    pub deep_updates: bool,
    /// Server-local paths are rewritten (`registry.scrubs_paths`).
    pub scrub_paths: bool,
    /// A long task keeps sending progress notes after the first three, at a
    /// slow pace. The adapter stops at three.
    pub long_task_notes: bool,
}

impl Policy {
    /// `deep_updates.enabled`: an explicit setting decides, else on only for a
    /// chat without participants.
    pub fn deep_updates_default(explicit: Option<bool>, participants: bool) -> bool {
        explicit.unwrap_or(!participants)
    }

    /// `registry.scrubs_paths`: every chat is scrubbed unless it is a
    /// verified owner-only chat without participants.
    pub fn scrubs_paths(owner_only_verified: bool, participants: bool) -> bool {
        !(owner_only_verified && !participants)
    }

    fn audience(self) -> super::adapter_exports::Audience {
        super::adapter_exports::Audience {
            scrub_paths: self.scrub_paths,
        }
    }
}

/// What Core answers for the runs and payloads of the binding's
/// conversation.
pub trait RunReads {
    /// The Deep run status of `run`, or `None` when Core has none.
    fn status(&self, run: &str) -> Option<RunStatus>;
    /// The stored progress payload `id`.
    fn payload(&self, id: &str) -> PayloadRead;
    /// The conversation journal's head sequence, or `None` when it cannot be
    /// read.
    fn journal_head(&self) -> Option<i64>;
    /// Any run of the conversation works now. The missing-run warning is
    /// then impossible.
    fn chat_works(&self) -> bool {
        false
    }
    /// The journal was read to its end: every note already sent is known.
    fn caught_up(&self) -> bool {
        true
    }
    /// When the conversation last worked, in seconds.
    fn chat_last_worked(&self) -> Option<f64> {
        None
    }
}

/// Why a pass stopped before its end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PassError {
    /// The input is refused (`Refused(code)` in the adapter).
    Refused(&'static str),
    /// A read failed or returned an unusable value; the pass is retried.
    Read,
}

/// The in-run output kinds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InRunKind {
    ProgressNote,
    DeepUpdate,
    DeepUpdateCopy,
    RunQuestion,
    Heartbeat,
    HeartbeatWaiting,
    ActivityRunning,
    ActivityMissing,
    WebProgress,
}

impl InRunKind {
    /// The registry kind ([`super::kinds`]); a group copy is a `deep_update`.
    pub fn kind_id(self) -> &'static str {
        match self {
            Self::DeepUpdateCopy => "deep_update",
            other => other.label(),
        }
    }

    /// The fixture's label for this output.
    pub fn label(self) -> &'static str {
        match self {
            Self::ProgressNote => "progress_note",
            Self::DeepUpdate => "deep_update",
            Self::DeepUpdateCopy => "deep_update_copy",
            Self::RunQuestion => "run_question",
            Self::Heartbeat => "heartbeat",
            Self::HeartbeatWaiting => "heartbeat_waiting",
            Self::ActivityRunning => "activity_running",
            Self::ActivityMissing => "activity_missing",
            Self::WebProgress => "web_progress",
        }
    }
}

/// The pseudo timer parent of an output without a route of its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PseudoParent {
    pub label: String,
    pub timer_source_id: &'static str,
    pub due_ms: i64,
    pub post_author: Option<&'static str>,
}

/// One output to queue.
#[derive(Clone, Debug, PartialEq)]
pub struct Emit {
    pub kind: InRunKind,
    /// The adapter's export ID. A progress note's adapter ID is random; Core
    /// names it `uuid5(NOTICE, source_key)` and the switch matches it by
    /// source key.
    pub export_id: Uuid,
    pub source_key: String,
    /// The input it is listed under: the person's input for a route output,
    /// else its pseudo parent's ID.
    pub input: String,
    /// The input it reports on (status lines and group copies).
    pub reports_on: Option<String>,
    pub parent: Option<PseudoParent>,
    /// Exported as kind `progress` (route progress delivery) rather than a
    /// final on a pseudo parent.
    pub progress: bool,
    /// `commentary` or `final_answer`.
    pub phase: &'static str,
    /// The export's `source` field.
    pub source: &'static str,
    pub text: String,
    pub identity: RunIdentity,
    pub created_at: f64,
}

/// One decision of a pass.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Emit(Box<Emit>),
    /// Retire the unsent output with this source key.
    Withdraw(String),
    /// An operator alert (`ALERT orkestr-v2-wa-adapter <name>`).
    Alert(&'static str),
}

/// The binding-wide state a pass reads and extends.
#[derive(Clone, Debug, Default)]
pub struct Chat {
    /// The chat's outputs in the order they were made.
    pub records: Vec<Record>,
    /// The chat's recent confident languages ([`super::notices::remember`]).
    pub recent: Vec<Lang>,
    /// When a work notice was last delivered (`ledger_meta.work_delivered`).
    pub work_delivered: Option<f64>,
    /// When the queued-input heartbeat check last ran.
    pub waiting_checked: Option<f64>,
    pub actions: Vec<Action>,
}

impl Chat {
    fn emit(&mut self, emit: Emit, kind: RecordKind) {
        self.records.push(Record {
            export_id: emit.export_id.to_string(),
            source_key: emit.source_key.clone(),
            input: emit.input.clone(),
            reports_on: emit.reports_on.clone(),
            kind,
            text: Some(emit.text.clone()),
            created_at: emit.created_at,
            outcome: None,
            ack: None,
            settled: false,
        });
        self.actions.push(Action::Emit(Box::new(emit)));
    }

    fn alert(&mut self, name: &'static str) {
        self.actions.push(Action::Alert(name));
    }

    fn withdraw(&mut self, keys: Vec<String>) {
        self.actions.extend(keys.into_iter().map(Action::Withdraw));
    }
}
