//! Request and receipt types for the authenticated WhatsApp ingress peer.
//! The leaf reports observations and transfers bytes. Core assigns scope,
//! sequences, retries and the durable disposition.
use super::{ChatKind, Decimal, MediaKind, Scope, Sha256, WireId};
use crate::{EventId, MessageId};
#[cfg(test)]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::num::NonZeroU16;
use uuid::Uuid;

/// Maximum UTF-8 bytes in a control frame, shared with the WhatsApp Web leaf.
/// If a completion cannot fit, report an inbound `unsupported_message_class`
/// failure tied to the reserved scope and event so Core can settle it.
pub const MAX_CONTROL_BYTES: usize = 256 * 1024;
/// The separate limit on the normalized change that Core may persist.
pub const MAX_INGRESS_PAYLOAD_BYTES: usize = 65_536;
pub const MAX_MEDIA_BYTES: usize = 16 * 1024 * 1024;

#[cfg_attr(test, derive(JsonSchema))]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Message,
    Edit,
    Delete,
}

#[cfg_attr(test, derive(JsonSchema))]
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ObserveInbound {
    pub account_id: WireId,
    pub chat_id: WireId,
    pub chat_kind: ChatKind,
    pub session_epoch: Decimal,
    pub event_id: WireId,
    pub provider_message_id: WireId,
    pub sender_id: Option<WireId>,
    pub from_me: bool,
    pub observed_at_ms: Decimal,
    pub change: ChangeKind,
    pub provider_class: WireId,
    pub media_kind: Option<MediaKind>,
    /// Return an existing reservation without allocating a new sequence.
    #[serde(default)]
    pub replay_only: bool,
}

#[cfg_attr(test, derive(JsonSchema))]
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InboundRoute {
    pub scope: Scope,
    pub sequence: Decimal,
    pub media_limits: Option<MediaLimits>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receipt: Option<IngressReceipt>,
    /// This Core takes the text of a quoted message.
    #[serde(default)]
    pub quote_text: bool,
}

#[cfg_attr(test, derive(JsonSchema))]
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", tag = "state", deny_unknown_fields)]
pub enum InboundDeferred {
    Backpressure {
        scope: Scope,
        retry_after_ms: NonZeroU16,
    },
}

#[cfg_attr(test, derive(JsonSchema))]
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MediaLimits {
    pub max_bytes: usize,
    pub mime_types: Vec<String>,
}

#[cfg_attr(test, derive(JsonSchema))]
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StageInboundAttachment {
    pub scope: Scope,
    pub session_epoch: Decimal,
    pub event_id: WireId,
    pub attachment: InboundAttachment,
}

#[cfg_attr(test, derive(JsonSchema))]
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InboundAttachment {
    pub attachment_id: WireId,
    pub filename: String,
    pub media_kind: MediaKind,
    pub media_type: String,
    pub size_bytes: Decimal,
    pub sha256: Sha256,
}

#[cfg_attr(test, derive(JsonSchema))]
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IngressReceipt {
    pub event_id: WireId,
    pub sequence: Decimal,
    pub disposition: IngressDisposition,
}

#[cfg_attr(test, derive(JsonSchema))]
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", tag = "state", deny_unknown_fields)]
pub enum IngressDisposition {
    Held {
        reason: HoldReason,
    },
    Admitted {
        #[cfg_attr(test, schemars(with = "String", extend("format" = "uuid")))]
        message_id: MessageId,
        #[cfg_attr(test, schemars(with = "String", extend("format" = "uuid")))]
        event_id: EventId,
    },
    Revised {
        #[cfg_attr(test, schemars(with = "String", extend("format" = "uuid")))]
        revision_id: Uuid,
    },
    Refused {
        reason: RefusalReason,
    },
}

#[cfg_attr(test, derive(JsonSchema))]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldReason {
    IntakeHeld,
    EarlierInput,
    MediaPending,
    QueueBusy,
}

#[cfg_attr(test, derive(JsonSchema))]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalReason {
    GrantChanged,
    MemberAccessChange,
    UnsupportedInput,
    MutationTarget,
}

/// Session acquisition is restricted to the authenticated account principal.
#[cfg_attr(test, derive(JsonSchema))]
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GrantSession {
    pub account_id: WireId,
}

/// Bound to one authenticated local connection and one Core epoch.
#[cfg_attr(test, derive(JsonSchema))]
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionGrant {
    pub account_id: WireId,
    pub session_epoch: Decimal,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[derive(JsonSchema)]
    #[schemars(untagged)]
    #[allow(dead_code)]
    enum IngressPayloadV1 {
        Grant(GrantSession),
        Session(SessionGrant),
        Observe(ObserveInbound),
        Route(InboundRoute),
        Deferred(InboundDeferred),
        Attachment(StageInboundAttachment),
        Receipt(IngressReceipt),
    }

    #[test]
    fn whatsapp_ingress_schema_matches_rust() {
        let schema = format!(
            "{}\n",
            serde_json::to_string_pretty(&schemars::schema_for!(IngressPayloadV1)).unwrap()
        );
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("schema/whatsapp-ingress-v1.json");
        if std::env::var_os("ORKESTR_GENERATE_WHATSAPP_SCHEMA").is_some() {
            std::fs::write(&path, &schema).unwrap();
        }
        assert_eq!(std::fs::read_to_string(path).unwrap(), schema);
    }
}
