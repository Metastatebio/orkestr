//! What an observer slice decides, and how a binding pass applies it.
//!
//! Slices never write: they return [`Action`]s. Queue and withdraw actions
//! go to the egress store in order; Core-side actions and decisions are
//! returned to the caller as data.

use super::super::documents::DocumentStore;
use super::super::kinds::Kind;
use super::super::producer::{Output, PARTS_PER_INPUT};
use super::super::sources::Binding;
use super::super::{relay, reply_files, table_files};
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

/// Queue `output` with its files for the binding: its texts, then its
/// Markdown document (a reply over the relay budget), then the marked agent
/// files.
///
/// Files never keep an answer back, since a binding's outputs go in order and
/// a refused one is tried again before every later one:
/// - an output whose sends are committed counts as queued and is not built
///   again (its files or their copies may be gone by now);
/// - files that do not fit next to the document are named in a "Not sent" line;
/// - when the parts are refused for good, the texts go alone with such a line
///   for the document and every file, and with the tables as text.
pub async fn enqueue_with_files(
    binding: &Binding<'_>,
    export_root: Option<&Path>,
    output: &Output,
    files: &[AttachmentReference],
) -> Result<Vec<String>> {
    if let Some(sends) = committed(binding, output).await? {
        return Ok(sends);
    }
    if files.is_empty() && output.document.is_none() {
        return texts_only(binding, output).await;
    }
    // A binding Core does not send for stores no document either.
    binding
        .producer_store
        .whatsapp_core_route(binding.credential, binding.producer, &binding.scope)
        .await?;
    let (fitted, files) = reply_files::fit(output, files);
    let groups = match groups(binding, export_root, &fitted, &files).await {
        Ok(groups) => groups,
        // The Store is busy; nothing is wrong with the parts.
        Err(error @ (RuntimeStoreError::Busy | RuntimeStoreError::Unavailable)) => {
            return Err(error)
        }
        Err(error) => return without_files(binding, &fitted, &files, error).await,
    };
    match super::super::producer::queue_groups(
        binding.producer_store,
        binding.credential,
        binding.producer,
        &binding.scope,
        &fitted,
        groups,
        None,
    )
    .await
    {
        Err(error @ (RuntimeStoreError::InvalidInput | RuntimeStoreError::Conflict)) => {
            without_files(binding, &fitted, &files, error).await
        }
        queued => queued,
    }
}

/// The sends of `output` when it was committed before. A plan commits all its
/// parts at once; outside a cut, a full first group without a recorded part
/// count may still lack its tail and is replayed.
async fn committed(binding: &Binding<'_>, output: &Output) -> Result<Option<Vec<String>>> {
    let effect = output.effect(&output.export_id.to_string());
    let sends = binding
        .producer_store
        .whatsapp_egress_outputs(
            binding.credential,
            binding.producer,
            &binding.scope,
            &[effect],
        )
        .await?;
    let Some(first) = sends.first() else {
        return Ok(None);
    };
    let whole = sends.len() < PARTS_PER_INPUT
        || first.output_parts.is_some()
        || binding
            .producer_store
            .whatsapp_export_context(&binding.scope.account_id, &binding.scope.binding_id)
            .await?
            .is_some();
    Ok(whole.then(|| sends.into_iter().map(|send| send.send_id).collect()))
}

async fn texts_only(binding: &Binding<'_>, output: &Output) -> Result<Vec<String>> {
    super::super::producer::enqueue(
        binding.producer_store,
        binding.credential,
        binding.producer,
        &binding.scope,
        output,
    )
    .await
}

/// Queue the texts alone, naming the document and every file as not sent.
/// Tables that were to go as files follow as they were written.
async fn without_files(
    binding: &Binding<'_>,
    output: &Output,
    files: &[AttachmentReference],
    error: RuntimeStoreError,
) -> Result<Vec<String>> {
    eprintln!(
        "ALERT whatsapp_egress_files_refused kind={} files={} reason={error:?}",
        output.kind.id,
        files.len()
    );
    let mut output = output.clone();
    let document = output.document.take();
    let (tables, files): (Vec<_>, Vec<_>) = files
        .iter()
        .map(|file| (table_files::source(file), file))
        .partition(|(source, _)| source.is_some());
    let names = document
        .iter()
        .map(|document| document.filename.as_str())
        .chain(files.iter().map(|(_, file)| file.filename.as_str()));
    let lines: Vec<String> = names
        .map(|name| reply_files::not_sent_line(name, reply_files::SEND_FAILED))
        .collect();
    if !lines.is_empty() {
        output.parts.push(lines.join("\n"));
    }
    for source in tables.into_iter().filter_map(|(source, _)| source) {
        if source.encode_utf16().count() > relay::PART_CHARS {
            let parts = relay::parts(&source, relay::PART_CHARS, "");
            output.parts.extend(parts.unwrap_or_default());
        } else if !source.is_empty() {
            output.parts.push(source);
        }
    }
    texts_only(binding, &output).await
}

/// Register the inputs of `output` and build its groups. File parts are
/// staged under the effect of the input group they land in.
async fn groups(
    binding: &Binding<'_>,
    export_root: Option<&Path>,
    output: &Output,
    files: &[AttachmentReference],
) -> Result<Vec<ExportGroup>> {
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
                    files,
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
    Ok(groups)
}
