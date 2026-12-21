//! The visible answer to a WhatsApp input the runtime refused.
//!
//! When the runtime refuses an input definitively (a 4xx other than 401, 403,
//! 408, 425 and 429) or keeps failing it transiently past the input age limit
//! (30 minutes by default), the relay answers once in the chat with [`text`]
//! as a route-path final: reply prefix, no footer, no quote. [`forward`] is
//! that decision byte for byte; `gen_relay_refusals.mjs` pins it.
//!
//! Core ingress refuses at its own points. [`CoreRefusal`] names each one and
//! maps it to the error code and status the adapter's intake answers for the
//! same input, so the chat sees the text the relay shows today.
//! [`RefusalAnswers`] queues that answer for every refused ingress message of
//! a Core-owned binding; [`observed_output`] answers a refusal decided before
//! a sequence exists (an unknown or revoked sender, media on a text-only
//! binding).

use super::identity;
use super::kinds;
use super::producer::{self, Output};
use super::relay::{self, ChunkInput, Delivery, Entry};
use super::sources::{RelaySettings, SourceError};
use orkestr_v2_application::runtime::RuntimeStoreError;
use orkestr_v2_contracts::whatsapp_transport::ingress::RefusalReason;
use orkestr_v2_contracts::{ConversationId, OwnerId};
use orkestr_v2_store_sqlite::{
    whatsapp_egress::SendScope, whatsapp_ingress::IngressRefusal, AutomaticReplyProducer, Store,
};

/// `scopedRelayInputMaxAgeMs` without a valid override.
pub const DEFAULT_MAX_AGE_MS: f64 = 1_800_000.0;
/// The smallest override `ORKESTR_REMOTE_RELAY_INPUT_MAX_AGE_MS` accepts.
pub const MIN_MAX_AGE_MS: f64 = 60_000.0;
/// The reason for an error code outside `^[a-z0-9_:-]{1,120}$`.
pub const REQUEST_FAILED: &str = "remote_runtime_request_failed";
/// Refusals read per page.
pub const PAGE: u32 = 64;

/// `definiteRefusal`: a 4xx other than 401, 403, 408, 425 and 429.
pub fn definite(status: u16) -> bool {
    (400..500).contains(&status) && ![401, 403, 408, 425, 429].contains(&status)
}

/// `scopedRelayInputMaxAgeMs` for the environment value.
pub fn max_age_ms(env: Option<&str>) -> f64 {
    let value = match env.map(relay::trim_js) {
        None | Some("") => 0.0,
        Some(text) => relay::js_number(text).unwrap_or(f64::NAN),
    };
    if value.is_finite() && value >= MIN_MAX_AGE_MS {
        value
    } else {
        DEFAULT_MAX_AGE_MS
    }
}

/// The reason for an error message: the message when it is a code.
pub fn reason(message: &str) -> &str {
    let code = (1..=120).contains(&message.len())
        && message
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':' | b'-'));
    if code {
        message
    } else {
        REQUEST_FAILED
    }
}

/// What the relay does with one failed forward.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Forward {
    /// Transient: the relay retries the same input.
    Retry,
    /// Closed: the input fails and the chat gets [`text`] with this reason.
    Refused(String),
}

/// The catch block of `forwardScopedRelayInputToRemote`. `status` is the
/// HTTP status (0 when none), `message` the error code, `age_ms` how long ago
/// the input was created (`None` when its time does not parse).
pub fn forward(status: u16, message: &str, age_ms: Option<f64>, max_age_ms: f64) -> Forward {
    let definite = definite(status);
    let expired = !definite && age_ms.is_some_and(|age| age > max_age_ms);
    if !definite && !expired {
        return Forward::Retry;
    }
    Forward::Refused(if expired {
        match status {
            0 => "remote_runtime_input_expired:unavailable".to_owned(),
            status => format!("remote_runtime_input_expired:{status}"),
        }
    } else {
        reason(message).to_owned()
    })
}

/// The chat text of a refusal.
pub fn text(reason: &str) -> String {
    format!("The Rust runtime did not accept this message ({reason}). It was not run.")
}

/// A refusal point of Core ingress.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoreRefusal {
    /// The sender is not an alias of the binding.
    UnknownSender,
    /// The sender's alias is revoked, or the grant changed before admission.
    RevokedSender,
    /// A member asked to change membership or access.
    MemberAccessChange,
    /// Media on a binding whose attachments are off.
    AttachmentsOff,
    /// Blank, oversized or otherwise unacceptable text.
    InvalidText { attachments_enabled: bool },
}

impl CoreRefusal {
    /// The adapter intake's status and error code for the same input.
    pub fn adapter_error(self) -> (u16, &'static str) {
        match self {
            Self::UnknownSender | Self::RevokedSender => (409, "participant_not_allowed"),
            Self::MemberAccessChange => (409, "member_not_permitted"),
            Self::AttachmentsOff => (422, "text_only_binding"),
            Self::InvalidText {
                attachments_enabled: true,
            } => (422, "invalid_text"),
            Self::InvalidText {
                attachments_enabled: false,
            } => (422, "text_only_pilot"),
        }
    }

    /// The refusal point behind a durable receipt, or `None` when the relay
    /// shows nothing: a media message whose download failed reaches the
    /// runtime as its caption with a skip note, and edits are no inputs.
    pub fn from_receipt(refusal: &IngressRefusal) -> Option<Self> {
        match refusal.reason {
            RefusalReason::MemberAccessChange => Some(Self::MemberAccessChange),
            RefusalReason::GrantChanged => Some(Self::RevokedSender),
            RefusalReason::UnsupportedInput if refusal.expects_media => None,
            RefusalReason::UnsupportedInput => Some(Self::InvalidText {
                attachments_enabled: refusal.attachments_enabled,
            }),
            RefusalReason::MutationTarget => None,
        }
    }

    /// The relay's reason for this refusal; every adapter code is definite.
    pub fn reason(self) -> String {
        let (status, code) = self.adapter_error();
        match forward(status, code, None, DEFAULT_MAX_AGE_MS) {
            Forward::Refused(reason) => reason,
            Forward::Retry => unreachable!("adapter refusal codes are definite"),
        }
    }
}

/// The relay route path for a refusal of the input `provider_message_id`.
pub fn output(
    binding_id: &str,
    provider_message_id: &str,
    reason: &str,
    relay_settings: &RelaySettings,
) -> Result<Output, SourceError> {
    let text = text(reason);
    let entries = relay::chunks(&ChunkInput {
        text: &text,
        delivery: Delivery::Final,
        reply_prefix: &relay_settings.reply_prefix,
        limit: relay_settings.limit,
        strip_footer: true,
        footer: None,
        message_id: None,
    })
    .map_err(|_| SourceError::Unsupported("group_footer_too_large"))?;
    let parts: Vec<String> = entries
        .into_iter()
        .map(|entry| match entry {
            Entry::Text(text) => Ok(text),
            Entry::Document { .. } => Err(SourceError::Unsupported("reply_long_document")),
        })
        .collect::<Result<_, _>>()?;
    Ok(Output {
        kind: kinds::kind("relay_input_refusal").expect("registered refusal kind"),
        export_id: identity::uuid5(
            identity::NOTICE,
            &format!("remote-refusal:{binding_id}:{provider_message_id}"),
        ),
        parts,
        quote: None,
        document: None,
    })
}

/// The answer to a refusal decided before the input got a sequence.
pub fn observed_output(
    binding_id: &str,
    provider_message_id: &str,
    refusal: CoreRefusal,
    relay_settings: &RelaySettings,
) -> Result<Output, SourceError> {
    output(
        binding_id,
        provider_message_id,
        &refusal.reason(),
        relay_settings,
    )
}

/// One input the transport peer refused before it had a sequence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservedRefusal {
    pub binding_id: String,
    pub provider_message_id: String,
    pub refusal: CoreRefusal,
}

/// One Core-owned binding whose refused messages this pass answers.
pub struct RefusalAnswers<'a> {
    pub store: &'a Store,
    pub producer_store: &'a Store,
    pub credential: &'a str,
    pub producer: &'a AutomaticReplyProducer,
    pub scope: SendScope,
    pub owner: OwnerId,
    pub conversation: ConversationId,
    pub relay: RelaySettings,
    /// Answer senders who are no alias of the binding. The relay's own
    /// participant check drops a sender its policy does not know without a
    /// word and answers only one it admitted that the runtime then refused.
    pub answer_unknown_senders: bool,
}

impl RefusalAnswers<'_> {
    /// Queue the answer to one refusal the transport peer reported. Returns
    /// whether an answer was queued; a report may repeat (the answer is
    /// idempotent) and a binding Core does not send for queues nothing.
    pub async fn answer_observed(&self, observed: &ObservedRefusal) -> Result<bool, SourceError> {
        if observed.binding_id != self.scope.binding_id
            || (observed.refusal == CoreRefusal::UnknownSender && !self.answer_unknown_senders)
        {
            return Ok(false);
        }
        let output = observed_output(
            &observed.binding_id,
            &observed.provider_message_id,
            observed.refusal,
            &self.relay,
        )?;
        match producer::enqueue(
            self.producer_store,
            self.credential,
            self.producer,
            &self.scope,
            &output,
        )
        .await
        {
            Ok(_) => Ok(true),
            Err(RuntimeStoreError::Fenced) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// Queue the answer to every refused message after `answered_through` (a
    /// rebuildable in-memory cursor: re-queuing an answer is idempotent).
    /// Returns how many refusals were answered.
    pub async fn drive(&self, answered_through: &mut u64) -> Result<usize, SourceError> {
        let mut answered = 0;
        loop {
            let page = self
                .store
                .whatsapp_ingress_refusals(
                    &self.owner,
                    &self.scope.binding_id,
                    *answered_through,
                    PAGE,
                )
                .await
                .map_err(|_| SourceError::Source)?;
            let full = page.len() == PAGE as usize;
            for refusal in page {
                if let Some(point) = CoreRefusal::from_receipt(&refusal) {
                    let output = output(
                        &self.scope.binding_id,
                        &refusal.provider_message_id,
                        &point.reason(),
                        &self.relay,
                    )?;
                    match producer::enqueue(
                        self.producer_store,
                        self.credential,
                        self.producer,
                        &self.scope,
                        &output,
                    )
                    .await
                    {
                        Ok(_) => answered += 1,
                        Err(RuntimeStoreError::Fenced) => return Ok(answered),
                        Err(error) => return Err(error.into()),
                    }
                }
                *answered_through = refusal.sequence;
            }
            if !full {
                return Ok(answered);
            }
        }
    }
}

#[cfg(test)]
mod tests;
