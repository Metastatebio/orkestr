//! Live conversation updates: reconnect backoff and the connection bar shown
//! in the chat.

/// Window event the Retry button dispatches to wake a waiting reconnect.
pub const RETRY_EVENT: &str = "orkestr-stream-retry";

/// Delay before reconnect attempt `failures` (1-based): 1 s doubling to 15 s.
pub fn backoff_ms(failures: u32) -> u32 {
    if failures == 0 {
        return 0;
    }
    (1000_u32 << (failures - 1).min(4)).min(15_000)
}

/// Connection state shown to the owner.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Connection {
    #[default]
    Connecting,
    Live,
    Reconnecting {
        failures: u32,
    },
}

impl Connection {
    /// Text for the connection bar; `None` hides the bar.
    pub fn bar(&self) -> Option<&'static str> {
        match self {
            Connection::Reconnecting { .. } => Some("Reconnecting…"),
            _ => None,
        }
    }

    pub fn failed(self) -> Self {
        match self {
            Connection::Reconnecting { failures } => Connection::Reconnecting {
                failures: failures.saturating_add(1),
            },
            _ => Connection::Reconnecting { failures: 1 },
        }
    }

    pub fn failures(&self) -> u32 {
        match self {
            Connection::Reconnecting { failures } => *failures,
            _ => 0,
        }
    }
}
