//! When messages happened, and whether a reply reached WhatsApp. Both come from durable rows.
//! Retires: W4-07
use serde::{Deserialize, Serialize};

pub const MESSAGE_TIMES_PAGE_MAX: u32 = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageTimeKind {
    /// An owner input (`message_accepted`); `sequence` is the message sequence.
    Input,
    /// An accepted reply (`execution_accepted`); `sequence` is the acceptance sequence.
    Reply,
}

/// What Core's own sending state proves about a reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WhatsappMark {
    Sent,
    /// WhatsApp took the text, but not every part or file.
    Partly,
    NotSent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageTime {
    pub sequence: i64,
    pub kind: MessageTimeKind,
    pub at_ms: i64,
    /// Absent while a send is open or its outcome is unknown, and without WhatsApp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub whatsapp: Option<WhatsappMark>,
}

/// `GET /api/v2/conversations/{id}/message-times?after=<sequence>&limit=<n>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageTimesPage {
    pub conversation_id: crate::ConversationId,
    /// Ascending by sequence.
    pub times: Vec<MessageTime>,
    pub next_after: Option<i64>,
}
impl MessageTimesPage {
    pub fn is_valid(&self) -> bool {
        self.times.len() <= MESSAGE_TIMES_PAGE_MAX as usize
            && self.times.windows(2).all(|w| w[0].sequence < w[1].sequence)
            && self.times.iter().all(|t| t.sequence > 0 && t.at_ms > 0)
    }
}
