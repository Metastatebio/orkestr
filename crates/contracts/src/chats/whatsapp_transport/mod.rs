//! Versioned wire types for Core and a WhatsApp Web transport leaf.

#[cfg(test)]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
mod local_egress;
pub use local_egress::{AttachmentReadRequest, AttachmentReadValue};

pub mod rendering;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
#[cfg_attr(test, derive(JsonSchema), schemars(with = "u8", extend("const" = 1)))]
pub struct VersionV1;

impl TryFrom<u8> for VersionV1 {
    type Error = &'static str;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        if value == 1 {
            Ok(Self)
        } else {
            Err("unsupported WhatsApp transport schema version")
        }
    }
}

impl From<VersionV1> for u8 {
    fn from(_: VersionV1) -> Self {
        1
    }
}

macro_rules! wire_string {
    ($name:ident, $pattern:literal, $message:literal, $valid:expr) => {
        #[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        #[cfg_attr(test, derive(JsonSchema), schemars(with = "String", extend("pattern" = $pattern)))]
        pub struct $name(String);

        impl $name {
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = &'static str;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                if ($valid)(&value) {
                    Ok(Self(value))
                } else {
                    Err($message)
                }
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> Self {
                value.0
            }
        }
    };
}

wire_string!(
    WireId,
    r"^[!-~]{1,256}$(?![\s\S])",
    "invalid WhatsApp transport identifier",
    |value: &str| (1..=256).contains(&value.len())
        && value.bytes().all(|byte| byte.is_ascii_graphic())
);
wire_string!(
    Decimal,
    r"^(0|[1-9][0-9]{0,18})$(?![\s\S])",
    "invalid WhatsApp transport decimal",
    |value: &str| (1..=19).contains(&value.len())
        && (value.len() == 1 || !value.starts_with('0'))
        && value.bytes().all(|byte| byte.is_ascii_digit())
);
wire_string!(
    Sha256,
    r"^[0-9a-f]{64}$(?![\s\S])",
    "invalid WhatsApp attachment SHA-256",
    |value: &str| value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
);

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(test, derive(JsonSchema))]
pub struct Scope {
    pub binding_id: WireId,
    pub account_id: WireId,
    pub chat_id: WireId,
    pub chat_kind: ChatKind,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(JsonSchema))]
pub enum ChatKind {
    Group,
    Direct,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(test, derive(JsonSchema))]
pub struct Attachment {
    pub attachment_id: WireId,
    pub content_ref: WireId,
    pub filename: String,
    pub media_type: String,
    pub media_kind: MediaKind,
    pub size_bytes: Decimal,
    pub sha256: Sha256,
}

/// A file the leaf could not hand over. Core names it to the agent.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(test, derive(JsonSchema))]
pub struct SkippedAttachment {
    pub filename: String,
    pub media_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<Decimal>,
    pub reason: SkipReason,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(JsonSchema))]
pub enum SkipReason {
    TooLarge,
    Unavailable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(JsonSchema))]
pub enum MediaKind {
    Document,
    Image,
    Audio,
    VoiceNote,
    Video,
    Sticker,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
#[cfg_attr(test, derive(JsonSchema))]
pub enum Quote {
    Resolved {
        provider_message_id: WireId,
        // What WhatsApp shows of the quoted message. Sent only to a Core whose route asks for it.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        text: String,
    },
    Unavailable {},
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
#[cfg_attr(test, derive(JsonSchema))]
pub enum InboundChange {
    Message {
        text: String,
        attachments: Vec<Attachment>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        quote: Option<Quote>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        skipped: Vec<SkippedAttachment>,
    },
    Edit {
        text: String,
        attachments: Vec<Attachment>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        skipped: Vec<SkippedAttachment>,
    },
    Delete {},
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
#[cfg_attr(test, derive(JsonSchema))]
pub enum SendAction {
    Message {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attachment: Option<Attachment>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        quoted_provider_message_id: Option<WireId>,
    },
    MarkRead {
        through_provider_message_id: WireId,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
#[cfg_attr(test, derive(JsonSchema))]
pub enum Receipt {
    Accepted { provider_message_id: WireId },
    Delivered { provider_message_id: WireId },
    ReadByRecipient { provider_message_id: WireId },
    MarkedRead {},
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(JsonSchema))]
pub enum SessionState {
    Connecting,
    Ready,
    Disconnected,
    AuthenticationRequired,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(JsonSchema))]
pub enum FailureCode {
    UnsupportedMessageClass,
    InvalidAttachment,
    SessionUnavailable,
    SessionFenceMismatch,
    AuthenticationRequired,
    TransportTimeout,
    ProviderRejected,
    TransportUnavailable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(JsonSchema))]
pub enum DispatchState {
    NotAttempted,
    ConfirmedNotSent,
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
#[cfg_attr(test, derive(JsonSchema))]
pub enum FailedOperation {
    Inbound {
        scope: Scope,
        event_id: WireId,
    },
    Send {
        scope: Scope,
        send_id: WireId,
        attempt_id: WireId,
        dispatch: DispatchState,
    },
    Session {},
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[cfg_attr(test, derive(JsonSchema))]
pub enum EnvelopeV1 {
    InboundEvent {
        schema_version: VersionV1,
        scope: Scope,
        session_epoch: Decimal,
        event_id: WireId,
        provider_message_id: WireId,
        sender_id: WireId,
        from_me: bool,
        sequence: Decimal,
        observed_at_ms: Decimal,
        change: InboundChange,
    },
    Send {
        schema_version: VersionV1,
        scope: Scope,
        session_epoch: Decimal,
        send_id: WireId,
        attempt_id: WireId,
        sequence: Decimal,
        action: SendAction,
    },
    Receipt {
        schema_version: VersionV1,
        scope: Scope,
        session_epoch: Decimal,
        send_id: WireId,
        attempt_id: WireId,
        receipt_id: WireId,
        observed_at_ms: Decimal,
        result: Receipt,
    },
    Session {
        schema_version: VersionV1,
        account_id: WireId,
        session_epoch: Decimal,
        sequence: Decimal,
        observed_at_ms: Decimal,
        state: SessionState,
    },
    Failure {
        schema_version: VersionV1,
        account_id: WireId,
        session_epoch: Decimal,
        observed_at_ms: Decimal,
        code: FailureCode,
        failed: FailedOperation,
    },
}

pub mod group;
pub mod ingress;
mod provider_ack;
pub use provider_ack::ProviderAckObservation;
#[cfg(test)]
mod tests;
