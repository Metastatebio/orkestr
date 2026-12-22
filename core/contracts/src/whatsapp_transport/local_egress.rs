//! Egress sideband messages exchanged on the local connection next to the closed envelopes.
use super::{Attachment, Decimal, Scope, WireId};
use serde::Deserialize;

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
