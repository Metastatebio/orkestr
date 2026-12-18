//! Egress sideband messages carried beside the closed v1 envelopes on the local connection.
use super::{Attachment, Decimal, Scope, WireId};
use serde::Deserialize;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderAckObservation {
    #[serde(rename = "kind")]
    _kind: ProviderAckKind,
    pub account_id: WireId,
    pub chat_id: WireId,
    pub session_epoch: Decimal,
    pub provider_message_id: WireId,
    pub observed_at_ms: Decimal,
    pub ack: i64,
    pub binding_id: Option<WireId>,
    pub send_id: Option<WireId>,
    pub attempt_id: Option<WireId>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ProviderAckKind {
    ProviderAck,
}

/// Leaf request for the exact media descriptor of an in-flight attempt.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttachmentReadRequest {
    #[serde(rename = "kind")]
    _kind: RequestKind,
    pub id: uuid::Uuid,
    #[serde(rename = "method")]
    _method: AttachmentMethod,
    pub value: AttachmentReadValue,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum RequestKind {
    Request,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum AttachmentMethod {
    ReadAttachment,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttachmentReadValue {
    pub scope: Scope,
    pub session_epoch: Decimal,
    pub attempt_id: WireId,
    pub attachment: Attachment,
}
