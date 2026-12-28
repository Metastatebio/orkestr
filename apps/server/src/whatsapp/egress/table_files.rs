//! The pictures and the Excel file of a reply's tables, as reply files.
//!
//! [`attach`] converts the tables of a prepared reply
//! ([`crate::whatsapp::tables`]), stores the files as attachment objects of
//! the conversation with their delivery copies, and adds them after the
//! reply's own files. Their IDs derive from the conversation and the files'
//! names and bytes, so a retry names the same objects. A table never holds a
//! reply back: whatever fails, the reply goes with its text as written.

use super::adapter_exports;
use super::documents::{import_request, store_error, Generated};
use super::reply_files::{mimetype, Descriptor, FilePolicy, Prepared, MAX_BYTES, MAX_FILES};
use super::sources::Binding;
use crate::message_attachments::export;
use crate::whatsapp::automatic_reply_transport::{file_part, sent_length};
use crate::whatsapp::tables::{self, File};
use orkestr_v2_application::runtime::{Result, RuntimeStoreError};
use orkestr_v2_contracts::{AttachmentReference, AttachmentState};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::sync::{LazyLock, Mutex, PoisonError};
use uuid::Uuid;

/// Switch of the table files; on unless it says 0, false, no or off.
pub const ENV: &str = "ORKESTR_V2_WHATSAPP_TABLE_FILES";
/// Import request key prefix of stored table files.
pub const REQUEST_PREFIX: &str = "whatsapp-reply-tables:";
/// Bytes of one reply's table files at most.
const BYTES: usize = 8 * 1024 * 1024;
/// A reply over the relay's limit goes with a document. Its header and footer
/// count too, so a place is kept for it from this many characters below.
const NEAR_LIMIT: usize = super::relay::FOOTER_MAX_CHARS + 1_000;
/// Replies whose tables are remembered as text: more than one pass prepares.
const SOURCES: usize = 1_000;

/// The files of the replies prepared last, with their tables as text. The
/// queue step reads them when it must send a reply without its files; that
/// follows at once, and a restarted Core prepares the reply again.
static PREPARED: Mutex<VecDeque<(Vec<Uuid>, String)>> = Mutex::new(VecDeque::new());

/// For a table file: the tables of its reply as text with the first file, and
/// an empty text with the others. None for any other file.
pub fn source(file: &AttachmentReference) -> Option<String> {
    let prepared = PREPARED.lock().unwrap_or_else(PoisonError::into_inner);
    prepared.iter().find_map(|(files, source)| {
        let at = files.iter().position(|id| *id == file.reference_id)?;
        Some(if at == 0 {
            format!("The table files could not be sent. As text:\n{source}")
        } else {
            String::new()
        })
    })
}

pub fn is_table(file: &AttachmentReference) -> bool {
    source(file).is_some()
}

fn remember(files: Vec<Uuid>, source: String) {
    let mut prepared = PREPARED.lock().unwrap_or_else(PoisonError::into_inner);
    prepared.retain(|(known, _)| *known != files);
    prepared.push_front((files, source));
    prepared.truncate(SOURCES);
}

pub fn enabled() -> bool {
    static ENABLED: LazyLock<bool> =
        LazyLock::new(|| switched_on(std::env::var(ENV).ok().as_deref()));
    *ENABLED
}

fn switched_on(value: Option<&str>) -> bool {
    let value = value.unwrap_or_default().trim().to_ascii_lowercase();
    !matches!(value.as_str(), "0" | "false" | "no" | "off")
}

/// `prepared` with its tables as files, or unchanged.
pub async fn attach(binding: &Binding<'_>, policy: FilePolicy, prepared: Prepared) -> Prepared {
    if !(policy.enabled && policy.attachments && policy.tables)
        || binding.attachment_export.is_none()
        || !prepared.text.contains('|')
    {
        return prepared;
    }
    let limit = binding.relay.limit;
    let near = |text: &str| text.encode_utf16().count() + NEAR_LIMIT > limit;
    let long = near(&prepared.text);
    let room = MAX_FILES.saturating_sub(prepared.files.len() + usize::from(long));
    let text = prepared.text.clone();
    let audience = binding.audience;
    let started = std::time::Instant::now();
    let work = tokio::task::spawn_blocking(move || {
        tables::convert(&text, room, tables::TIME, &|text| {
            adapter_exports::scrub(text, audience)
        })
    });
    let converted = match work.await {
        Ok(Some(converted)) => converted,
        Ok(None) if started.elapsed() > tables::TIME => return kept(binding, prepared, "time"),
        Ok(None) => return prepared,
        Err(_) => return kept(binding, prepared, "panic"),
    };
    // Many tiny tables with links can make the text longer, not shorter.
    if !long && near(&converted.text) {
        return kept(binding, prepared, "too_long");
    }
    let taken: u64 = prepared
        .files
        .iter()
        .map(|file| sent_length(&file.reference))
        .sum();
    let bytes: usize = converted.files.iter().map(|file| file.bytes.len()).sum();
    if bytes > BYTES || taken + bytes as u64 > MAX_BYTES {
        return kept(binding, prepared, "too_large");
    }
    match store(binding, &converted.files).await {
        Ok(references) => {
            // Scrubbed like the text it stands for.
            let source = adapter_exports::scrub(&converted.source, audience);
            remember(
                references.iter().map(|file| file.reference_id).collect(),
                adapter_exports::scrub(&source, audience),
            );
            let mut files = prepared.files;
            files.extend(references.into_iter().map(|reference| Descriptor {
                mimetype: mimetype(&reference.media_type),
                reference,
            }));
            Prepared {
                text: converted.text,
                files,
            }
        }
        Err(error) => kept(binding, prepared, &format!("{error:?}")),
    }
}

fn kept(binding: &Binding<'_>, prepared: Prepared, reason: &str) -> Prepared {
    eprintln!(
        "ALERT whatsapp_table_files_failed conversation={} reason={reason}",
        binding.conversation
    );
    prepared
}

/// Store `files` in the conversation and write their verified delivery copies.
async fn store(binding: &Binding<'_>, files: &[File]) -> Result<Vec<AttachmentReference>> {
    let target = binding.attachment_export.ok_or(RuntimeStoreError::Fenced)?;
    let mut digest = Sha256::new();
    digest.update(binding.conversation.to_string());
    for file in files {
        digest.update([0]);
        digest.update(&file.filename);
        digest.update([0]);
        digest.update(Sha256::digest(&file.bytes));
    }
    let key = format!("{REQUEST_PREFIX}{:x}", digest.finalize());
    let generated: Vec<Generated<'_>> = files
        .iter()
        .map(|file| Generated {
            filename: &file.filename,
            media_type: file.media_type,
            bytes: &file.bytes,
        })
        .collect();
    let request = import_request(&binding.owner, &binding.conversation, &key, &generated)?;
    let receipt = binding
        .store
        .import_attachment_bundle_authenticated(
            binding.credential,
            &binding.owner,
            &binding.conversation,
            &request,
        )
        .await
        .map_err(store_error)?;
    let references = receipt.manifest.references;
    if references.len() != files.len() {
        return Err(RuntimeStoreError::Fenced);
    }
    for (reference, file) in references.iter().zip(files) {
        if reference.state != AttachmentState::Available {
            return Err(RuntimeStoreError::Fenced);
        }
        export(
            target,
            &binding.conversation,
            &reference.sha256,
            &reference.media_type,
            &reference.filename,
            &file.bytes,
        )
        .ok_or(RuntimeStoreError::InvalidInput)?;
        file_part(&target.dir, "staging", &binding.conversation, reference)?;
    }
    Ok(references)
}

#[cfg(test)]
mod tests {
    use super::switched_on;

    #[test]
    fn on_unless_switched_off() {
        for value in [None, Some(""), Some("1"), Some("on"), Some("yes")] {
            assert!(switched_on(value), "{value:?}");
        }
        for value in ["0", "false", " OFF ", "no"] {
            assert!(!switched_on(Some(value)), "{value}");
        }
    }
}
