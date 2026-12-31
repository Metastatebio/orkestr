//! Task Center read models shared by navigation and rendering.
use orkestr_v2_contracts::{
    ledger::{BlockedOn, NeedsYouRequest},
    task_center::{BrokenCause, BrokenRun, SignalKind, TaskCenterState},
    ConversationId,
};
use std::collections::HashSet;

use TaskCenterState::*;

/// A reminder is earned by a current, required question. Suggestions and
/// answers already being checked stay available in the thread without badges.
pub fn requires_owner(item: &NeedsYouRequest, now_ms: i64) -> bool {
    item.requires_owner(now_ms)
}

/// What is stuck and the next step, in the owner's words.
pub fn stuck_text(kind: SignalKind) -> (&'static str, &'static str) {
    use SignalKind::*;
    match kind {
        ExecutionFailed => (
            "The last job did not finish",
            "open the chat and start it again if you still need it",
        ),
        ExternalResponseOverdue => (
            "The time to check for an answer has passed",
            "ask the chat to check now",
        ),
        RunningWithoutVerifiedProgress => (
            "Working for a long time without a confirmed step",
            "ask the chat for a status, or stop it",
        ),
        AgentFinishedObjectiveOpen => (
            "The last job is done, but its task is still open",
            "close the task or ask the chat to go on",
        ),
        NoActiveTaskObjectiveOpen => (
            "The goal is open, but nobody works on it",
            "ask the chat to go on or close the goal",
        ),
        WaitingOnAgent => (
            "Waits for another chat that has not answered",
            "ask the chat to check with it",
        ),
        GoalWithoutDate => ("The goal has no date", "tell the chat by when you want it"),
        OwnerRequestWithoutCard => (
            "Waits for you, but asked no question",
            "ask the chat what it needs",
        ),
        StateUnverifiable => ("The state is not known", "ask the chat for a status"),
    }
}

/// Who must act on a blocker.
pub fn blocked_text(on: Option<&BlockedOn>) -> String {
    match on {
        Some(BlockedOn::Owner) => "tell the chat; it asks you in its next session".into(),
        Some(BlockedOn::Chat(name)) => format!("the chat {name} must act"),
        Some(BlockedOn::Person(name)) => format!("{name} must act"),
        Some(BlockedOn::Machine(name)) => format!("the system {name} must finish"),
        None => "the chat goes on when this is there".into(),
    }
}

/// The same for a turn that broke.
pub fn broken_text(broken: &BrokenRun) -> (&'static str, &'static str) {
    let what = match broken.cause {
        BrokenCause::TimeLimit => "The last job ran out of time before it was done",
        BrokenCause::Provider => "The last job stopped because the AI service was not available",
        BrokenCause::Interrupted => "The last job was interrupted before it was done",
    };
    let next = if broken.paused {
        "nothing now, it is paused. Resume it to start it again"
    } else if broken.can_start {
        "start it again. The chat first checks what is already done"
    } else {
        stuck_text(SignalKind::ExecutionFailed).1
    };
    (what, next)
}

pub const STATES: [TaskCenterState; 8] = [
    NeedsYou,
    Working,
    Waiting,
    Idle,
    ReadyForReview,
    Stalled,
    Completed,
    Unknown,
];

pub fn state_label(state: TaskCenterState) -> &'static str {
    match state {
        NeedsYou => "Needs you",
        Working => "Working",
        Waiting => "Waiting",
        Idle => "Idle",
        ReadyForReview => "Ready for review",
        Stalled => "Stalled",
        Completed => "Completed",
        Unknown => "Unknown",
    }
}

pub fn state_slug(state: TaskCenterState) -> &'static str {
    match state {
        NeedsYou => "needs_you",
        Working => "working",
        Waiting => "waiting",
        Idle => "idle",
        ReadyForReview => "ready_for_review",
        Stalled => "stalled",
        Completed => "completed",
        Unknown => "unknown",
    }
}

pub fn state_from_slug(slug: &str) -> Option<TaskCenterState> {
    STATES.into_iter().find(|&state| state_slug(state) == slug)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskFilters {
    pub status: Option<TaskCenterState>,
    pub conversation: Option<ConversationId>,
}

impl TaskFilters {
    pub fn from_query(query: &str) -> Self {
        let mut filters = Self::default();
        for (key, value) in query.split('&').filter_map(|item| item.split_once('=')) {
            match key {
                "status" => filters.status = state_from_slug(value),
                "conversation" => filters.conversation = conversation_id(value),
                _ => {}
            }
        }
        filters
    }

    pub fn query(&self) -> String {
        let mut query = Vec::new();
        if let Some(state) = self.status {
            query.push(format!("status={}", state_slug(state)));
        }
        if let Some(id) = &self.conversation {
            query.push(format!("conversation={id}"));
        }
        query.join("&")
    }
}

pub fn conversation_id(value: &str) -> Option<ConversationId> {
    let id: ConversationId = serde_json::from_value(value.into()).ok()?;
    (!id.0.is_nil()).then_some(id)
}

pub struct Page<T> {
    pub goal_counts: Option<orkestr_v2_contracts::task_center::GoalThreadCounts>,
    pub rows: Vec<T>,
    pub next_cursor: Option<String>,
    pub total: u64,
    pub truncated: bool,
}

impl<T> Page<T> {
    /// Keep a single keyed row if adjacent reads overlap.
    pub fn append<K: Eq + std::hash::Hash>(&mut self, next: Self, key: impl Fn(&T) -> K) {
        let mut seen: HashSet<_> = self.rows.iter().map(&key).collect();
        self.rows
            .extend(next.rows.into_iter().filter(|row| seen.insert(key(row))));
        self.next_cursor = next
            .next_cursor
            .filter(|cursor| Some(cursor) != self.next_cursor.as_ref());
        self.total = next.total;
        self.goal_counts = next.goal_counts;
        self.truncated = next.truncated;
    }
}
