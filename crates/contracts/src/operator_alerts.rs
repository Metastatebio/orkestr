//! Owner-facing operator alerts and the scoped producer's write format.
use crate::{task_center::TaskCenterConversation, ConversationId};
use serde::{Deserialize, Serialize};

pub const PATH: &str = "/api/v2/operator-alerts";
/// `PUT` moves the owner's "seen up to here" mark forward.
pub const SEEN_PATH: &str = "/api/v2/operator-alerts/seen";
pub const BATCH_MAX: usize = 50;
/// Entries listed at most.
pub const LIST_MAX: usize = 300;
/// Sources with this prefix are items copied from mailboxes and GitHub. They can start a waiting
/// chat and are never listed: the text comes from strangers.
pub const COPIED_PREFIX: &str = "inbox:";
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Info,
    Warn,
    Crit,
    Ok,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Crit => "crit",
            Self::Ok => "ok",
        }
    }

    pub fn is_problem(self) -> bool {
        matches!(self, Self::Warn | Self::Crit)
    }
}

fn action_flag<'de, D: serde::Deserializer<'de>>(input: D) -> Result<bool, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Flag {
        Boolean(bool),
        Integer(u8),
    }

    match Flag::deserialize(input)? {
        Flag::Boolean(value) => Ok(value),
        Flag::Integer(0) => Ok(false),
        Flag::Integer(1) => Ok(true),
        Flag::Integer(_) => Err(serde::de::Error::custom("expected 0 or 1")),
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AlertEvent {
    pub source: String,
    pub name: String,
    pub event_id: String,
    pub severity: Severity,
    #[serde(deserialize_with = "action_flag")]
    pub action_item: bool,
    pub case_id: Option<String>,
    pub title: String,
    pub what: Option<String>,
    pub impact: Option<String>,
    pub action: Option<String>,
    pub link: Option<String>,
    /// Original event time in epoch milliseconds, or the server receipt time.
    pub occurred_at: Option<i64>,
    /// Historical first sighting for an imported incident, in epoch milliseconds.
    pub first_seen: Option<i64>,
    /// The chat that can probably solve it. Core starts it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat: Option<ConversationId>,
    /// `chat` reads its alerts itself: the Inbox names it, Core does not start it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub name_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertState {
    Firing,
    Resolved,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct OperatorAlert {
    pub id: String,
    pub source: String,
    pub name: String,
    pub severity: Severity,
    pub state: AlertState,
    pub action_item: bool,
    pub case_id: Option<String>,
    pub title: String,
    pub what: Option<String>,
    pub impact: Option<String>,
    pub action: Option<String>,
    pub link: Option<String>,
    pub first_seen: i64,
    pub last_seen: i64,
    pub count: u64,
    pub resolved_at: Option<i64>,
    pub updated_ms: i64,
    /// Core's own order of openings: set when the alert starts firing, starts
    /// again after recovery or becomes critical, and always above every value
    /// given out before. Close to the receipt time in epoch milliseconds, never
    /// a producer's clock. 0: opened before Core kept this order.
    #[serde(default)]
    pub opened: i64,
    /// The chat that works on it now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixing: Option<TaskCenterConversation>,
    /// The chat that takes care of it without a start by Core.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub named: Option<TaskCenterConversation>,
}

impl OperatorAlert {
    /// Firing, and opened after the last one the owner marked as seen.
    pub fn is_new(&self, seen: i64) -> bool {
        self.state == AlertState::Firing && self.opened > seen
    }

    pub fn in_capability_digest(&self) -> bool {
        self.state == AlertState::Firing
            && !self.action_item
            && self.source.starts_with("capability:")
    }
}

/// Listed alerts only.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct AlertTotals {
    pub firing_action: u32,
    pub firing: u32,
    pub resolved: u32,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AlertSnapshot {
    pub alerts: Vec<OperatorAlert>,
    pub totals: AlertTotals,
    /// Alerts were left out.
    pub truncated: bool,
    /// The owner has seen every alert whose `opened` is at or below this.
    #[serde(default)]
    pub seen: i64,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AlertsSeen {
    pub seen: i64,
}
