//! Queue a rendered output into the Core egress store under its adapter
//! export identity.
//!
//! Every output registers one automatic reply input in the namespace of its
//! kind, named by the export ID the adapter would have written. The store's
//! input contract is unchanged: an input carries at most nine ordered parts,
//! so a longer output continues under `<export id>#<n>` inputs, each queued in
//! order. A reply's Markdown document is the last part, a file part after the
//! texts. Replaying an output returns the recorded send IDs.

use super::kinds::{Family, Kind};
use orkestr_v2_application::runtime::{Result, RuntimeStoreError};
use orkestr_v2_contracts::whatsapp_transport::{SendAction, WireId};
use orkestr_v2_contracts::MessageId;
use orkestr_v2_store_sqlite::{
    whatsapp_egress::{
        self, ExportBody, ExportGroup, ExportKey, ExportSource, ReplyPart, SendScope,
    },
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
    let groups = groups(store, credential, producer, output, document).await?;
    queue_groups(store, credential, producer, scope, output, groups, None).await
}

/// [`enqueue`] the notice that closes `message`, an input a release cut held:
/// it is queued and the input retired in one transaction. `Conflict` when the
/// input may still run; then nothing is written.
pub async fn enqueue_closing(
    store: &Store,
    credential: &str,
    producer: &AutomaticReplyProducer,
    scope: &SendScope,
    output: &Output,
    message: &MessageId,
) -> Result<Vec<String>> {
    if output.document.is_some() {
        return Err(RuntimeStoreError::InvalidInput);
    }
    let groups = groups(store, credential, producer, output, None).await?;
    let closing = Some(message);
    queue_groups(store, credential, producer, scope, output, groups, closing).await
}

/// Register the inputs of `output` and cut its parts into their groups.
async fn groups(
    store: &Store,
    credential: &str,
    producer: &AutomaticReplyProducer,
    output: &Output,
    document: Option<ReplyPart>,
) -> Result<Vec<ExportGroup>> {
    let mut parts: Vec<ReplyPart> = output
        .actions()?
        .into_iter()
        .map(|action_json| ReplyPart {
            action_json,
            file: None,
        })
        .collect();
    parts.extend(document);
    let mut groups = Vec::new();
    for (identity, parts) in output
        .identities()
        .iter()
        .zip(parts.chunks(PARTS_PER_INPUT))
    {
        let input = store
            .register_automatic_reply_input(credential, producer, output.kind.namespace, identity)
            .await?
            .input_id;
        groups.push(ExportGroup {
            input,
            effect_id: output.effect(identity),
            parts: parts.to_vec(),
        });
    }
    Ok(groups)
}

/// Kinds the restarted Legacy adapter would materialize again through its own
/// cursor: timers, posts, web mirrors and thread asks. They are planned as
/// `legacy_rediscovery` exports so the seal can suppress the adapter's copy.
fn rediscoverable(kind: &Kind) -> bool {
    matches!(kind.family, Family::Mirror)
        || matches!(
            kind.id,
            "timer_final" | "ledger_continuation_final" | "digest"
        )
}

fn work_notice(kind: &Kind) -> bool {
    matches!(kind.id, "post_work_status" | "work_notice")
}

/// The single reply-path choke point: every group of an output is committed
/// as one export plan of the account's open cut, in one transaction, so the
/// reversal inventory is complete by construction. A binding without an open
/// cut membership takes the plain reply path, which the store's `unmanaged()`
/// check refuses once the binding has a policy or an open cut.
pub(crate) async fn queue_groups(
    store: &Store,
    credential: &str,
    producer: &AutomaticReplyProducer,
    scope: &SendScope,
    output: &Output,
    groups: Vec<ExportGroup>,
    closing: Option<&MessageId>,
) -> Result<Vec<String>> {
    let Some(context) = store
        .whatsapp_export_context(&scope.account_id, &scope.binding_id)
        .await?
    else {
        // Not a member of an open cut. The plain reply path is the Store's
        // `unmanaged()` path: it refuses a binding with an egress policy and
        // every binding of an account that has an open cut, so an unplanned
        // send is impossible while a cut is open.
        return store
            .queue_whatsapp_reply_groups(credential, producer, scope, &groups, closing)
            .await;
    };
    let (name, cursor) = if rediscoverable(output.kind) {
        let start = *context
            .starts
            .get(whatsapp_egress::LEGACY_REDISCOVERY)
            .ok_or(RuntimeStoreError::Fenced)?;
        (
            whatsapp_egress::LEGACY_REDISCOVERY,
            context.latest_sequence.max(start + 1),
        )
    } else {
        let start = *context
            .starts
            .get(whatsapp_egress::CORE_PRODUCER)
            .ok_or(RuntimeStoreError::Fenced)?;
        (whatsapp_egress::CORE_PRODUCER, start + 1)
    };
    let input = groups.first().ok_or(RuntimeStoreError::InvalidInput)?.input;
    // The plan's export ID is the first group's effect (`<export>#<n>` for the
    // rest), which is what the durable sends carry as their source effect.
    let export_id = output.effect(&output.identities()[0]);
    let source = ExportSource {
        key: ExportKey {
            binding_id: scope.binding_id.clone(),
            producer: name.to_owned(),
            export_id: export_id.clone(),
        },
        cut_generation: context.generation,
        parent_public_message_id: output.quote.clone().unwrap_or_else(|| export_id.clone()),
        source_id: export_id,
        source_revision: 1,
        source_cursor: cursor,
        adoption_ref: None,
    };
    let notice = work_notice(output.kind);
    let closing = closing.cloned();
    store
        .queue_whatsapp_export(credential, producer, scope, &source, input, move |_| {
            Ok(match closing {
                Some(message) => ExportBody::Closing(groups, message),
                None if notice => ExportBody::WorkNotice(groups),
                None => ExportBody::Output(groups),
            })
        })
        .await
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
