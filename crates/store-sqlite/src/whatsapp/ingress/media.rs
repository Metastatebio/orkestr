use super::completion::{binding, event_by_id, Event};
use super::copies::{AgentCopies, CopyTried};
use super::*;
use crate::attachment_files::{
    self, clean_filename, export, exported, note, ExportDir, WHATSAPP_FILES,
};
use crate::attachment_store::{import_in, validate_import, AttachmentError};
use orkestr_v2_contracts::whatsapp_transport::ingress::{
    InboundAttachment, MediaLimits, MAX_MEDIA_BYTES,
};
use orkestr_v2_contracts::whatsapp_transport::{
    Attachment, InboundChange, MediaKind, SkipReason, SkippedAttachment,
};
use orkestr_v2_contracts::{
    AttachmentBundle, AttachmentContent, AttachmentImportRequest, AttachmentManifest,
    AttachmentReference, AttachmentReferenceMapping, AttachmentState, MessageAttachmentSummary,
    MessageId,
};
use sha2::{Digest, Sha256};
use sqlx::{Row, SqliteConnection};
use std::collections::HashSet;
use uuid::Uuid;

pub(super) const PER_INPUT: usize = 8;
pub(super) const STAGED_BYTES: i64 = 64 * 1024 * 1024;
/// `*/*` takes every type. A leaf without the wildcard still takes the rest.
const ACCEPTED: &[&str] = &[
    "image/jpeg",
    "image/png",
    "image/gif",
    "image/webp",
    "application/pdf",
    "text/plain",
    "*/*",
];

pub fn media_limits() -> MediaLimits {
    MediaLimits {
        max_bytes: MAX_MEDIA_BYTES,
        mime_types: ACCEPTED.iter().map(|mime| (*mime).into()).collect(),
    }
}

/// The stored type: without parameters (`audio/ogg; codecs=opus`), and generic
/// when the sender's type is malformed.
pub(crate) fn media_type(raw: &str) -> String {
    let base = raw.split(';').next().unwrap_or_default().trim();
    let token = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&b))
    };
    match base.split_once('/') {
        Some((kind, sub)) if base.len() <= 127 && token(kind) && token(sub) => {
            base.to_ascii_lowercase()
        }
        _ => "application/octet-stream".into(),
    }
}

fn media_kind(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Image => "image",
        MediaKind::Document => "document",
        MediaKind::Audio => "audio",
        MediaKind::VoiceNote => "voice_note",
        MediaKind::Video => "video",
        MediaKind::Sticker => "sticker",
    }
}

/// The name as an older Core stores and compares it. It is made safe where it
/// is shown or becomes part of a path.
fn stored_name(name: &str, media_type: &str) -> String {
    if name.is_empty() {
        clean_filename("", media_type)
    } else {
        name.into()
    }
}

#[derive(sqlx::FromRow)]
struct Staged {
    attachment_id: String,
    content_ref: String,
    filename: String,
    media_type: String,
    media_kind: String,
    size_bytes: i64,
    sha256: String,
    state: String,
}

impl Store {
    /// Store one file of a reserved message and queue its copy for the agents.
    /// Returns its reference and the first try of that copy, which can block on
    /// the disk. A repeated stage queues the copy again.
    pub async fn stage_whatsapp_attachment(
        &self,
        session: &Session<'_>,
        scope: &BindingScope<'_>,
        event_id: &str,
        attachment: &InboundAttachment,
        bytes: Vec<u8>,
    ) -> Result<(String, Option<CopyTried>)> {
        let size = counter(attachment.size_bytes.as_str())?;
        if bytes.is_empty()
            || bytes.len() > MAX_MEDIA_BYTES
            || bytes.len() as u64 != size
            || format!("{:x}", Sha256::digest(&bytes)) != attachment.sha256.as_str()
        {
            return Err(StoreError::Invalid);
        }
        let media_type = media_type(&attachment.media_type);
        let mut reference = AttachmentReference {
            reference_id: Uuid::new_v4(),
            message_id: None,
            filename: stored_name(&attachment.filename, &media_type),
            media_type,
            byte_length: size,
            sha256: attachment.sha256.as_str().to_owned(),
            state: AttachmentState::Available,
        };
        if !reference.is_valid() {
            reference.filename = clean_filename(&attachment.filename, &reference.media_type);
        }
        if !reference.is_valid() {
            return Err(StoreError::Invalid);
        }
        // Digest and seal the bytes before taking the write lock.
        let mut conn = self.pool.acquire().await.map_err(db)?;
        let (owner, conversation) = binding(&mut conn, session.account_id, scope)
            .await?
            .destination()?;
        let mut request = import_request(
            &owner,
            &conversation,
            &reference,
            bytes,
            "wa-ingress-stage:",
        );
        let target_id = request.target_manifest.references[0].reference_id;
        let mut valid =
            validate_import(&request, &owner, &conversation).map_err(attachment_error)?;
        valid.preseal(&mut conn).await.map_err(attachment_error)?;
        drop(conn);

        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        verify_session(&mut tx, session).await?;
        let binding = binding(&mut tx, session.account_id, scope).await?;
        let event = event_by_id(&mut tx, scope.binding_id, event_id).await?;
        if binding.destination()? != (owner.clone(), conversation.clone()) {
            return Err(StoreError::Conflict);
        }
        if binding.state != "enabled"
            || !event.granted(&binding)
            || !binding.attachments_enabled
            || !event.has_media()?
            || event.state == "refused"
        {
            return Err(StoreError::NotFound);
        }
        let previous: Option<Staged> = sqlx::query_as(
            "SELECT attachment_id,content_ref,filename,media_type,media_kind,size_bytes,sha256,state
             FROM whatsapp_ingress_media WHERE binding_id=? AND event_id=? AND attachment_id=?",
        )
        .bind(scope.binding_id)
        .bind(event_id)
        .bind(attachment.attachment_id.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        if let Some(previous) = previous {
            if previous.sha256 != reference.sha256
                || previous.size_bytes as u64 != size
                || previous.media_type != reference.media_type
                || previous.media_kind != media_kind(attachment.media_kind)
                || previous.state == "discarded"
            {
                return Err(StoreError::Conflict);
            }
            tx.commit().await.map_err(db)?;
            reference.filename = previous.filename;
            let bytes = request.source.contents.remove(0).bytes;
            return Ok((
                previous.content_ref,
                self.agent_copy(conversation, reference, bytes),
            ));
        }
        if event.state == "admitted" {
            return Err(StoreError::Conflict);
        }
        stage_capacity(&mut tx, scope.binding_id, event_id, size as i64).await?;
        import_in(&mut tx, valid).await.map_err(attachment_error)?;
        let content_ref = Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO whatsapp_ingress_media
             (binding_id,event_id,attachment_id,content_ref,filename,media_type,media_kind,size_bytes,
              sha256,reference_id,state) VALUES(?,?,?,?,?,?,?,?,?,?,'staged')",
        )
        .bind(scope.binding_id)
        .bind(event_id)
        .bind(attachment.attachment_id.as_str())
        .bind(&content_ref)
        .bind(&reference.filename)
        .bind(&reference.media_type)
        .bind(media_kind(attachment.media_kind))
        .bind(size as i64)
        .bind(&reference.sha256)
        .bind(target_id.to_string())
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        let bytes = request.source.contents.remove(0).bytes;
        Ok((content_ref, self.agent_copy(conversation, reference, bytes)))
    }

    fn agent_copy(
        &self,
        conversation: ConversationId,
        file: AttachmentReference,
        bytes: Vec<u8>,
    ) -> Option<CopyTried> {
        let target = self.whatsapp_chat_rules.attachment_export.get()?.clone();
        let name = clean_filename(&file.filename, &file.media_type);
        let path = attachment_files::path(
            &target,
            &conversation,
            &file.sha256,
            &file.media_type,
            &name,
        );
        let copies = &self.whatsapp_chat_rules.copies;
        Some(copies.push(path, bytes.len(), move || {
            export(
                &target,
                &conversation,
                &file.sha256,
                &file.media_type,
                &name,
                &bytes,
            )
            .is_some()
        }))
    }
}

/// One file as an import; `key` starts its request key.
pub(crate) fn import_request(
    owner: &OwnerId,
    conversation: &ConversationId,
    reference: &AttachmentReference,
    bytes: Vec<u8>,
    key: &str,
) -> AttachmentImportRequest {
    let source = AttachmentManifest {
        schema_version: 1,
        manifest_id: Uuid::new_v4(),
        owner_id: owner.clone(),
        conversation_id: conversation.clone(),
        references: vec![reference.clone()],
    };
    let target = AttachmentReference {
        reference_id: Uuid::new_v4(),
        ..reference.clone()
    };
    let mapping = AttachmentReferenceMapping {
        source_reference_id: reference.reference_id,
        target_reference_id: target.reference_id,
    };
    let target_manifest = AttachmentManifest {
        manifest_id: Uuid::new_v4(),
        references: vec![target],
        ..source.clone()
    };
    AttachmentImportRequest {
        request_key: format!("{key}{}", target_manifest.manifest_id),
        target_manifest,
        mapping: vec![mapping],
        source: AttachmentBundle {
            manifest: source,
            contents: vec![AttachmentContent {
                reference_id: reference.reference_id,
                bytes,
            }],
        },
    }
}

fn attachment_error(error: AttachmentError) -> StoreError {
    match error {
        AttachmentError::Invalid => StoreError::Invalid,
        AttachmentError::NotFound | AttachmentError::Unauthorized => StoreError::NotFound,
        AttachmentError::Conflict | AttachmentError::EncryptionKeyRequired => StoreError::Conflict,
        _ => StoreError::Unavailable,
    }
}

async fn stage_capacity(
    tx: &mut SqliteConnection,
    binding_id: &str,
    event_id: &str,
    size: i64,
) -> Result<()> {
    let (count, event_bytes): (i64, i64) = sqlx::query_as(
        "SELECT count(*),coalesce(sum(size_bytes),0) FROM whatsapp_ingress_media
         WHERE binding_id=? AND event_id=?",
    )
    .bind(binding_id)
    .bind(event_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    let binding_bytes: i64 = sqlx::query_scalar(
        "SELECT coalesce(sum(size_bytes),0) FROM whatsapp_ingress_media
         WHERE binding_id=? AND state='staged'",
    )
    .bind(binding_id)
    .fetch_one(tx)
    .await
    .map_err(db)?;
    if count >= PER_INPUT as i64
        || event_bytes + size > MAX_MEDIA_BYTES as i64
        || binding_bytes + size > STAGED_BYTES
    {
        return Err(StoreError::Conflict);
    }
    Ok(())
}

pub(super) fn attachments(change: &InboundChange) -> &[Attachment] {
    match change {
        InboundChange::Message { attachments, .. } | InboundChange::Edit { attachments, .. } => {
            attachments
        }
        InboundChange::Delete {} => &[],
    }
}

/// Take the stored files of a message the leaf completes without them, and
/// each file's name and type as stored, which an older Core compares exactly.
pub(super) async fn use_stored(
    tx: &mut SqliteConnection,
    binding_id: &str,
    event_id: &str,
    change: &mut InboundChange,
) -> Result<()> {
    let (InboundChange::Message { attachments, .. } | InboundChange::Edit { attachments, .. }) =
        change
    else {
        return Ok(());
    };
    let stored: Vec<Staged> = sqlx::query_as(
        "SELECT attachment_id,content_ref,filename,media_type,media_kind,size_bytes,sha256,state
         FROM whatsapp_ingress_media WHERE binding_id=? AND event_id=? AND state IN ('linked','staged')
         ORDER BY rowid",
    )
    .bind(binding_id)
    .bind(event_id)
    .fetch_all(tx)
    .await
    .map_err(db)?;
    if attachments.is_empty() {
        for file in &stored {
            let file = serde_json::json!({
                "attachment_id": file.attachment_id, "content_ref": file.content_ref,
                "filename": file.filename, "media_type": file.media_type,
                "media_kind": file.media_kind, "size_bytes": file.size_bytes.to_string(),
                "sha256": file.sha256,
            });
            attachments.push(serde_json::from_value(file).map_err(|_| StoreError::Unavailable)?);
        }
    }
    for file in attachments {
        file.media_type = media_type(&file.media_type);
        if let Some(known) = stored
            .iter()
            .find(|known| known.attachment_id == file.attachment_id.as_str())
        {
            file.filename.clone_from(&known.filename);
        }
    }
    Ok(())
}

/// Remove the files the leaf could not hand over. A stored completion names
/// them in its text, so an older Core can read it.
pub(super) fn take_skipped(change: &mut InboundChange) -> Vec<SkippedAttachment> {
    match change {
        InboundChange::Message { skipped, .. } | InboundChange::Edit { skipped, .. } => {
            std::mem::take(skipped)
        }
        InboundChange::Delete {} => vec![],
    }
}

/// First words of the note for a file that did not arrive.
const LOST: &str = "\n\n[WhatsApp file not received";
/// The end of a caption that leaves no room for its file notes.
const SHORTENED: &str = " [... caption shortened]";

/// At most `keep` bytes of the caption, marked as shortened.
pub(super) fn shorten(caption: &str, mut keep: usize) -> String {
    keep = keep.min(caption.len());
    while !caption.is_char_boundary(keep) {
        keep -= 1;
    }
    format!("{}{SHORTENED}", &caption[..keep])
}

/// `saved` is the stored text of a message with this caption.
pub(super) fn is_caption(saved: &str, caption: &str) -> bool {
    let (saved, _) = split_lost(saved);
    saved == caption
        || saved
            .strip_suffix(SHORTENED)
            .is_some_and(|start| caption.starts_with(start))
}

/// The note after a caption whose file did not arrive.
/// `lost` is empty when the leaf did not name the file.
pub(super) fn lost_note(lost: &[SkippedAttachment]) -> String {
    let files: Vec<String> = lost
        .iter()
        .map(|file| {
            let media_type = media_type(&file.media_type);
            let name = clean_filename(&file.filename, &media_type);
            let size = file
                .size_bytes
                .as_ref()
                .map_or(String::new(), |size| format!(", {} bytes", size.as_str()));
            let reason = match file.reason {
                SkipReason::TooLarge => "it is larger than the 16 MiB limit",
                SkipReason::Unavailable => "its content could not be fetched",
            };
            format!("{name} ({media_type}{size}): {reason}")
        })
        .collect();
    let named = match files.as_slice() {
        [] => ": its content could not be fetched".to_owned(),
        files => format!(": {}", files.join("; ")),
    };
    format!("{LOST}{named}. You cannot open it; tell the sender.]")
}

/// A stored text split into the caption and the note of [`lost_note`]. The
/// last note counts: a caption can contain the same words.
pub(super) fn split_lost(text: &str) -> (&str, &str) {
    if let Some(at) = text.rfind(LOST) {
        return text.split_at(at);
    }
    if text.starts_with(LOST.trim_start()) {
        return ("", text);
    }
    (text, "")
}

/// A composed text up to its file notes (`lost_note`, `notes`).
pub(super) fn without_notes(text: &str) -> &str {
    let files = format!("\n\n[{WHATSAPP_FILES} ");
    let end = [LOST, files.as_str()]
        .iter()
        .filter_map(|note| text.find(note))
        .min();
    &text[..end.unwrap_or(text.len())]
}

/// The files of a message as the agent reads them, each after a blank line.
pub(super) async fn notes(
    tx: &mut SqliteConnection,
    binding_id: &str,
    event_id: &str,
    conversation: &ConversationId,
    target: Option<&ExportDir>,
    copies: &AgentCopies,
    attachments: &[Attachment],
) -> Result<String> {
    let mut notes = String::new();
    for attachment in attachments {
        let file = sqlx::query(
            "SELECT o.manifest_id,a.reference_id,a.filename,a.media_type,a.size_bytes,a.sha256
             FROM whatsapp_ingress_media a JOIN attachment_objects o ON o.reference_id=a.reference_id
             WHERE a.binding_id=? AND a.event_id=? AND a.attachment_id=?",
        )
        .bind(binding_id)
        .bind(event_id)
        .bind(attachment.attachment_id.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
        .ok_or(StoreError::Unavailable)?;
        let media_type: String = file.get("media_type");
        let summary = MessageAttachmentSummary {
            attachment_id: file.get("reference_id"),
            filename: clean_filename(file.get("filename"), &media_type),
            media_type,
            byte_length: file.get::<i64, _>("size_bytes") as u64,
        };
        let sha256: String = file.get("sha256");
        // Look at the queue first: a copy leaves it only once it is written.
        let queued = target
            .map(|dir| {
                let (kind, name) = (&summary.media_type, &summary.filename);
                attachment_files::path(dir, conversation, &sha256, kind, name)
            })
            .filter(|path| copies.pending(path));
        let written = target.and_then(|dir| exported(dir, conversation, &sha256, &summary));
        let late = written.is_none() && queued.is_some();
        let manifest = crate::parse(file.get("manifest_id"))?;
        let mut text = note(WHATSAPP_FILES, &manifest, &[(summary, written.or(queued))]);
        if late {
            text.pop();
            text.push_str("\nThe file is still being written. If it is missing, wait a moment and try again.]");
        }
        notes.push_str("\n\n");
        notes.push_str(&text);
    }
    Ok(notes)
}

pub(super) async fn verify_refs(
    tx: &mut SqliteConnection,
    binding_id: &str,
    event: &Event,
    change: &InboundChange,
) -> Result<bool> {
    let attachments = attachments(change);
    if !event.expects_media {
        return if attachments.is_empty() {
            Ok(true)
        } else {
            Err(StoreError::Conflict)
        };
    }
    if attachments.is_empty() {
        return if event.state == "admitted" {
            Err(StoreError::Conflict)
        } else {
            Ok(false)
        };
    }
    let staged: Vec<Staged> = sqlx::query_as(
        "SELECT attachment_id,content_ref,filename,media_type,media_kind,size_bytes,sha256,state
         FROM whatsapp_ingress_media WHERE binding_id=? AND event_id=? AND state IN ('linked','staged')",
    )
    .bind(binding_id)
    .bind(&event.event_id)
    .fetch_all(tx)
    .await
    .map_err(db)?;
    let unique: HashSet<_> = attachments
        .iter()
        .map(|a| a.attachment_id.as_str())
        .collect();
    if unique.len() != attachments.len() || attachments.len() != staged.len() {
        return Err(StoreError::Conflict);
    }
    for attachment in attachments {
        let found = staged.iter().any(|entry| {
            entry.attachment_id == attachment.attachment_id.as_str()
                && entry.content_ref == attachment.content_ref.as_str()
                && entry.sha256 == attachment.sha256.as_str()
                && entry.media_type == media_type(&attachment.media_type)
                && entry.media_kind == media_kind(attachment.media_kind)
                && entry.size_bytes.to_string() == attachment.size_bytes.as_str()
        });
        if !found {
            return Err(StoreError::Conflict);
        }
    }
    Ok(true)
}

pub(super) async fn link(
    tx: &mut SqliteConnection,
    binding_id: &str,
    event_id: &str,
    owner: &OwnerId,
    conversation: &ConversationId,
    message: &MessageId,
    attachments: &[Attachment],
) -> Result<()> {
    if attachments.is_empty() {
        return discard(tx, binding_id, event_id).await;
    }
    for attachment in attachments {
        let (manifest_id, json): (String, String) = sqlx::query_as(
            "SELECT m.id,m.manifest_json FROM whatsapp_ingress_media a
             JOIN attachment_objects o ON o.reference_id=a.reference_id AND o.removed=0
             JOIN attachment_manifests m ON m.id=o.manifest_id
             WHERE a.binding_id=? AND a.event_id=? AND a.attachment_id=? AND a.state='staged'
               AND m.owner_id=? AND m.conversation_id=?",
        )
        .bind(binding_id)
        .bind(event_id)
        .bind(attachment.attachment_id.as_str())
        .bind(owner.to_string())
        .bind(conversation.to_string())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
        .ok_or(StoreError::Unavailable)?;
        let mut manifest: AttachmentManifest =
            serde_json::from_str(&json).map_err(|_| StoreError::Unavailable)?;
        let [reference] = manifest.references.as_mut_slice() else {
            return Err(StoreError::Unavailable);
        };
        reference.message_id = Some(message.clone());
        sqlx::query("UPDATE attachment_manifests SET manifest_json=? WHERE id=?")
            .bind(serde_json::to_string(&manifest).map_err(|_| StoreError::Unavailable)?)
            .bind(manifest_id)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
    }
    sqlx::query("UPDATE whatsapp_ingress_media SET state='linked' WHERE binding_id=? AND event_id=? AND state='staged'")
        .bind(binding_id)
        .bind(event_id)
        .execute(tx)
        .await
        .map_err(db)?;
    Ok(())
}

pub(super) async fn discard(
    tx: &mut SqliteConnection,
    binding_id: &str,
    event_id: &str,
) -> Result<()> {
    let objects = sqlx::query(
        "SELECT o.reference_id,o.manifest_id FROM whatsapp_ingress_media a
         JOIN attachment_objects o ON o.reference_id=a.reference_id
         WHERE a.binding_id=? AND a.event_id=? AND a.state='staged'",
    )
    .bind(binding_id)
    .bind(event_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(db)?;
    sqlx::query(
        "UPDATE whatsapp_ingress_media SET state='discarded',reference_id=NULL
         WHERE binding_id=? AND event_id=? AND state='staged'",
    )
    .bind(binding_id)
    .bind(event_id)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    for item in objects {
        let reference: String = item.get("reference_id");
        let manifest: String = item.get("manifest_id");
        sqlx::query("DELETE FROM attachment_sealed_objects WHERE reference_id=?")
            .bind(&reference)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        sqlx::query("DELETE FROM attachment_imports WHERE manifest_id=?")
            .bind(&manifest)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        sqlx::query("DELETE FROM attachment_objects WHERE reference_id=?")
            .bind(reference)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        sqlx::query("DELETE FROM attachment_manifests WHERE id=?")
            .bind(manifest)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
    }
    Ok(())
}
