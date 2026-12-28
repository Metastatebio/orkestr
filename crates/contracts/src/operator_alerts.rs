//! Owner-facing operator alerts and the scoped producer's write format.
use serde::{Deserialize, Serialize};

pub const PATH: &str = "/api/v2/operator-alerts";
/// `PUT` moves the owner's "seen up to here" mark forward.
pub const SEEN_PATH: &str = "/api/v2/operator-alerts/seen";
pub const BATCH_MAX: usize = 50;
/// Entries listed at most: this many alerts and, apart from them, this many
/// items copied from mailboxes and GitHub.
pub const LIST_MAX: usize = 300;
/// Sources with this prefix are copied items, not alerts. Their text comes from
/// strangers.
pub const COPIED_PREFIX: &str = "inbox:";
/// Producers whose warning is about one message or request. Core closes it when
/// it knows how that ended, and never for its age.
pub const ONE_MESSAGE_SOURCES: [&str; 4] = [
    "v2-window-queue-withdrawn",
    "v2-window-queue-deferred",
    "v2-window-open-failed",
    "root-request-undelivered",
];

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
}

impl OperatorAlert {
    /// Firing, and opened after the last one the owner marked as seen.
    pub fn is_new(&self, seen: i64) -> bool {
        self.state == AlertState::Firing && self.opened > seen
    }

    /// The mailbox or service this item was copied from; none for an alert.
    pub fn copied_from(&self) -> Option<&str> {
        self.source.strip_prefix(COPIED_PREFIX)
    }

    /// An open warning about one message: nobody knows yet how it ended.
    pub fn end_unknown(&self) -> bool {
        self.state == AlertState::Firing && ONE_MESSAGE_SOURCES.contains(&self.source.as_str())
    }

    pub fn in_capability_digest(&self) -> bool {
        self.state == AlertState::Firing
            && !self.action_item
            && self.source.starts_with("capability:")
    }
}

/// Alerts only; copied items are not counted.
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
    /// Alerts were left out. Copied items beyond the limit are just older.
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
