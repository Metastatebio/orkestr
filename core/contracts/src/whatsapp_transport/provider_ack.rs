//! Provider acknowledgment sideband for the local WhatsApp transport.

use super::{Decimal, WireId};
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

impl ProviderAckObservation {
    pub fn has_valid_correlation(&self) -> bool {
        self.binding_id.is_some() == self.send_id.is_some()
            && self.send_id.is_some() == self.attempt_id.is_some()
    }
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ProviderAckKind {
    ProviderAck,
}
