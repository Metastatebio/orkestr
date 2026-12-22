//! Core's render result. Only a deliverable scope and its text reach the transport.

use super::Scope;
use crate::ledger::WhatsappLedgerItem;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Audience {
    Owner,
    Participants,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SilentReason {
    NoReply,
    Empty,
    WorkNoticeDisabled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenderReceipt {
    pub settings_revision: i64,
    pub reason: SilentReason,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum RenderOutcome {
    Deliver {
        scope: Scope,
        audience: Audience,
        text: String,
        needs_you: Vec<WhatsappLedgerItem>,
    },
    Silent {
        receipt: RenderReceipt,
    },
}
