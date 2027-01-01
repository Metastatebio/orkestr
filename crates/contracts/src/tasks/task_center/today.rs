//! The owner's one list: what needs him, what is stuck and what is running.
use super::{SignalKind, TaskCenterConversation};
use crate::{
    ledger::{BlockedOn, NeedsYouRequest},
    MessageId, RunId,
};
use serde::{Deserialize, Serialize};

pub const TODAY_PATH: &str = "/api/v2/task-center/today";

/// One reading. A group is `None` when it could not be read, never empty
/// instead. A chat is in one group: the first that applies.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Today {
    pub read_ms: i64,
    pub needs_you: Option<NeedsOwner>,
    /// Messages that never started, oldest first.
    #[serde(default)]
    pub not_started: Option<Vec<NotStarted>>,
    pub stuck: Option<Vec<StuckChat>>,
    pub running: Option<Vec<RunningChat>>,
    /// What blocks the goals, oldest first. Its chat can be in a group too.
    #[serde(default)]
    pub blocked: Option<Vec<Blocked>>,
    /// Active chats whose tasks and questions Core does not follow.
    #[serde(default)]
    pub not_in_list: Option<Vec<NotInList>>,
    /// Tasks finished in the last 24 hours, newest first, at most 50. The
    /// reader knows when its own day began.
    #[serde(default)]
    pub finished: Option<Vec<Finished>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Finished {
    pub conversation: TaskCenterConversation,
    /// The task.
    pub title: String,
    pub finished_ms: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NeedsOwner {
    /// The oldest open required question of each chat, oldest first.
    pub requests: Vec<OwnerQuestion>,
    /// Further chats with a question that did not fit.
    pub remaining: u32,
    /// Inbox entries that ask for an action, newest first.
    pub alerts: Vec<ActionAlert>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerQuestion {
    pub item: NeedsYouRequest,
    /// Further required questions of this chat.
    pub more: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionAlert {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    pub since_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StuckChat {
    pub conversation: TaskCenterConversation,
    pub kind: SignalKind,
    pub since_ms: i64,
    /// Further things that are stuck in this chat.
    pub more: u32,
    /// The automatic turn that broke, if that is what is stuck.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub broken: Option<BrokenRun>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrokenRun {
    pub run_id: RunId,
    pub cause: BrokenCause,
    /// Its timer, chat or task is paused, so it cannot start now.
    pub paused: bool,
    /// Whether Core would continue it now, in its own session.
    pub can_start: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrokenCause {
    TimeLimit,
    Provider,
    Interrupted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotStarted {
    pub conversation: TaskCenterConversation,
    pub message_id: MessageId,
    /// How the message begins.
    pub text: String,
    pub since_ms: i64,
    /// Whether Core would accept it now.
    pub can_start: bool,
    pub can_drop: bool,
    /// The attempt this line is about. A drop of an older one does nothing.
    pub attempt: String,
    /// Further messages of this chat that never started.
    pub more: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunningChat {
    pub conversation: TaskCenterConversation,
    pub since_ms: i64,
    /// Accepted work that no window has room for yet.
    pub waiting_for_room: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_step: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Blocked {
    pub conversation: TaskCenterConversation,
    /// The goal, or the task that waits.
    pub title: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on: Option<BlockedOn>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_ms: Option<i64>,
    /// The day the wait ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_ms: Option<i64>,
    /// When the chat last looked at it. None for a text that never said who must act.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotInList {
    pub conversation: TaskCenterConversation,
    /// The owner switched it off; otherwise Core could not take it in yet.
    pub opted_out: bool,
}
