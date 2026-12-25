//! A reply's attachment markers and its "Not sent on WhatsApp" lines.
//!
//! [`prepare`] is the adapter's reply-file step: it takes the
//! `[orkestr-attachment …]` marker lines out of the reply, keeps each file Core
//! confirms for the conversation (at most eight, 64 MiB in all, its delivery
//! copy present) and names every other one after the text:
//! `Not sent on WhatsApp: <name> (<reason>). It is in the Orkestr app.`
//!
//! The relay names a file once more on its own message when the file cannot
//! go after all: Core has no copy of it, or its send failed
//! [`FILE_ATTEMPTS`] times. [`relay_skip`] makes that decision from the file
//! send's evidence and [`not_sent_output`] is the message, queued once under
//! `<file send>:not-sent`. A file whose send stays unconfirmed is
//! named as possibly missing when the Store releases that send.

use super::kinds;
use super::producer::Output;
use super::text::py_strip;
use crate::whatsapp::automatic_reply_transport::{file_part, sent_length};
use orkestr_v2_application::runtime::{Result, RuntimeStoreError};
use orkestr_v2_contracts::{
    AttachmentManifest, AttachmentReference, AttachmentState, ConversationId, OwnerId,
};
use orkestr_v2_store_sqlite::{
    attachment_store::AttachmentError, whatsapp_egress::ReplyPart, Store,
};
use std::path::Path;
use uuid::Uuid;

/// Files one reply carries at most.
pub const MAX_FILES: usize = 8;
/// The WhatsApp worker's limit per file and per reply.
pub const MAX_BYTES: u64 = 64 * 1024 * 1024;
/// Send attempts of one file before the relay names it instead.
pub const FILE_ATTEMPTS: u32 = 3;
pub const TOO_LARGE: &str = "over 64 MB";
pub const UNAVAILABLE: &str = "unavailable";
pub const PAUSED: &str = "sending files is paused";
pub const NO_FILES: &str = "this chat takes no files";
pub const TOO_MANY: &str = "more than 8 files";
pub const SEND_FAILED: &str = "could not be sent";
/// Media type of a file whose own type is missing or malformed.
pub const FALLBACK_TYPE: &str = "application/octet-stream";

const MARKER_START: &str = "[orkestr-attachment manifest=";
const NIL: &str = "00000000-0000-0000-0000-000000000000";

/// `Not sent on WhatsApp: <name> (<reason>). It is in the Orkestr app.`
pub fn not_sent_line(name: &str, reason: &str) -> String {
    format!("Not sent on WhatsApp: {name} ({reason}). It is in the Orkestr app.")
}

impl Marker {
    fn line(&self) -> String {
        let name = self.name.as_ref();
        format!(
            "{MARKER_START}{} reference={}{}]",
            self.manifest,
            self.reference,
            name.map_or_else(String::new, |name| format!(" name=\"{name}\"")),
        )
    }
}

/// `text` with its marker lines moved to the end: the reply settings then see
/// the answer alone, so a prefix never joins a marker and a `NO_REPLY` with a
/// marker is still silent.
pub fn set_aside(text: &str) -> (String, String) {
    let (clean, markers) = split(text);
    let lines: Vec<String> = markers.iter().map(Marker::line).collect();
    (clean, lines.join("\n"))
}

/// One marker line: lowercase IDs and its optional `name="…"`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Marker {
    pub manifest: String,
    pub reference: String,
    pub name: Option<String>,
}

/// The text without marker lines (three or more line breaks collapsed to two,
/// stripped) and the markers in order, without repeats or nil IDs. A text
/// without a usable marker is returned unchanged.
pub fn split(text: &str) -> (String, Vec<Marker>) {
    if !text.contains("[orkestr-attachment ") {
        return (text.to_owned(), Vec::new());
    }
    let mut kept = Vec::new();
    let mut found: Vec<Marker> = Vec::new();
    for line in text.split('\n') {
        let Some(marker) = marker(line) else {
            kept.push(line);
            continue;
        };
        if marker.manifest != NIL
            && marker.reference != NIL
            && !found
                .iter()
                .any(|f| f.manifest == marker.manifest && f.reference == marker.reference)
        {
            found.push(marker);
        }
    }
    if found.is_empty() {
        return (text.to_owned(), Vec::new());
    }
    let joined = kept.join("\n");
    (py_strip(&collapse_breaks(&joined)).to_owned(), found)
}

/// `^[ \t]*\[orkestr-attachment manifest=(ID) reference=(ID)( [^\]\n]*)?\][ \t\r]*$`.
fn marker(line: &str) -> Option<Marker> {
    let rest = line
        .trim_start_matches([' ', '\t'])
        .strip_prefix(MARKER_START)?;
    let (manifest, rest) = uuid_prefix(rest)?;
    let rest = rest.strip_prefix(" reference=")?;
    let (reference, rest) = uuid_prefix(rest)?;
    let (attributes, rest) = match rest.strip_prefix(' ') {
        Some(_) => {
            let end = rest.find(']')?;
            (&rest[..end], &rest[end..])
        }
        None => ("", rest),
    };
    let tail = rest.strip_prefix(']')?;
    if attributes.contains('\n') || !tail.chars().all(|c| matches!(c, ' ' | '\t' | '\r')) {
        return None;
    }
    Some(Marker {
        manifest: manifest.to_ascii_lowercase(),
        reference: reference.to_ascii_lowercase(),
        name: name_attribute(attributes),
    })
}

/// A UUID of either case at the start of `text`, and what follows it.
fn uuid_prefix(text: &str) -> Option<(&str, &str)> {
    let id = text.get(..36)?;
    let valid = id.bytes().enumerate().all(|(index, byte)| match index {
        8 | 13 | 18 | 23 => byte == b'-',
        _ => byte.is_ascii_hexdigit(),
    });
    valid.then(|| (id, &text[36..]))
}

/// The first `name="([^"\n]{1,120})"` match.
fn name_attribute(attributes: &str) -> Option<String> {
    let mut search = attributes;
    while let Some(at) = search.find("name=\"") {
        let value = &search[at + 6..];
        let end = value.find(['"', '\n']).unwrap_or(value.len());
        let count = value[..end].chars().count();
        if value[end..].starts_with('"') && (1..=120).contains(&count) {
            return Some(value[..end].to_owned());
        }
        search = &search[at + 1..];
    }
    None
}

/// `re.sub(r"\n{3,}", "\n\n", text)`.
fn collapse_breaks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut run = 0;
    for c in text.chars() {
        if c == '\n' {
            run += 1;
            continue;
        }
        out.push_str(if run >= 3 { "\n\n" } else { &"\n\n"[..run] });
        run = 0;
        out.push(c);
    }
    out.push_str(if run >= 3 { "\n\n" } else { &"\n\n"[..run] });
    out
}

/// The lowercase base media type, or [`FALLBACK_TYPE`] when malformed.
pub fn mimetype(value: &str) -> String {
    let base = value
        .split(';')
        .next()
        .map(py_strip)
        .unwrap_or_default()
        .to_lowercase();
    let token = |part: &str, max: usize| {
        let bytes = part.as_bytes();
        (1..=max).contains(&bytes.len())
            && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
            && bytes[1..].iter().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"!#$&^_.+-".contains(byte)
            })
    };
    match base.split_once('/') {
        Some((kind, sub)) if token(kind, 63) && token(sub, 127) => base,
        _ => FALLBACK_TYPE.to_owned(),
    }
}

/// Operator and binding switches of the reply-file step.
#[derive(Clone, Copy, Debug)]
pub struct FilePolicy {
    /// Sending files is not paused by the operator.
    pub enabled: bool,
    /// The binding takes files (`attachments`).
    pub attachments: bool,
}

/// One file that goes with the reply.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Descriptor {
    pub reference: AttachmentReference,
    /// [`mimetype`] of the reference's media type.
    pub mimetype: String,
}

/// The reply text for the chat and the files that go with it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Prepared {
    pub text: String,
    pub files: Vec<Descriptor>,
}

impl Prepared {
    /// The text and its files. An answer of files alone gets a line naming
    /// them: an output without text is a silent answer.
    pub fn into_parts(self) -> (String, Vec<AttachmentReference>) {
        let files: Vec<AttachmentReference> =
            self.files.into_iter().map(|file| file.reference).collect();
        let mut text = self.text;
        if py_strip(&text).is_empty() && !files.is_empty() {
            let names: Vec<&str> = files.iter().map(|file| file.filename.as_str()).collect();
            text = format!("\u{1f4ce} {}", names.join(", "));
        }
        (text, files)
    }
}

/// `output` with the files that fit next to its document. The Store's limits
/// count the document, which exists only after the reply-file step; files
/// over them are named in one more text.
pub fn fit(output: &Output, files: &[AttachmentReference]) -> (Output, Vec<AttachmentReference>) {
    let document = output.document.as_ref();
    let mut total = document.map_or(0, |document| document.text.len() as u64);
    let places = MAX_FILES - usize::from(document.is_some());
    let mut kept: Vec<AttachmentReference> = Vec::new();
    let mut not_sent = Vec::new();
    for file in files {
        let size = sent_length(file);
        let reason = if kept.len() >= places {
            TOO_MANY
        } else if total + size > MAX_BYTES {
            TOO_LARGE
        } else {
            total += size;
            kept.push(file.clone());
            continue;
        };
        not_sent.push(not_sent_line(&file.filename, reason));
    }
    let mut output = output.clone();
    if !not_sent.is_empty() {
        output.parts.push(not_sent.join("\n"));
    }
    (output, kept)
}

/// `text` with every marker inside a line replaced by its file name. A timer
/// digest flattens and cuts the answers it sums up, so a marker there is no
/// line of its own and may lack its end.
pub fn name_inline_markers(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("[orkestr-attachment ") {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        let end = tail.find([']', '\n']).map_or(tail.len(), |end| {
            end + usize::from(tail[end..].starts_with(']'))
        });
        out.push_str(name_attribute(&tail[..end]).as_deref().unwrap_or("file"));
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

/// Core reads of the reply-file step.
#[allow(async_fn_in_trait)]
pub trait Staging {
    /// The agent attachment manifest; `Ok(None)` when Core definitely has no
    /// such manifest for this conversation. An error is transient: the whole
    /// step is retried with the same reply.
    async fn manifest(&mut self, manifest: &str) -> Result<Option<AttachmentManifest>>;
    /// Core's delivery copy of `file` exists with its size and digest.
    async fn exported(&mut self, file: &AttachmentReference) -> bool;
}

/// The descriptor of one manifest reference, or the reason it is not sent.
fn descriptor(
    reference: Option<&AttachmentReference>,
) -> std::result::Result<Descriptor, &'static str> {
    let Some(reference) = reference.filter(|r| r.state == AttachmentState::Available) else {
        return Err(UNAVAILABLE);
    };
    let name = &reference.filename;
    let digest = reference
        .sha256
        .strip_suffix('\n')
        .unwrap_or(&reference.sha256);
    if !(1..=255).contains(&name.len())
        || name.contains(['/', '\\', '\0', '\n', '\r'])
        || reference.byte_length == 0
        || digest.len() != 64
        || !digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(UNAVAILABLE);
    }
    if sent_length(reference) > MAX_BYTES {
        return Err(TOO_LARGE);
    }
    Ok(Descriptor {
        reference: reference.clone(),
        mimetype: mimetype(&reference.media_type),
    })
}

/// The reply text with its marker lines replaced by "Not sent" lines for the
/// files that cannot go, and the files that go. A transient Core read error
/// propagates; anything definite only keeps that file off WhatsApp.
pub async fn prepare(
    text: &str,
    conversation: &ConversationId,
    policy: FilePolicy,
    staging: &mut impl Staging,
) -> Result<Prepared> {
    let (clean, found) = split(text);
    if found.is_empty() {
        return Ok(Prepared {
            text: text.to_owned(),
            files: Vec::new(),
        });
    }
    let conversation = conversation.to_string();
    let mut manifests: Vec<(String, Option<AttachmentManifest>)> = Vec::new();
    let mut files: Vec<Descriptor> = Vec::new();
    let mut not_sent = Vec::new();
    let mut total = 0u64;
    for Marker {
        manifest,
        reference,
        mut name,
    } in found
    {
        let mut outcome = Err(UNAVAILABLE);
        if !policy.enabled {
            outcome = Err(PAUSED);
        } else if !policy.attachments {
            outcome = Err(NO_FILES);
        } else if files.len() >= MAX_FILES {
            outcome = Err(TOO_MANY);
        } else {
            if !manifests.iter().any(|(id, _)| *id == manifest) {
                let value = staging.manifest(&manifest).await?;
                manifests.push((manifest.clone(), value));
            }
            let value = manifests
                .iter()
                .find(|(id, _)| *id == manifest)
                .and_then(|(_, value)| value.as_ref());
            if let Some(value) = value.filter(|value| {
                value.conversation_id.to_string() == conversation
                    && value.manifest_id.to_string() == manifest
            }) {
                let found = value
                    .references
                    .iter()
                    .find(|r| r.reference_id.to_string() == reference);
                outcome = descriptor(found);
                if let Some(found) = found.filter(|r| !r.filename.is_empty()) {
                    name = Some(found.filename.clone());
                }
                if let Ok(file) = &outcome {
                    if total + sent_length(&file.reference) > MAX_BYTES {
                        outcome = Err(TOO_LARGE);
                    } else if !staging.exported(&file.reference).await {
                        outcome = Err(UNAVAILABLE);
                    }
                }
            }
        }
        match outcome {
            Ok(file) => {
                total += sent_length(&file.reference);
                files.push(file);
            }
            Err(reason) => {
                let shown = name
                    .as_deref()
                    .filter(|name| !py_strip(name).is_empty())
                    .unwrap_or("file");
                not_sent.push(not_sent_line(shown, reason));
            }
        }
    }
    let mut text = clean;
    if !not_sent.is_empty() {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(&not_sent.join("\n"));
    }
    Ok(Prepared { text, files })
}

/// [`Staging`] over the owner's attachment store and the export directory.
pub struct CoreStaging<'a> {
    pub store: &'a Store,
    /// The owner's credential (the attachment store authenticates the owner).
    pub credential: &'a str,
    pub owner: &'a OwnerId,
    pub conversation: &'a ConversationId,
    pub export_root: Option<&'a Path>,
}

impl Staging for CoreStaging<'_> {
    async fn manifest(&mut self, manifest: &str) -> Result<Option<AttachmentManifest>> {
        let Ok(id) = Uuid::parse_str(manifest) else {
            return Ok(None);
        };
        match self
            .store
            .agent_attachment_manifest_authenticated(
                self.credential,
                self.owner,
                self.conversation,
                id,
            )
            .await
        {
            Ok(value) => Ok(Some(value)),
            Err(
                AttachmentError::NotFound
                | AttachmentError::Removed
                | AttachmentError::Inert
                | AttachmentError::Invalid,
            ) => Ok(None),
            Err(AttachmentError::Unauthorized) => Err(RuntimeStoreError::Fenced),
            Err(_) => Err(RuntimeStoreError::Unavailable),
        }
    }

    async fn exported(&mut self, file: &AttachmentReference) -> bool {
        self.export_root
            .is_some_and(|root| file_part(root, "staging", self.conversation, file).is_ok())
    }
}

/// The file parts of `prepared`, in order, verified like reply files; they
/// follow the reply's text parts under the output effect `effect`.
pub fn file_parts(
    prepared: &Prepared,
    export_root: &Path,
    effect: &str,
    conversation: &ConversationId,
) -> Result<Vec<ReplyPart>> {
    prepared
        .files
        .iter()
        .map(|file| file_part(export_root, effect, conversation, &file.reference))
        .collect()
}

/// The relay's name for a file: its filename (else `file`), line breaks as
/// spaces, the first 180 UTF-16 code units.
pub fn display_name(filename: Option<&str>) -> String {
    let name = filename.filter(|name| !name.is_empty()).unwrap_or("file");
    let mut flat = String::with_capacity(name.len());
    let mut in_break = false;
    for c in name.chars() {
        if c == '\r' || c == '\n' {
            if !in_break {
                flat.push(' ');
            }
            in_break = true;
        } else {
            flat.push(c);
            in_break = false;
        }
    }
    let units: Vec<u16> = flat.encode_utf16().take(180).collect();
    String::from_utf16_lossy(&units)
}

/// What Core knows about one reply file at the relay's decision point.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileEvidence {
    /// Core has no delivery copy of the file (`size` from its descriptor).
    Missing { size: u64 },
    /// The file was sent and confirmed by the provider.
    Sent,
    /// Failed send attempts so far; none confirmed and none uncertain.
    Failed { attempts: u32 },
    /// The sender refused the file definitively.
    Refused,
    /// An attempt may have reached WhatsApp: never named as not sent.
    Uncertain,
}

/// The reason the relay names the file instead of sending it, if it does now.
pub fn relay_skip(evidence: FileEvidence) -> Option<&'static str> {
    match evidence {
        FileEvidence::Missing { size } if size > MAX_BYTES => Some(TOO_LARGE),
        FileEvidence::Missing { .. } => Some(UNAVAILABLE),
        FileEvidence::Failed { attempts } if attempts >= FILE_ATTEMPTS => Some(SEND_FAILED),
        FileEvidence::Refused => Some(SEND_FAILED),
        FileEvidence::Failed { .. } | FileEvidence::Sent | FileEvidence::Uncertain => None,
    }
}

/// The plain not-sent message for the file send `file_send` (its durable
/// identity), queued once under `<file send>:not-sent`: no prefix, no footer.
pub fn not_sent_output(file_send: &str, filename: Option<&str>, reason: &str) -> Output {
    let kind = kinds::kind("reply_files_not_sent").expect("registered not-sent kind");
    Output {
        kind,
        export_id: not_sent_identity(file_send),
        parts: vec![not_sent_line(&display_name(filename), reason)],
        quote: None,
        document: None,
    }
}

/// The output identity of the not-sent line of `file_send`.
pub fn not_sent_identity(file_send: &str) -> Uuid {
    let kind = kinds::kind("reply_files_not_sent").expect("registered not-sent kind");
    super::identity::uuid5(kind.namespace, &format!("{file_send}:not-sent"))
}

#[cfg(test)]
#[path = "extras_tests/reply_files.rs"]
mod tests;
