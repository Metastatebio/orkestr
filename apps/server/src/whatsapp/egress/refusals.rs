//! The visible answer to a WhatsApp input the runtime refused.
//!
//! When the runtime refuses an input definitively (a 4xx other than 401, 403,
//! 408, 425 and 429) or keeps failing it transiently past the input age limit
//! (30 minutes by default), the relay answers once in the chat with [`text`]
//! as a route-path final: reply prefix, no footer, no quote. [`forward`] is
//! that decision.
//!
//! Core ingress refuses at its own points. [`CoreRefusal`] names each one and
//! maps it to the error code and status the adapter's intake answers for the
//! same input, so the chat sees the text the relay shows today.
//! [`RefusalAnswers`] queues that answer for every refused ingress message of
//! a Core-owned binding.
//!
//! A message refused before it has a sequence leaves no row. The transport
//! peer reports it, and [`answer_early`] tells a person the chat knows in one
//! plain sentence, at most once a day. An unknown sender is told nothing.

use super::identity;
use super::kinds;
use super::notices;
use super::producer::{self, Output};
use super::relay::{self, ChunkInput, Delivery, Entry};
use super::runtime::{unreviewed_policy, EgressHandle, EgressShared};
use super::sources::{RelaySettings, SourceError};
use orkestr_v2_application::runtime::RuntimeStoreError;
use orkestr_v2_contracts::whatsapp_transport::ingress::RefusalReason;
use orkestr_v2_contracts::{ConversationId, OwnerId};
use orkestr_v2_store_sqlite::{
    whatsapp_egress::SendScope, whatsapp_ingress::IngressRefusal, AutomaticReplyProducer, Store,
};
use std::time::Duration;
use tokio::sync::{mpsc::UnboundedReceiver, watch};
use uuid::Uuid;

/// `scopedRelayInputMaxAgeMs` without a valid override.
pub const DEFAULT_MAX_AGE_MS: f64 = 1_800_000.0;
/// The smallest override `ORKESTR_REMOTE_RELAY_INPUT_MAX_AGE_MS` accepts.
pub const MIN_MAX_AGE_MS: f64 = 60_000.0;
/// The reason for an error code outside `^[a-z0-9_:-]{1,120}$`.
pub const REQUEST_FAILED: &str = "remote_runtime_request_failed";
/// Refusals read per page.
pub const PAGE: u32 = 64;
/// Stored chat messages the chat's language is read from.
const LANGUAGE_MESSAGES: u16 = 16;
const DAY_MS: i64 = 24 * 3600 * 1000;
/// How long an early refusal waits for the egress authority after a start.
const AUTHORITY_WAIT: Duration = Duration::from_secs(90);
const AUTHORITY_TICK: Duration = Duration::from_secs(1);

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
    let export = format!("remote-refusal:{binding_id}:{provider_message_id}");
    line(
        identity::uuid5(identity::NOTICE, &export),
        &text(reason),
        relay_settings,
    )
}

/// `text` as a prefixed final without footer or quote.
fn line(
    export_id: Uuid,
    text: &str,
    relay_settings: &RelaySettings,
) -> Result<Output, SourceError> {
    let entries = relay::chunks(&ChunkInput {
        text,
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
        export_id,
        parts,
        quote: None,
        document: None,
    })
}

/// One input the transport peer refused before it had a sequence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservedRefusal {
    pub binding_id: String,
    pub provider_message_id: String,
    pub sender_id: String,
    pub refusal: CoreRefusal,
}

/// Answer the refusals the transport peer reports until the listener stops.
pub(crate) async fn answer_early(
    mut reports: UnboundedReceiver<ObservedRefusal>,
    store: Store,
    egress: Option<EgressHandle>,
    mut stopped: watch::Receiver<bool>,
) {
    let Some(egress) = egress else {
        return;
    };
    let answers = async {
        while let Some(refused) = reports.recv().await {
            let now_ms = crate::deploy_drain::now_ms();
            if let Err(error) = answer_one(&egress, &store, &refused, now_ms).await {
                eprintln!("ALERT whatsapp_early_refusal_unanswered reason={error:?}");
            }
        }
    };
    tokio::select! {
        _ = stopped.changed() => {}
        _ = answers => {}
    }
}

/// Queue the line for one refusal; whether one is queued. Its identity is the
/// chat, the sender and the day, so the store keeps one per day across
/// restarts, whatever was refused.
async fn answer_one(
    egress: &EgressShared,
    store: &Store,
    refused: &ObservedRefusal,
    now_ms: i64,
) -> Result<bool, SourceError> {
    let (binding, person) = (&refused.binding_id, &refused.sender_id);
    let known = store
        .whatsapp_ingress_sender(binding, person)
        .await
        .map_err(|_| SourceError::Source)?;
    // A file is refused before its sender is looked at.
    let words = match (refused.refusal, known) {
        (CoreRefusal::RevokedSender | CoreRefusal::AttachmentsOff, Some(false)) => {
            notices::no_access
        }
        (CoreRefusal::AttachmentsOff, Some(true)) => notices::no_files,
        _ => return Ok(false),
    };
    let ready = async {
        while egress.authority().is_none() {
            tokio::time::sleep(AUTHORITY_TICK).await;
        }
    };
    tokio::time::timeout(AUTHORITY_WAIT, ready)
        .await
        .map_err(|_| SourceError::Unsupported("egress_not_ready"))?;
    let Some(sender) = egress.sender(binding) else {
        return Ok(false);
    };
    let Some((scope, owner, conversation)) = store.whatsapp_egress_route_scope(binding).await?
    else {
        return Ok(false);
    };
    let stored = store.whatsapp_egress_policy(&scope).await?;
    if stored.revision <= 0 {
        return Ok(false);
    }
    let mut policy = unreviewed_policy();
    let _ = policy.apply_reviewed(stored.settings);
    let mut recent = Vec::new();
    for text in store
        .whatsapp_recent_chat_texts(&owner, &conversation, LANGUAGE_MESSAGES)
        .await?
    {
        notices::remember(&mut recent, notices::own_words(&text));
    }
    let day = now_ms.div_euclid(DAY_MS);
    let output = line(
        identity::uuid5(
            identity::NOTICE,
            &format!("early-refusal:{binding}:{person}:{day}"),
        ),
        words(notices::chat_language(&recent)),
        &policy.relay,
    )?;
    let queued = producer::enqueue(
        sender.store(),
        sender.credential(),
        sender.producer(),
        &scope,
        &output,
    )
    .await;
    match queued {
        Ok(_) => Ok(true),
        // `Conflict`: this person was told something else today.
        Err(RuntimeStoreError::Fenced | RuntimeStoreError::Conflict) => Ok(false),
        Err(error) => Err(error.into()),
    }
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
}

impl RefusalAnswers<'_> {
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
