//! The owner's one list: what needs him, what is stuck and what is running.
use super::{SignalKind, TaskCenterConversation};
use crate::{ledger::NeedsYouRequest, MessageId};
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
    /// Active chats whose tasks and questions Core does not follow.
    #[serde(default)]
    pub not_in_list: Option<Vec<NotInList>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NeedsOwner {
    /// Open required questions, oldest first.
    pub requests: Vec<NeedsYouRequest>,
    /// Inbox entries that ask for an action, newest first.
    pub alerts: Vec<ActionAlert>,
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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotStarted {
    pub conversation: TaskCenterConversation,
    pub message_id: MessageId,
    /// How the message begins.
    pub text: String,
    pub since_ms: i64,
    /// False while a stop holds it: then it can only be dropped.
    pub can_start: bool,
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
pub struct NotInList {
    pub conversation: TaskCenterConversation,
    /// The owner switched it off; otherwise Core could not take it in yet.
    pub opted_out: bool,
}
