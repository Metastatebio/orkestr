use super::completion::{binding, event_by_id, Event};
use super::*;
use crate::attachment_store::{import_in, validate_import, AttachmentError};
use orkestr_v2_contracts::whatsapp_transport::ingress::{
    InboundAttachment, MediaLimits, MAX_MEDIA_BYTES,
};
use orkestr_v2_contracts::whatsapp_transport::{Attachment, InboundChange, MediaKind};
use orkestr_v2_contracts::{
    AttachmentBundle, AttachmentContent, AttachmentImportRequest, AttachmentManifest,
    AttachmentReference, AttachmentReferenceMapping, AttachmentState, MessageId,
};
use sha2::{Digest, Sha256};
use sqlx::{Row, SqliteConnection};
use std::collections::HashSet;
use uuid::Uuid;

pub(super) const PER_INPUT: usize = 8;
const STAGED_BYTES: i64 = 64 * 1024 * 1024;
const IMAGE_BYTES: usize = 10 * 1024 * 1024;
const IMAGES: &[&str] = &["image/jpeg", "image/png", "image/gif", "image/webp"];
const DOCUMENTS: &[&str] = &["application/pdf", "text/plain"];

fn cap(kind: MediaKind) -> Option<(usize, &'static [&'static str])> {
    match kind {
        MediaKind::Image => Some((IMAGE_BYTES, IMAGES)),
        MediaKind::Document => Some((MAX_MEDIA_BYTES, DOCUMENTS)),
        _ => None,
    }
}

pub fn media_limits(kind: MediaKind) -> Option<MediaLimits> {
    let (max_bytes, mimes) = cap(kind)?;
    Some(MediaLimits {
        max_bytes,
        mime_types: mimes.iter().map(|mime| (*mime).into()).collect(),
    })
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

pub(super) fn filename(name: &str, media_type: &str) -> String {
    if !name.is_empty() {
        return name.into();
    }
    match media_type {
        "image/jpeg" => "attachment.jpg",
        "image/png" => "attachment.png",
        "image/gif" => "attachment.gif",
        "image/webp" => "attachment.webp",
        "application/pdf" => "attachment.pdf",
        "text/plain" => "attachment.txt",
        _ => "attachment",
    }
    .into()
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
    pub async fn stage_whatsapp_attachment(
        &self,
        session: &Session<'_>,
        scope: &BindingScope<'_>,
        event_id: &str,
        attachment: &InboundAttachment,
        bytes: Vec<u8>,
    ) -> Result<String> {
        let (limit, mimes) = cap(attachment.media_kind).ok_or(StoreError::Invalid)?;
        let size = counter(attachment.size_bytes.as_str())?;
        if bytes.is_empty()
            || bytes.len() > limit
            || bytes.len() as u64 != size
            || !mimes.contains(&attachment.media_type.as_str())
            || format!("{:x}", Sha256::digest(&bytes)) != attachment.sha256.as_str()
        {
            return Err(StoreError::Invalid);
        }
        let name = filename(&attachment.filename, &attachment.media_type);
        let reference = AttachmentReference {
            reference_id: Uuid::new_v4(),
            message_id: None,
            filename: name,
            media_type: attachment.media_type.clone(),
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
        let request = AttachmentImportRequest {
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
        Ok(content_ref)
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
                && entry.filename == filename(&attachment.filename, &attachment.media_type)
                && entry.media_type == attachment.media_type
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
