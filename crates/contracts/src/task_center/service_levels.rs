//! Service levels over 28 days: how well answers, events and jobs work.
//! Counts and times only, never a text, a chat or an id.
use serde::{Deserialize, Serialize};

pub const SERVICE_LEVELS_PATH: &str = "/api/v2/task-center/service-levels";

/// One level, measured. `value` is absent while nothing happened yet.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServiceLevel {
    /// Stable name, also the metric label and the name of its inbox entry.
    pub name: String,
    pub title: String,
    pub value: Option<f64>,
    pub limit: f64,
    /// `value` is a share in percent that must reach `limit`. Otherwise it is
    /// a number that must not exceed it.
    pub percent: bool,
}

impl ServiceLevel {
    pub fn met(&self) -> Option<bool> {
        self.value.map(|value| {
            if self.percent {
                value >= self.limit
            } else {
                value <= self.limit
            }
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceCount {
    pub what: String,
    pub outcome: String,
    pub value: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServiceLevels {
    pub read_ms: i64,
    pub levels: Vec<ServiceLevel>,
    pub counts: Vec<ServiceCount>,
}
