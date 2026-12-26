//! Attach and Paste text from the web UI.

// The files are stored in the conversation attachment store (idempotent per request key) and
// written as local files the provider can open, `<dir>/<conversation>/<sha256><ext>`, like the
// WhatsApp adapter does. The receipt carries a note naming each file and its local path; the UI
// appends it to the message, so the model sees the file. Nothing here admits input.
use crate::archived_history_http::owner_credential;
use crate::*;
use axum::extract::{rejection::JsonRejection, DefaultBodyLimit, Path};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

/// Base64 of 16 MiB plus JSON framing.
const BODY_MAX: usize = 24 * 1024 * 1024;

/// Environment keys for the local copies the provider opens.
pub const EXPORT_DIR_ENV: &str = "ORKESTR_V2_ATTACHMENT_EXPORT_DIR";
pub const EXPORT_GROUP_ENV: &str = "ORKESTR_V2_ATTACHMENT_EXPORT_GROUP";

pub(crate) fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/api/v2/conversations/{id}/message-attachments",
            post(native_upload),
        )
        .layer(DefaultBodyLimit::max(BODY_MAX))
}

pub use orkestr_v2_store_sqlite::attachment_files::ExportDir;
pub(crate) use orkestr_v2_store_sqlite::attachment_files::{export, extension, note, APP_FILES};

/// Where local copies go: the operator directory, else `<home>/message-attachments`.
pub fn export_dir_from_env(home: &std::path::Path) -> ExportDir {
    let dir = std::env::var_os(EXPORT_DIR_ENV)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join("message-attachments"));
    let gid = std::env::var(EXPORT_GROUP_ENV)
        .ok()
        .and_then(|name| group_id(&name));
    ExportDir { dir, gid }
}
fn group_id(name: &str) -> Option<u32> {
    let groups = std::fs::read_to_string("/etc/group").ok()?;
    groups.lines().find_map(|line| {
        let mut parts = line.split(':');
        (parts.next()? == name).then(|| parts.nth(1)?.parse().ok())?
    })
}

pub(crate) fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let value = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        } as u32)
    };
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let trimmed: &[u8] = {
        let mut end = clean.len();
        while end > 0 && clean[end - 1] == b'=' {
            end -= 1;
        }
        if clean.len() - end > 2 {
            return None;
        }
        &clean[..end]
    };
    if trimmed.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(trimmed.len() * 3 / 4);
    for chunk in trimmed.chunks(4) {
        let mut acc = 0u32;
        for (i, c) in chunk.iter().enumerate() {
            acc |= value(*c)? << (18 - 6 * i);
        }
        let bytes = acc.to_be_bytes();
        out.extend_from_slice(&bytes[1..chunk.len()]);
    }
    Some(out)
}

/// Deterministic UUID (v4 layout) from a request key and a label, so a
/// replayed upload names the same manifest and references.
pub(crate) fn derived(key: &str, label: &str) -> Uuid {
    let digest = Sha256::digest(format!("orkestr-v2-message-attachment\0{key}\0{label}"));
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_random_bytes(bytes).into_uuid()
}

fn invalid() -> Error {
    Error(
        StatusCode::BAD_REQUEST,
        "invalid_attachment",
        "Invalid attachment upload",
    )
}
fn too_large() -> Error {
    Error(
        StatusCode::PAYLOAD_TOO_LARGE,
        "attachment_too_large",
        "Attachments are limited to 16 MiB per message",
    )
}

fn decoded(upload: &MessageAttachmentUpload) -> Result<Vec<Vec<u8>>, Error> {
    if !upload.is_valid() {
        return Err(invalid());
    }
    let mut total = 0usize;
    let mut out = Vec::with_capacity(upload.files.len());
    for file in &upload.files {
        let bytes = decode_base64(&file.content_base64).ok_or_else(invalid)?;
        if bytes.is_empty() {
            return Err(invalid());
        }
        total += bytes.len();
        if total > MESSAGE_ATTACHMENT_BYTES_MAX {
            return Err(too_large());
        }
        out.push(bytes);
    }
    Ok(out)
}

pub(crate) async fn native_upload(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<MessageAttachmentUpload>, JsonRejection>,
) -> Result<Response, Error> {
    let (owner, credential) = owner_credential(&state, &headers).await?;
    let conversation = Uuid::parse_str(&id)
        .ok()
        .filter(|id| !id.is_nil())
        .map(ConversationId)
        .ok_or_else(invalid)?;
    let Json(upload) = body.map_err(|_| invalid())?;
    let contents = decoded(&upload)?;
    let key = &upload.request_key;
    let reference = |file: &MessageAttachmentFile, bytes: &[u8], id: Uuid| AttachmentReference {
        reference_id: id,
        message_id: None,
        filename: file.filename.clone(),
        media_type: file.media_type.clone(),
        byte_length: bytes.len() as u64,
        sha256: format!("{:x}", Sha256::digest(bytes)),
        state: AttachmentState::Available,
    };
    let source: Vec<AttachmentReference> = upload
        .files
        .iter()
        .zip(&contents)
        .enumerate()
        .map(|(i, (f, b))| reference(f, b, derived(key, &format!("source-{i}"))))
        .collect();
    let target: Vec<AttachmentReference> = source
        .iter()
        .enumerate()
        .map(|(i, r)| AttachmentReference {
            reference_id: derived(key, &format!("target-{i}")),
            ..r.clone()
        })
        .collect();
    let manifest_id = derived(key, "target-manifest");
    let request = AttachmentImportRequest {
        request_key: format!("ui-attach-{key}"),
        source: AttachmentBundle {
            manifest: AttachmentManifest {
                schema_version: 1,
                manifest_id: derived(key, "source-manifest"),
                owner_id: owner.clone(),
                conversation_id: ConversationId(derived(key, "source-conversation")),
                references: source.clone(),
            },
            contents: source
                .iter()
                .zip(&contents)
                .map(|(r, b)| AttachmentContent {
                    reference_id: r.reference_id,
                    bytes: b.clone(),
                })
                .collect(),
        },
        target_manifest: AttachmentManifest {
            schema_version: 1,
            manifest_id,
            owner_id: owner.clone(),
            conversation_id: conversation.clone(),
            references: target.clone(),
        },
        mapping: source
            .iter()
            .zip(&target)
            .map(|(a, b)| AttachmentReferenceMapping {
                source_reference_id: a.reference_id,
                target_reference_id: b.reference_id,
            })
            .collect(),
    };
    state
        .store
        .import_attachment_bundle_authenticated(&credential, &owner, &conversation, &request)
        .await
        .map_err(|error| {
            use orkestr_v2_store_sqlite::attachment_store::AttachmentError as E;
            match error {
                E::Unauthorized => unauthorized(),
                E::NotFound => Error(StatusCode::NOT_FOUND, "not_found", "Conversation not found"),
                E::Invalid => invalid(),
                E::EncryptionKeyRequired => Error(
                    StatusCode::CONFLICT,
                    "attachment_encryption_key_required",
                    "Attachments are stored encrypted for your browser keys, and none is enrolled. Open the app in your browser to enroll it, then retry",
                ),
                E::Conflict | E::Removed => Error(
                    StatusCode::CONFLICT,
                    "attachment_conflict",
                    "This upload key was used for different files",
                ),
                _ => Error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "attachment_unavailable",
                    "Attachment store unavailable",
                ),
            }
        })?;
    let export_dir = state.attachment_export.clone();
    let files: Vec<(MessageAttachmentSummary, Option<PathBuf>)> = target
        .iter()
        .zip(contents)
        .map(|(r, bytes)| {
            let path = export_dir.as_ref().and_then(|dir| {
                export(
                    dir,
                    &conversation,
                    &r.sha256,
                    &r.media_type,
                    &r.filename,
                    &bytes,
                )
            });
            (
                MessageAttachmentSummary {
                    attachment_id: r.reference_id.to_string(),
                    filename: r.filename.clone(),
                    media_type: r.media_type.clone(),
                    byte_length: r.byte_length,
                },
                path,
            )
        })
        .collect();
    let receipt = MessageAttachmentReceipt {
        manifest_id: Some(manifest_id),
        note: note(APP_FILES, &manifest_id, &files),
        attachments: files.into_iter().map(|(f, _)| f).collect(),
    };
    Ok(Json(receipt).into_response())
}

#[cfg(test)]
#[path = "message_attachments_tests.rs"]
mod tests;
