//! Files a connected assistant hands to a chat, and the list of all files the
//! chats' agents can open.
//!
//! A file goes where WhatsApp files go: sealed in the chat's attachment store,
//! with a copy the agents read. The message naming it is admitted in the same
//! transaction as the stored file.
use super::{
    bridge_tools::{identifier, send_room, target, unrestricted, ToolResult, FAILED, HOURLY_LIMIT},
    listed_conversations_on, Access, Principal, SendError, SendRequest, Sent,
};
use crate::{
    attachment_files::{self, clean_filename, export, note, publish, Copies, ExportDir, APP_FILES},
    attachment_store::{validate_import, AttachmentError},
    db,
    whatsapp::ingress::media::{import_request, media_type},
    Store,
};
use orkestr_v2_application::Result;
use orkestr_v2_contracts::{
    agent_attachment_type, whatsapp_transport::ingress::MAX_MEDIA_BYTES, AttachmentReference,
    AttachmentState, ConversationId, EncryptedUploadStart, MessageAttachmentSummary, OwnerId,
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::{Row, SqliteConnection};
use std::{collections::HashMap, path::PathBuf, time::Duration};
use uuid::Uuid;

/// The list of files, beside the copies it names.
const INDEX: &str = "files.tsv";
const INDEX_HEAD: &str = "time (UTC)\tchat\tfile name\ttype\tbytes\tSHA-256\tpath\n";

/// Largest file an assistant can hand over: the limit of WhatsApp files.
pub const FILE_MAX_BYTES: usize = MAX_MEDIA_BYTES;

/// A received file with the name and type its sender gave.
pub struct SentFile {
    pub name: String,
    pub media_type: String,
    pub bytes: Vec<u8>,
    /// When the assistant asked to send it. Its access token must have been
    /// valid then; the grant and the token must not be revoked now.
    pub asked_at_ms: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct StoredFile {
    pub name: String,
    pub mime: String,
    pub size: u64,
    pub sha256: String,
}

/// A file of a chat an assistant may fetch.
#[derive(Clone, Debug, Serialize)]
pub struct ChatFile {
    pub id: String,
    pub name: String,
    pub mime: String,
    pub size: u64,
    /// Unknown for a file encrypted in the web app.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    pub added_at: String,
    /// `agent` for a file the chat's agent attached, else `chat`.
    pub from: &'static str,
    #[serde(skip)]
    path: PathBuf,
}

/// The sender's type, else the one its name tells.
fn file_type(name: &str, given: &str) -> String {
    let given = media_type(given);
    if given != "application/octet-stream" {
        return given;
    }
    agent_attachment_type(name, None).map_or(given, str::to_owned)
}

impl Store {
    /// Where `write_file_index` writes, while copies have a place.
    pub fn file_index_path(&self) -> Option<PathBuf> {
        let export = self.whatsapp_chat_rules.attachment_export.get()?;
        Some(export.dir.join(INDEX))
    }

    /// Store one file in a chat and hand it to the chat's agent. `request.text`
    /// is the sender's note. A repeated request names the first message and
    /// stores nothing; its file is then `None`.
    pub async fn mcp_send_file(
        &self,
        bearer: &str,
        resource: &str,
        request: SendRequest<'_>,
        file: SentFile,
        now: i64,
    ) -> std::result::Result<(Sent, Option<StoredFile>), SendError> {
        let copies = self.whatsapp_chat_rules.attachment_export.get();
        let copies = copies.cloned().ok_or("connector_files_unavailable")?;
        if file.bytes.is_empty() || file.bytes.len() > FILE_MAX_BYTES {
            return Err("file_size_invalid".into());
        }
        let principal = self
            .mcp_principal_asked(bearer, resource, file.asked_at_ms, now)
            .await
            .map_err(|_| FAILED)?
            .ok_or("bridge_grant_revoked")?;
        let (owner, conversation) = self
            .file_scope(&principal, Access::Message, request.thread_id)
            .await?;
        // One file at a time, from the checks to the saved message.
        static SENDING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let _sending = SENDING.lock().await;
        let earlier = self.mcp_file_receipt(&principal, request.thread_id, request.request_id);
        if let Some(sent) = earlier.await? {
            return Ok((sent, None));
        }
        let mut conn = self.pool.acquire().await.map_err(|_| FAILED)?;
        send_room(
            &mut conn,
            &principal.grant,
            &conversation.to_string(),
            now,
            HOURLY_LIMIT,
        )
        .await?;
        crate::production_runtime::ensure_queue_capacity(&mut conn, &owner)
            .await
            .map_err(|_| "bridge_queue_full")?;
        let kind = file_type(&file.name, &file.media_type);
        let reference = AttachmentReference {
            reference_id: Uuid::new_v4(),
            message_id: None,
            filename: clean_filename(&file.name, &kind),
            byte_length: file.bytes.len() as u64,
            sha256: format!("{:x}", Sha256::digest(&file.bytes)),
            media_type: kind,
            state: AttachmentState::Available,
        };
        let import = import_request(&owner, &conversation, &reference, file.bytes, "mcp-file:");
        let mut valid = validate_import(&import, &owner, &conversation).map_err(refused)?;
        valid.preseal(&mut conn).await.map_err(refused)?;
        drop(conn);
        // The copy comes first: the agent may start as soon as the message is in.
        // One whose message is then not saved stays, in no list; another message
        // may use it.
        let path = export(
            &copies,
            &conversation,
            &reference.sha256,
            &reference.media_type,
            &reference.filename,
            &import.source.contents[0].bytes,
        )
        .ok_or("connector_files_unavailable")?;
        let manifest = &import.target_manifest;
        let named = summary(&manifest.references[0]);
        let mut text = format!(
            "Connected assistant sent file {} ({}, {} bytes, SHA-256 {})",
            reference.filename, reference.media_type, reference.byte_length, reference.sha256
        );
        if !request.text.trim().is_empty() {
            text = format!("{text}\n{}", request.text.trim());
        }
        let files = note(APP_FILES, &manifest.manifest_id, &[(named, Some(path))]);
        text = format!("{text}\n\n{files}");
        let sent = self
            .mcp_admit_send(
                bearer,
                resource,
                SendRequest {
                    text: &text,
                    ..request
                },
                now,
                Some((valid, file.asked_at_ms)),
            )
            .await?;
        let stored = (!sent.duplicate).then_some(StoredFile {
            name: reference.filename,
            mime: reference.media_type,
            size: reference.byte_length,
            sha256: reference.sha256,
        });
        Ok((sent, stored))
    }

    /// Whether the principal may hand files to this chat, and the chat.
    pub async fn mcp_may_send_file(&self, principal: &Principal, thread: &str) -> ToolResult<()> {
        self.file_scope(principal, Access::Message, thread)
            .await
            .map(|_| ())
    }

    async fn file_scope(
        &self,
        principal: &Principal,
        access: Access,
        thread: &str,
    ) -> ToolResult<(OwnerId, ConversationId)> {
        if !identifier(thread) {
            return Err("bridge_thread_not_found");
        }
        let mut conn = self.pool.acquire().await.map_err(|_| FAILED)?;
        let chat = target(&mut conn, principal, access, thread).await?;
        if !principal.grant.files.allows(thread) {
            return Err("bridge_files_not_granted");
        }
        unrestricted(&mut conn, &chat.conversation_id).await?;
        let id = |value: &str| Uuid::parse_str(value).map_err(|_| FAILED);
        Ok((
            OwnerId(id(&principal.grant.owner_id)?),
            ConversationId(id(&chat.conversation_id)?),
        ))
    }

    /// The files of a chat that Core has a copy of, newest first.
    pub async fn mcp_chat_files(
        &self,
        principal: &Principal,
        thread: &str,
    ) -> ToolResult<Vec<ChatFile>> {
        self.chat_files(principal, thread, None).await
    }

    /// The files of a chat, or the one with this ID.
    async fn chat_files(
        &self,
        principal: &Principal,
        thread: &str,
        id: Option<&str>,
    ) -> ToolResult<Vec<ChatFile>> {
        let (_, conversation) = self.file_scope(principal, Access::Observe, thread).await?;
        let copies = self.whatsapp_chat_rules.attachment_export.get();
        let copies = copies.cloned().ok_or("connector_files_unavailable")?;
        let mut conn = self.pool.acquire().await.map_err(|_| FAILED)?;
        let recorded = files_on(&mut conn, Some(&conversation.to_string()), id)
            .await
            .map_err(|_| FAILED)?;
        drop(conn);
        if recorded.is_empty() {
            return Ok(Vec::new());
        }
        let one = id.is_some();
        let files = tokio::task::spawn_blocking(move || {
            let only = recorded.first().filter(|_| one).map(|file| &*file.stem);
            let stored = Copies::of(&copies, &conversation, only);
            let mut files: Vec<_> = recorded
                .into_iter()
                .filter_map(|recorded| {
                    let copy = stored.get(&recorded.stem, &recorded.file)?;
                    let sha256 = recorded.sha256().map(str::to_owned);
                    let file = recorded.file;
                    Some(ChatFile {
                        name: clean_filename(&file.filename, &file.media_type),
                        id: file.attachment_id,
                        mime: file.media_type,
                        size: file.byte_length,
                        sha256,
                        added_at: format!("{:.0}", copy.written),
                        from: if recorded.from_agent { "agent" } else { "chat" },
                        path: copy.path.clone(),
                    })
                })
                .collect();
            files.sort_by(|a, b| (&b.added_at, &b.id).cmp(&(&a.added_at, &a.id)));
            files
        });
        files.await.map_err(|_| FAILED)
    }

    /// One file of [`Store::mcp_chat_files`], open for reading.
    pub async fn mcp_open_chat_file(
        &self,
        principal: &Principal,
        thread: &str,
        id: &str,
    ) -> ToolResult<(ChatFile, std::fs::File)> {
        let mut files = self.chat_files(principal, thread, Some(id)).await?;
        let file = files.pop().ok_or("file_not_found")?;
        let (open, meta) = attachment_files::open(&file.path).ok_or("file_not_found")?;
        if meta.len() != file.size {
            return Err("file_not_found");
        }
        Ok((file, open))
    }

    /// Keep the list of files current until the task is dropped.
    pub async fn keep_file_index(self) {
        let (mut seen, mut failing, mut round) = (None, false, 0);
        loop {
            // Now and then from scratch: a renamed chat or a late copy.
            round = (round + 1) % 60;
            if round == 0 {
                seen = None;
            }
            let written = self.write_file_index(seen).await;
            if written.is_err() && !failing {
                eprintln!("file list: could not be written, trying again");
            }
            failing = written.is_err();
            seen = written.unwrap_or(None);
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
    }

    /// Rewrite the list of files the chats' agents can open, newest first, when
    /// files came or went since `seen`. Returns the state it now shows.
    pub async fn write_file_index(&self, seen: Option<FilesSeen>) -> Result<Option<FilesSeen>> {
        let Some(copies) = self.whatsapp_chat_rules.attachment_export.get().cloned() else {
            return Ok(None);
        };
        let mut tx = self.pool.begin().await.map_err(db)?;
        let now: FilesSeen = sqlx::query_as(
            "SELECT (SELECT coalesce(max(rowid),0) FROM attachment_manifests),
                    (SELECT count(*) FROM attachment_removals),
                    (SELECT count(*) FROM encrypted_uploads WHERE complete=1),
                    (SELECT count(*) FROM restricted_threads WHERE enabled=1),
                    (SELECT count(*) FROM whatsapp_ingress_media WHERE state='staged')",
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        if seen == Some(now) {
            return Ok(seen);
        }
        let owners: Vec<String> = sqlx::query_scalar("SELECT id FROM owners")
            .fetch_all(&mut *tx)
            .await
            .map_err(db)?;
        let mut chats = HashMap::new();
        for owner in owners {
            for chat in listed_conversations_on(&mut tx, &owner).await? {
                chats.insert(chat.conversation_id, chat.name);
            }
        }
        let mut files = Vec::new();
        for file in files_on(&mut tx, None, None).await? {
            if let Some(chat) = chats.get(&file.conversation.to_string()) {
                files.push((chat.clone(), file));
            }
        }
        tx.commit().await.map_err(db)?;
        tokio::task::spawn_blocking(move || write_index(&copies, files))
            .await
            .map_err(db)?
            .map_err(db)?;
        Ok(Some(now))
    }
}

/// One file on record in a chat.
struct Recorded {
    conversation: ConversationId,
    file: MessageAttachmentSummary,
    /// The stem of its copy's name: the digest, or an encrypted upload's ID.
    stem: String,
    from_agent: bool,
}

impl Recorded {
    fn sha256(&self) -> Option<&str> {
        (self.stem.len() == 64).then_some(self.stem.as_str())
    }
}

/// The files of one chat, or of all, or the one with this ID, without
/// restricted chats: those of the attachment store whose message is in, then the
/// app's encrypted uploads, whose copies carry the upload ID in place of the
/// digest.
async fn files_on(
    conn: &mut SqliteConnection,
    chat: Option<&str>,
    id: Option<&str>,
) -> Result<Vec<Recorded>> {
    // Said apart, so that one file is found by its key.
    let (stored, uploaded) = match id {
        Some(_) => ("o.reference_id=?2", "u.id=?2"),
        None => ("?2 IS NULL", "?2 IS NULL"),
    };
    let sql = format!(
        "WITH open(id) AS (SELECT conversation_id FROM conversation_directory
           WHERE ?1 IS NULL OR conversation_id=?1
           EXCEPT SELECT conversation_id FROM restricted_threads WHERE enabled=1)
         SELECT m.conversation_id,1 AS stored,
                (SELECT r.value FROM json_each(m.manifest_json,'$.references') r
                  WHERE json_extract(r.value,'$.reference_id')=o.reference_id) AS body,
                EXISTS(SELECT 1 FROM attachment_imports i
                  WHERE i.manifest_id=m.id AND i.request_key LIKE 'agent-attach:%') AS agent
           FROM attachment_manifests m
           JOIN attachment_objects o ON o.manifest_id=m.id AND o.removed=0
          WHERE m.conversation_id IN open AND {stored}
            AND NOT EXISTS(SELECT 1 FROM attachment_objects s
                 JOIN whatsapp_ingress_media w ON w.reference_id=s.reference_id AND w.state='staged'
                WHERE s.manifest_id=m.id)
         UNION ALL
         SELECT u.conversation_id,0,u.descriptor_json,0 FROM encrypted_uploads u
          WHERE u.complete=1 AND u.conversation_id IN open AND {uploaded}"
    );
    let rows = sqlx::query(&sql).bind(chat).bind(id).fetch_all(conn);
    let rows = rows.await.map_err(db)?;
    let mut files = Vec::new();
    for row in rows {
        let conversation = Uuid::parse_str(row.get("conversation_id")).map_err(db)?;
        let Some(body) = row.get::<Option<&str>, _>("body") else {
            continue;
        };
        let (file, stem) = if row.get("stored") {
            let file: AttachmentReference = serde_json::from_str(body).map_err(db)?;
            (summary(&file), file.sha256)
        } else {
            let file: EncryptedUploadStart = serde_json::from_str(body).map_err(db)?;
            let stem = file.upload_id.to_string();
            let file = MessageAttachmentSummary {
                attachment_id: stem.clone(),
                filename: file.filename,
                media_type: file.media_type,
                byte_length: file.plaintext_size,
            };
            (file, stem)
        };
        files.push(Recorded {
            conversation: ConversationId(conversation),
            file,
            stem,
            from_agent: row.get("agent"),
        });
    }
    Ok(files)
}

/// Newest stored file, removals, finished uploads, restricted chats, and
/// WhatsApp files whose message is not in yet.
pub type FilesSeen = (i64, i64, i64, i64, i64);

fn refused(error: AttachmentError) -> SendError {
    match error {
        AttachmentError::EncryptionKeyRequired => "attachment_encryption_key_required",
        AttachmentError::Invalid => "file_invalid",
        _ => FAILED,
    }
    .into()
}

fn summary(file: &AttachmentReference) -> MessageAttachmentSummary {
    MessageAttachmentSummary {
        attachment_id: file.reference_id.to_string(),
        filename: file.filename.clone(),
        media_type: file.media_type.clone(),
        byte_length: file.byte_length,
    }
}

fn write_index(copies: &ExportDir, files: Vec<(String, Recorded)>) -> std::io::Result<()> {
    let mut stored = HashMap::new();
    for (_, file) in &files {
        stored
            .entry(file.conversation.to_string())
            .or_insert_with(|| Copies::of(copies, &file.conversation, None));
    }
    let mut lines: Vec<(jiff::Timestamp, String)> = files
        .iter()
        .filter_map(|(chat, recorded)| {
            // Only what an agent can open.
            let stored = stored.get(&recorded.conversation.to_string())?;
            let file = &recorded.file;
            let copy = stored.get(&recorded.stem, file)?;
            let written = copy.shared.then_some(copy.written)?;
            let line = format!(
                "{written:.0}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                clean_filename(chat, ""),
                clean_filename(&file.filename, &file.media_type),
                file.media_type,
                file.byte_length,
                recorded.sha256().unwrap_or("-"),
                copy.path.display()
            );
            Some((written, line))
        })
        .collect();
    lines.sort_by(|a, b| b.cmp(a));
    lines.dedup();
    let mut text = String::from(INDEX_HEAD);
    text.extend(lines.iter().map(|(_, line)| line.as_str()));
    std::fs::create_dir_all(&copies.dir)?;
    publish(copies, &copies.dir.join(INDEX), text.as_bytes())
}
