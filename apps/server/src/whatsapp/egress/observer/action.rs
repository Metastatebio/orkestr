//! What an observer slice decides, and how a binding pass applies it.
//!
//! Slices never write: they return [`Action`]s. Queue and withdraw actions
//! go to the egress store in order; Core-side actions and decisions are
//! returned to the caller as data.

use super::super::documents::DocumentStore;
use super::super::kinds::Kind;
use super::super::producer::{Output, PARTS_PER_INPUT};
use super::super::sources::Binding;
use crate::whatsapp::automatic_reply_transport::prepared_file_part;
use orkestr_v2_application::runtime::{Result, RuntimeStoreError};
use orkestr_v2_contracts::{AttachmentReference, MessageId};
use orkestr_v2_store_sqlite::whatsapp_egress::{ExportGroup, ReplyPart};
use std::path::Path;
use uuid::Uuid;

/// A Core-side consequence the adapter would have requested over HTTP. The
/// observer framework describes it; the caller decides whether to apply it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CoreAction {
    /// `POST /inputs/<message>/retire`.
    Retire { message_id: String, reason: String },
    /// Re-admit the input as a new turn (`POST /messages` with `retry_of`).
    Readmit { message_id: String, text: String },
    /// `POST /accept` for a run's proposal.
    Accept {
        run_id: String,
        completion_event_id: String,
        expected_revision: i64,
    },
}

/// A decision that sends nothing: a skip, a silent answer or a dropped
/// watch, with the adapter's reason code.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Decision {
    pub kind: &'static str,
    /// The source the decision is about (message, run or input ID).
    pub subject: String,
    pub reason: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Action {
    /// Queue `output`; `files` follow its text parts in the same output.
    Queue {
        output: Output,
        files: Vec<AttachmentReference>,
    },
    /// Queue the notice `output` and retire `message`, an input a release cut
    /// held, in one transaction.
    Close {
        output: Output,
        message: MessageId,
    },
    /// Withdraw unsent outputs by effect ID (`Output::effect`).
    Withdraw {
        effects: Vec<String>,
        reason: &'static str,
    },
    Core(CoreAction),
    Decide(Decision),
}

impl Action {
    pub fn queue(output: Output) -> Self {
        Self::Queue {
            output,
            files: Vec::new(),
        }
    }

    pub fn decide(
        kind: &'static Kind,
        subject: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        Self::Decide(Decision {
            kind: kind.id,
            subject: subject.into(),
            reason: reason.into(),
        })
    }

    /// Withdraw every identity group of an output.
    pub fn withdraw(output: &Output, reason: &'static str) -> Self {
        Self::Withdraw {
            effects: output
                .identities()
                .iter()
                .map(|identity| output.effect(identity))
                .collect(),
            reason,
        }
    }
}

/// The input identities of an output of `parts` parts (text then files).
pub fn identities(export_id: Uuid, parts: usize) -> Vec<String> {
    (0..parts.div_ceil(PARTS_PER_INPUT).max(1))
        .map(|group| match group {
            0 => export_id.to_string(),
            n => format!("{export_id}#{n}"),
        })
        .collect()
}

/// Register and queue `output` with its files for the binding: its texts,
/// then its Markdown document (a reply over the relay budget), then the
/// marked agent files. File parts are staged under the effect of the input
/// group they land in, so a replay stages the same custody tokens.
pub async fn enqueue_with_files(
    binding: &Binding<'_>,
    export_root: Option<&Path>,
    output: &Output,
    files: &[AttachmentReference],
) -> Result<Vec<String>> {
    if files.is_empty() && output.document.is_none() {
        return super::super::producer::enqueue(
            binding.producer_store,
            binding.credential,
            binding.producer,
            &binding.scope,
            output,
        )
        .await;
    }
    let texts = output.actions()?;
    let documents = usize::from(output.document.is_some());
    let total = texts.len() + documents + files.len();
    let mut groups = Vec::new();
    for (group, identity) in identities(output.export_id, total).iter().enumerate() {
        let effect = output.effect(identity);
        let range = group * PARTS_PER_INPUT..((group + 1) * PARTS_PER_INPUT).min(total);
        let mut parts: Vec<ReplyPart> = Vec::with_capacity(range.len());
        for index in range {
            if let Some(action_json) = texts.get(index) {
                parts.push(ReplyPart {
                    action_json: action_json.clone(),
                    file: None,
                });
            } else if index < texts.len() + documents {
                let export = binding.attachment_export.ok_or(RuntimeStoreError::Fenced)?;
                let documents = DocumentStore {
                    store: binding.store,
                    credential: binding.credential,
                    owner: &binding.owner,
                    conversation: &binding.conversation,
                    export,
                };
                parts.extend(documents.file_part(output, &effect).await?);
            } else {
                let file = &files[index - texts.len() - documents];
                parts.push(prepared_file_part(
                    export_root,
                    &effect,
                    &binding.conversation,
                    file,
                )?);
            }
        }
        let input = binding
            .producer_store
            .register_automatic_reply_input(
                binding.credential,
                binding.producer,
                output.kind.namespace,
                identity,
            )
            .await?
            .input_id;
        groups.push(ExportGroup {
            input,
            effect_id: effect,
            parts,
        });
    }
    super::super::producer::queue_groups(
        binding.producer_store,
        binding.credential,
        binding.producer,
        &binding.scope,
        output,
        groups,
        None,
    )
    .await
}
