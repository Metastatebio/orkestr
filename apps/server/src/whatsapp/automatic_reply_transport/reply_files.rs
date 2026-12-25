use super::{svg_archive, *};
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
        *total += sent_length(&item);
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
/// An SVG goes as a ZIP document ([`svg_archive`]).
pub(crate) fn file_part(
    export_root: &Path,
    effect: &str,
    conversation: &ConversationId,
    item: &AttachmentReference,
) -> Result<ReplyPart> {
    let (mut attachment, mut file) = file_envelope(effect, conversation, item)?;
    let bytes = verified_export(export_root, &file, &attachment, true)?;
    if svg_archive::needed(item) {
        as_archive(&bytes, &mut attachment, &mut file)?;
    }
    message(String::new(), Some(attachment), Some(file))
}

/// Build the send part after the delivery copy was verified during rendering.
/// Only an SVG is read again, for the digest of its archive.
pub(crate) fn prepared_file_part(
    export_root: Option<&Path>,
    effect: &str,
    conversation: &ConversationId,
    item: &AttachmentReference,
) -> Result<ReplyPart> {
    if svg_archive::needed(item) {
        let root = export_root.ok_or(RuntimeStoreError::Fenced)?;
        return file_part(root, effect, conversation, item);
    }
    let (attachment, file) = file_envelope(effect, conversation, item)?;
    message(String::new(), Some(attachment), Some(file))
}

/// Describe the archive of `source` in place of the file itself. The object
/// key keeps naming the delivery copy the archive is built from.
fn as_archive(source: &[u8], attachment: &mut Attachment, file: &mut FileCustody) -> Result<()> {
    let archive = svg_archive::archive(&attachment.filename, source);
    file.byte_length = i64::try_from(archive.len()).map_err(|_| RuntimeStoreError::InvalidInput)?;
    file.sha256 = format!("{:x}", Sha256::digest(&archive));
    attachment.filename.push_str(".zip");
    attachment.media_type = svg_archive::MEDIA_TYPE.into();
    attachment.media_kind = MediaKind::Document;
    attachment.size_bytes = decimal(file.byte_length)?;
    attachment.sha256 = file
        .sha256
        .clone()
        .try_into()
        .map_err(|_| RuntimeStoreError::InvalidInput)?;
    Ok(())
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

/// Read the owner-scoped Core export and verify bytes before handing them to
/// the leaf. An archived SVG is built again from its verified delivery copy.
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
    let archived = custody.archived_sha256();
    let source_name = custody.source_name(&attachment.filename);
    let digest = archived.unwrap_or(&custody.sha256);
    let length = match archived {
        Some(_) => custody.byte_length - svg_archive::overhead(source_name) as i64,
        None => custody.byte_length,
    };
    let directory = Uuid::parse_str(directory)
        .map_err(|_| RuntimeStoreError::Fenced)?
        .to_string();
    // An archive no longer carries the media type that named its source, so
    // the recorded name must be the digest and a plain extension.
    let named = match archived {
        Some(digest) => file_name.strip_prefix(digest).is_some_and(|extension| {
            extension
                .bytes()
                .all(|byte| byte == b'.' || byte.is_ascii_alphanumeric())
        }),
        None => {
            file_name
                == format!(
                    "{digest}{}",
                    crate::message_attachments::extension(
                        &attachment.media_type,
                        &attachment.filename
                    )
                )
        }
    };
    if !named
        || attachment.sha256.as_str() != custody.sha256
        || !(1..=MAX_BINARY as i64).contains(&length)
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
            file_name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| RuntimeStoreError::Unavailable)?,
    );
    let metadata = source
        .metadata()
        .map_err(|_| RuntimeStoreError::Unavailable)?;
    if !metadata.is_file() || metadata.len() != length as u64 {
        return Err(RuntimeStoreError::Fenced);
    }
    let mut bytes = Vec::with_capacity(length as usize);
    (&mut source)
        .take(length as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| RuntimeStoreError::Unavailable)?;
    if bytes.len() as i64 != length || format!("{:x}", Sha256::digest(&bytes)) != digest {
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
    if archived.is_some() {
        let archive = svg_archive::archive(source_name, &bytes);
        if format!("{:x}", Sha256::digest(&archive)) != custody.sha256 {
            return Err(RuntimeStoreError::Fenced);
        }
        return Ok(archive);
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
