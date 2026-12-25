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
    /// Store one file of a reserved message, then copy the bytes for the
    /// agents. The stored object is sealed for the owner's browsers, so this is
    /// the only moment Core can make that copy. A repeated stage makes it again.
    pub async fn stage_whatsapp_attachment(
        &self,
        session: &Session<'_>,
        scope: &BindingScope<'_>,
        event_id: &str,
        attachment: &InboundAttachment,
        bytes: Vec<u8>,
    ) -> Result<String> {
        let size = counter(attachment.size_bytes.as_str())?;
        if bytes.is_empty()
            || bytes.len() > MAX_MEDIA_BYTES
            || bytes.len() as u64 != size
            || format!("{:x}", Sha256::digest(&bytes)) != attachment.sha256.as_str()
        {
            return Err(StoreError::Invalid);
        }
        let media_type = media_type(&attachment.media_type);
        let reference = AttachmentReference {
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
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        verify_session(&mut tx, session).await?;
        let binding = binding(&mut tx, session.account_id, scope).await?;
        let event = event_by_id(&mut tx, scope.binding_id, event_id).await?;
        if binding.state != "enabled"
            || !event.granted(&binding)
            || !binding.attachments_enabled
            || !event.expects_media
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
                || previous.filename != reference.filename
                || previous.media_type != reference.media_type
                || previous.media_kind != media_kind(attachment.media_kind)
                || previous.state == "discarded"
            {
                return Err(StoreError::Conflict);
            }
            tx.commit().await.map_err(db)?;
            self.copy_for_agents(binding.destination()?.1, reference, bytes)
                .await;
            return Ok(previous.content_ref);
        }
        if event.state == "admitted" {
            return Err(StoreError::Conflict);
        }
        stage_capacity(&mut tx, scope.binding_id, event_id, size as i64).await?;
        let (owner, conversation) = binding.destination()?;
        let source = AttachmentManifest {
            schema_version: 1,
            manifest_id: Uuid::new_v4(),
            owner_id: owner.clone(),
            conversation_id: conversation.clone(),
            references: vec![reference.clone()],
        };
        let target = AttachmentManifest {
            manifest_id: Uuid::new_v4(),
            references: vec![AttachmentReference {
                reference_id: Uuid::new_v4(),
                ..reference.clone()
            }],
            ..source.clone()
        };
        let target_id = target.references[0].reference_id;
        let mut request = AttachmentImportRequest {
            request_key: format!("wa-ingress-stage:{}", target.manifest_id),
            target_manifest: target,
            mapping: vec![AttachmentReferenceMapping {
                source_reference_id: reference.reference_id,
                target_reference_id: target_id,
            }],
            source: AttachmentBundle {
                manifest: source,
                contents: vec![AttachmentContent {
                    reference_id: reference.reference_id,
                    bytes,
                }],
            },
        };
        let valid = validate_import(&request, &owner, &conversation).map_err(attachment_error)?;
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
        self.copy_for_agents(conversation, reference, bytes).await;
        Ok(content_ref)
    }

    /// A failed copy never fails the message: admission looks for the copy and
    /// tells the agent when it is missing.
    async fn copy_for_agents(
        &self,
        conversation: ConversationId,
        file: AttachmentReference,
        bytes: Vec<u8>,
    ) {
        let Some(target) = self.whatsapp_chat_rules.attachment_export.get().cloned() else {
            return;
        };
        let copied = tokio::task::spawn_blocking(move || {
            export(
                &target,
                &conversation,
                &file.sha256,
                &file.media_type,
                &file.filename,
                &bytes,
            )
            .is_some()
        });
        if !copied.await.unwrap_or(false) {
            eprintln!("ALERT whatsapp_attachment_copy_failed");
        }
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

pub(super) fn skipped(change: &InboundChange) -> &[SkippedAttachment] {
    match change {
        InboundChange::Message { skipped, .. } | InboundChange::Edit { skipped, .. } => skipped,
        InboundChange::Delete {} => &[],
    }
}

/// The notes the agent reads for a message's files, each after a blank line.
pub(super) async fn notes(
    tx: &mut SqliteConnection,
    binding_id: &str,
    event_id: &str,
    conversation: &ConversationId,
    target: Option<&ExportDir>,
    change: &InboundChange,
) -> Result<String> {
    let mut notes = String::new();
    for attachment in attachments(change) {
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
        let summary = MessageAttachmentSummary {
            attachment_id: file.get("reference_id"),
            filename: file.get("filename"),
            media_type: file.get("media_type"),
            byte_length: file.get::<i64, _>("size_bytes") as u64,
        };
        let sha256: String = file.get("sha256");
        let copy = target.and_then(|dir| exported(dir, conversation, &sha256, &summary));
        let manifest = crate::parse(file.get("manifest_id"))?;
        notes.push_str("\n\n");
        notes.push_str(&note(WHATSAPP_FILES, &manifest, &[(summary, copy)]));
    }
    for file in skipped(change) {
        let media_type = media_type(&file.media_type);
        let name = clean_filename(&file.filename, &media_type);
        let size = file
            .size_bytes
            .as_ref()
            .map_or(String::new(), |size| format!(", {} bytes", size.as_str()));
        let reason = match file.reason {
            SkipReason::TooLarge => "it is larger than the 16 MiB limit",
            SkipReason::Unavailable => "WhatsApp did not deliver its content",
        };
        notes.push_str(&format!(
            "\n\n[WhatsApp file not received: {name} ({media_type}{size}): {reason}. You cannot open it; tell the sender.]"
        ));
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
            Ok(!skipped(change).is_empty())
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
