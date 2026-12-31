//! Owner decisions. None of these values grant a send.
use crate::ConversationId;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutomaticReplyPermissionRequest {
    pub route_id: Uuid,
    pub expected_route_generation: i64,
    pub expected_permission_revision: i64,
    pub request_key: String,
    pub enabled: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutomaticReplyPermissionReceipt {
    pub conversation_id: ConversationId,
    pub route_id: Uuid,
    pub route_generation: i64,
    pub permission_revision: i64,
    pub enabled: bool,
    pub request_key: String,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutomaticReplyInputReceipt {
    pub input_id: Uuid,
    pub conversation_id: ConversationId,
    pub dormant: bool,
    pub never_replay: bool,
}
