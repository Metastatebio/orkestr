use super::*;
use orkestr_v2_contracts::whatsapp_transport::{Attachment, MediaKind, SendAction};
use orkestr_v2_contracts::{
    agent_attachment_ref, AttachmentReference, AttachmentState, AGENT_ATTACHMENT_FILES_MAX,
};
use orkestr_v2_store_sqlite::whatsapp_egress::{AttachmentClaim, FileCustody, ReplyPart};
use rustix::fs::{open, openat, Mode, OFlags};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::Path;

pub(super) async fn prepare_parts(
    store: &Store,
    credential: &str,
    export_root: &Path,
    reply: &FrozenReply<'_>,
) -> Result<Vec<ReplyPart>> {
    let (text, files) = markers(reply.text)?;
    let mut parts = Vec::new();
    if !text.trim().is_empty() {
        parts.push(message(text, None, None)?);
    }
    let mut total = 0;
    parts.extend(
        stage_files(
            store,
            credential,
            export_root,
            (reply.owner, reply.conversation),
            &reply.effect.to_string(),
            &files,
            &mut total,
        )
        .await?,
    );
    Ok(parts)
}

/// Stage marked agent files as verified file parts of the output `effect`.
/// `total` carries the byte budget across calls for one output.
pub(crate) async fn stage_files(
    store: &Store,
    credential: &str,
    export_root: &Path,
    (owner, conversation): (&OwnerId, &ConversationId),
    effect: &str,
    files: &[(Uuid, Uuid)],
    total: &mut u64,
) -> Result<Vec<ReplyPart>> {
    let mut parts = Vec::with_capacity(files.len());
    for &(manifest, reference) in files {
        let manifest = store
            .agent_attachment_manifest_authenticated(credential, owner, conversation, manifest)
            .await
            .map_err(|_| RuntimeStoreError::Fenced)?;
        let item = manifest
            .references
            .into_iter()
            .find(|item| item.reference_id == reference && item.state == AttachmentState::Available)
            .filter(|item| item.is_valid() && item.byte_length > 0)
            .ok_or(RuntimeStoreError::Fenced)?;
        *total += item.byte_length;
        if *total > MAX_BINARY as u64 {
            return Err(RuntimeStoreError::InvalidInput);
        }
        parts.push(file_part(export_root, effect, conversation, &item)?);
    }
    Ok(parts)
}

/// The file part of the Core attachment `item` of `conversation`, after its
/// delivery copy in `export_root` matched its size and digest. `effect` is the
/// output's durable effect; the content reference is stable across replay.
pub(crate) fn file_part(
    export_root: &Path,
    effect: &str,
    conversation: &ConversationId,
    item: &AttachmentReference,
) -> Result<ReplyPart> {
    let (attachment, file) = file_envelope(effect, conversation, item)?;
    verified_export(export_root, &file, &attachment, true)?;
    message(String::new(), Some(attachment), Some(file))
}

/// Build the send part after the delivery copy was verified during rendering.
pub(crate) fn prepared_file_part(
    effect: &str,
    conversation: &ConversationId,
    item: &AttachmentReference,
) -> Result<ReplyPart> {
    let (attachment, file) = file_envelope(effect, conversation, item)?;
    message(String::new(), Some(attachment), Some(file))
}

fn file_envelope(
    effect: &str,
    conversation: &ConversationId,
    item: &AttachmentReference,
) -> Result<(Attachment, FileCustody)> {
    let reference = item.reference_id;
    let token = format!(
        "{:x}",
        Sha256::digest(format!("whatsapp-reply-file:{effect}:{reference}"))
    );
    let object_key = format!(
        "{conversation}/{}{}",
        item.sha256,
        crate::message_attachments::extension(&item.media_type, &item.filename)
    );
    let file = FileCustody {
        source_reference_id: reference.to_string(),
        object_key,
        content_ref: token,
        byte_length: i64::try_from(item.byte_length)
            .map_err(|_| RuntimeStoreError::InvalidInput)?,
        sha256: item.sha256.clone(),
    };
    let attachment = Attachment {
        attachment_id: wire_id(&file.source_reference_id)?,
        content_ref: wire_id(&file.content_ref)?,
        filename: item.filename.clone(),
        media_kind: match item.media_type.as_str() {
            "image/jpeg" | "image/png" | "image/gif" | "image/webp" => MediaKind::Image,
            _ => MediaKind::Document,
        },
        media_type: item.media_type.clone(),
        size_bytes: decimal(file.byte_length)?,
        sha256: file
            .sha256
            .clone()
            .try_into()
            .map_err(|_| RuntimeStoreError::InvalidInput)?,
    };
    Ok((attachment, file))
}

pub(super) fn markers(text: &str) -> Result<(String, Vec<(Uuid, Uuid)>)> {
    let mut files = Vec::new();
    let mut retained = String::new();
    for line in text.split_inclusive('\n') {
        if let Some(pair) = agent_attachment_ref(line) {
            if !files.contains(&pair) {
                files.push(pair);
            }
        } else {
            retained.push_str(line);
        }
    }
    if files.len() > AGENT_ATTACHMENT_FILES_MAX {
        return Err(RuntimeStoreError::InvalidInput);
    }
    Ok((retained, files))
}

fn message(
    text: String,
    attachment: Option<Attachment>,
    file: Option<FileCustody>,
) -> Result<ReplyPart> {
    let action_json = serde_json::to_string(&SendAction::Message {
        text,
        attachment,
        quoted_provider_message_id: None,
    })
    .map_err(|_| RuntimeStoreError::InvalidInput)?;
    Ok(ReplyPart { action_json, file })
}

/// Read the owner-scoped Core export and verify bytes before handing them to the leaf.
pub(super) fn verified_export(
    root: &Path,
    custody: &FileCustody,
    attachment: &Attachment,
    sync: bool,
) -> Result<Vec<u8>> {
    let (directory, file_name) = custody
        .object_key
        .split_once('/')
        .ok_or(RuntimeStoreError::Fenced)?;
    let directory = Uuid::parse_str(directory)
        .map_err(|_| RuntimeStoreError::Fenced)?
        .to_string();
    let name = format!(
        "{}{}",
        attachment.sha256.as_str(),
        crate::message_attachments::extension(&attachment.media_type, &attachment.filename)
    );
    if name != file_name
        || attachment.sha256.as_str() != custody.sha256
        || !(1..=MAX_BINARY as i64).contains(&custody.byte_length)
    {
        return Err(RuntimeStoreError::Fenced);
    }
    let directory_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let export =
        open(root, directory_flags, Mode::empty()).map_err(|_| RuntimeStoreError::Unavailable)?;
    let dir = openat(&export, directory, directory_flags, Mode::empty())
        .map_err(|_| RuntimeStoreError::Unavailable)?;
    let mut source = std::fs::File::from(
        openat(
            &dir,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| RuntimeStoreError::Unavailable)?,
    );
    let metadata = source
        .metadata()
        .map_err(|_| RuntimeStoreError::Unavailable)?;
    if !metadata.is_file() || metadata.len() != custody.byte_length as u64 {
        return Err(RuntimeStoreError::Fenced);
    }
    let mut bytes = Vec::with_capacity(custody.byte_length as usize);
    (&mut source)
        .take(custody.byte_length as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| RuntimeStoreError::Unavailable)?;
    if bytes.len() as i64 != custody.byte_length
        || format!("{:x}", Sha256::digest(&bytes)) != custody.sha256
    {
        return Err(RuntimeStoreError::Fenced);
    }
    if sync {
        source
            .sync_all()
            .map_err(|_| RuntimeStoreError::Unavailable)?;
        std::fs::File::from(dir)
            .sync_all()
            .map_err(|_| RuntimeStoreError::Unavailable)?;
    }
    Ok(bytes)
}

pub(super) async fn release(
    transport: &ReplyTransport<'_>,
    request: &AttachmentReadRequest,
    write: impl FnOnce(&[u8]) -> io::Result<()>,
) -> Result<io::Result<()>> {
    let value = &request.value;
    let descriptor =
        serde_json::to_value(&value.attachment).map_err(|_| RuntimeStoreError::InvalidInput)?;
    let scope = store_scope(&value.scope);
    let claim = AttachmentClaim {
        scope: &scope,
        attempt_id: value.attempt_id.as_str(),
        descriptor: &descriptor,
    };
    let mut custody = None;
    transport
        .producer_store
        .with_whatsapp_attachment(
            transport.credential,
            transport.producer,
            &transport.peer,
            &claim,
            |file| {
                custody = Some(file.clone());
                Ok::<_, RuntimeStoreError>(())
            },
        )
        .await??;
    let custody = custody.ok_or(RuntimeStoreError::Fenced)?;
    let bytes = verified_export(transport.export_root, &custody, &value.attachment, false)?;
    let response = frame(
        &serde_json::json!({"kind":"response","id":request.id,"ok":true,"value":custody.content_ref}),
        &bytes,
    )
    .map_err(|_| RuntimeStoreError::InvalidInput)?;
    let mut queued = None;
    let checked = transport
        .producer_store
        .with_whatsapp_attachment(
            transport.credential,
            transport.producer,
            &transport.peer,
            &claim,
            |current| {
                if current != &custody {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                // Hand off the owned frame while the attempt and peer are fenced.
                queued = Some(response);
                Ok(())
            },
        )
        .await?;
    if let Err(error) = checked {
        return Ok(Err(error));
    }
    let response = queued.ok_or(RuntimeStoreError::Fenced)?;
    Ok(write(&response))
}
