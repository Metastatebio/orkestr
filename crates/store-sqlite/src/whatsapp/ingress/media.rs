use super::completion::{binding, event_by_id, Event};
use super::*;
use crate::attachment_files::{clean_filename, export, exported, note, ExportDir, WHATSAPP_FILES};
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
const STAGED_BYTES: i64 = 64 * 1024 * 1024;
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
fn media_type(raw: &str) -> String {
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

/// The copy of one stored file that agents open. Writing it can block on the
/// disk, so the caller does that after answering the leaf.
pub struct AgentCopy {
    target: ExportDir,
    conversation: ConversationId,
    file: AttachmentReference,
    bytes: Vec<u8>,
}

impl AgentCopy {
    /// False when the copy failed. Admission looks for the copy itself and
    /// tells the agent when it is missing.
    pub fn write(self) -> bool {
        export(
            &self.target,
            &self.conversation,
            &self.file.sha256,
            &self.file.media_type,
            &self.file.filename,
            &self.bytes,
        )
        .is_some()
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
    /// Store one file of a reserved message and return its reference with the
    /// copy for the agents. The stored object is sealed for the owner's
    /// browsers, so only these bytes can make that copy. A repeated stage
    /// returns it again.
    pub async fn stage_whatsapp_attachment(
        &self,
        session: &Session<'_>,
        scope: &BindingScope<'_>,
        event_id: &str,
        attachment: &InboundAttachment,
        bytes: Vec<u8>,
    ) -> Result<(String, Option<AgentCopy>)> {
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
            filename: clean_filename(&attachment.filename, &media_type),
            media_type,
            byte_length: size,
            sha256: attachment.sha256.as_str().to_owned(),
            state: AttachmentState::Available,
        };
        if !reference.is_valid() {
            return Err(StoreError::Invalid);
        }
        // Digest and seal the bytes before taking the write lock.
        let mut conn = self.pool.acquire().await.map_err(db)?;
        let (owner, conversation) = binding(&mut conn, session.account_id, scope)
            .await?
            .destination()?;
        let mut request = import_request(&owner, &conversation, &reference, bytes);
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
            // An earlier version stored the sender's name as it came.
            reference.filename = clean_filename(&previous.filename, &reference.media_type);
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
    ) -> Option<AgentCopy> {
        let target = self.whatsapp_chat_rules.attachment_export.get()?.clone();
        Some(AgentCopy {
            target,
            conversation,
            file,
            bytes,
        })
    }
}

fn import_request(
    owner: &OwnerId,
    conversation: &ConversationId,
    reference: &AttachmentReference,
    bytes: Vec<u8>,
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
        request_key: format!("wa-ingress-stage:{}", target_manifest.manifest_id),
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

/// Name and type as they are stored, which an older Core compares exactly.
pub(super) fn normalize(change: &mut InboundChange) {
    if let InboundChange::Message { attachments, .. } | InboundChange::Edit { attachments, .. } =
        change
    {
        for file in attachments {
            file.media_type = media_type(&file.media_type);
            file.filename = clean_filename(&file.filename, &file.media_type);
        }
    }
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
pub(super) const LOST_SHORT: &str = "\n\n[WhatsApp file not received.]";

/// The note after a caption whose file did not arrive, then shorter forms.
/// `lost` is empty when the leaf did not name the file.
pub(super) fn lost_notes(lost: &[SkippedAttachment]) -> Vec<String> {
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
    vec![
        format!("{LOST}{named}. You cannot open it; tell the sender.]"),
        LOST_SHORT.into(),
        String::new(),
    ]
}

/// A stored text split into the caption and the note of [`lost_notes`]. The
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

/// The files of a message as the agent reads them, each after a blank line:
/// the note with every detail, and a short form for a very long caption.
pub(super) async fn notes(
    tx: &mut SqliteConnection,
    binding_id: &str,
    event_id: &str,
    conversation: &ConversationId,
    target: Option<&ExportDir>,
    attachments: &[Attachment],
) -> Result<(String, String)> {
    let (mut notes, mut short) = (String::new(), String::new());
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
        let copy = target.and_then(|dir| exported(dir, conversation, &sha256, &summary));
        let manifest = crate::parse(file.get("manifest_id"))?;
        let place = copy.as_ref().map_or("not provided".into(), |path| {
            format!("local file {}", path.display())
        });
        short.push_str(&format!("\n\n[WhatsApp file: {place}]"));
        notes.push_str("\n\n");
        notes.push_str(&note(WHATSAPP_FILES, &manifest, &[(summary, copy)]));
    }
    Ok((notes, short))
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
        // The leaf gave up on a file it may have staged on an earlier try.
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
