//! Queue a rendered output into the Core egress store under its adapter
//! export identity.
//!
//! Every output registers one automatic reply input in the namespace of its
//! kind, named by the export ID the adapter would have written. The store's
//! input contract is unchanged: an input carries at most nine ordered parts,
//! so a longer output continues under `<export id>#<n>` inputs, each queued in
//! order. A reply's Markdown document is the last part, a file part after the
//! texts. Replaying an output returns the recorded send IDs.

use super::kinds::Kind;
use orkestr_v2_application::runtime::{Result, RuntimeStoreError};
use orkestr_v2_contracts::whatsapp_transport::{SendAction, WireId};
use orkestr_v2_store_sqlite::{
    whatsapp_egress::{ReplyPart, SendScope},
    AutomaticReplyProducer, Store,
};
use uuid::Uuid;

/// Parts one automatic reply input can carry (`whatsapp_sends.part_index`).
pub const PARTS_PER_INPUT: usize = 9;

/// One output ready for the sender: the exact WhatsApp texts in order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Output {
    pub kind: &'static Kind,
    /// The adapter's export ID for the same source.
    pub export_id: Uuid,
    pub parts: Vec<String>,
    /// Provider message ID the first part quotes, when the relay quotes.
    pub quote: Option<String>,
    /// The whole reply as a Markdown document after the texts: the relay's
    /// form of a reply over its budget or [`super::relay::MAX_PARTS`].
    pub document: Option<Document>,
}

/// A generated Markdown document (`reply-<sha256[:10]>.md`, `text/markdown`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Document {
    pub filename: String,
    pub text: String,
}

impl Output {
    /// Texts plus the document part.
    fn part_count(&self) -> usize {
        self.parts.len() + usize::from(self.document.is_some())
    }

    /// The automatic reply input identities, one per group of parts.
    pub fn identities(&self) -> Vec<String> {
        (0..self.part_count().div_ceil(PARTS_PER_INPUT).max(1))
            .map(|group| match group {
                0 => self.export_id.to_string(),
                n => format!("{}#{n}", self.export_id),
            })
            .collect()
    }

    /// The durable effect ID of a group (`whatsapp_sends.source_effect_id`).
    pub fn effect(&self, identity: &str) -> String {
        format!("whatsapp-egress:{}:{identity}", self.kind.id)
    }

    /// The effect of the group that carries the document (the last one).
    pub fn document_effect(&self) -> String {
        let identities = self.identities();
        self.effect(identities.last().map_or("", String::as_str))
    }

    pub(crate) fn actions(&self) -> Result<Vec<String>> {
        if self.parts.is_empty() || self.parts.iter().any(|part| part.is_empty()) {
            return Err(RuntimeStoreError::InvalidInput);
        }
        let quote = self
            .quote
            .as_deref()
            .map(|id| WireId::try_from(id.to_owned()).map_err(|_| RuntimeStoreError::InvalidInput))
            .transpose()?;
        self.parts
            .iter()
            .enumerate()
            .map(|(index, text)| {
                serde_json::to_string(&SendAction::Message {
                    text: text.clone(),
                    attachment: None,
                    quoted_provider_message_id: if index == 0 { quote.clone() } else { None },
                })
                .map_err(|_| RuntimeStoreError::InvalidInput)
            })
            .collect()
    }
}

/// Register and queue `output` for `scope`. Fails `Fenced` unless the binding
/// is enabled, Core owns its sender account and the route grants the
/// conversation, so a binding still served by the adapter queues nothing.
/// An output with a document needs [`enqueue_with_document`].
pub async fn enqueue(
    store: &Store,
    credential: &str,
    producer: &AutomaticReplyProducer,
    scope: &SendScope,
    output: &Output,
) -> Result<Vec<String>> {
    enqueue_with_document(store, credential, producer, scope, output, None).await
}

/// [`enqueue`] with the stored, verified file part of `output.document`
/// ([`super::documents`]), queued after the texts.
pub async fn enqueue_with_document(
    store: &Store,
    credential: &str,
    producer: &AutomaticReplyProducer,
    scope: &SendScope,
    output: &Output,
    document: Option<ReplyPart>,
) -> Result<Vec<String>> {
    if output.document.is_some() != document.is_some() {
        return Err(RuntimeStoreError::InvalidInput);
    }
    let mut parts: Vec<ReplyPart> = output
        .actions()?
        .into_iter()
        .map(|action_json| ReplyPart {
            action_json,
            file: None,
        })
        .collect();
    parts.extend(document);
    let mut sends = Vec::with_capacity(parts.len());
    let identities = output.identities();
    let mut rest = parts.as_slice();
    for identity in &identities {
        let (group, tail) = rest.split_at(rest.len().min(PARTS_PER_INPUT));
        rest = tail;
        let input = store
            .register_automatic_reply_input(credential, producer, output.kind.namespace, identity)
            .await?
            .input_id;
        sends.extend(
            store
                .queue_whatsapp_reply(
                    credential,
                    producer,
                    input,
                    scope,
                    &output.effect(identity),
                    group,
                )
                .await?,
        );
    }
    Ok(sends)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_outputs_continue_under_numbered_identities() {
        let kind = super::super::kinds::kind("post_coordinator").unwrap();
        let output = Output {
            kind,
            export_id: Uuid::nil(),
            parts: (0..10).map(|n| format!("part {n}")).collect(),
            quote: None,
            document: None,
        };
        let ids = output.identities();
        assert_eq!(
            ids,
            vec![Uuid::nil().to_string(), format!("{}#1", Uuid::nil())]
        );
        assert_eq!(
            output.effect(&ids[1]),
            format!("whatsapp-egress:post_coordinator:{}#1", Uuid::nil())
        );
        let actions = output.actions().unwrap();
        assert_eq!(actions.len(), 10);
        assert!(!actions[0].contains("quoted_provider_message_id"));
    }
}
