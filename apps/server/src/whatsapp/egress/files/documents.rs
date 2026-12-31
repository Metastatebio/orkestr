//! The Markdown document that carries a reply too long for numbered parts.
//!
//! The relay sends such a reply as its first part, `… (full reply attached)`
//! and the footer, then the whole text as `reply-<sha256[:10]>.md`
//! (`text/markdown`). Core stores that document as an attachment object of the
//! conversation, writes its delivery copy into the attachment export
//! directory and queues it after the text as a file part, verified exactly
//! like a reply file (`automatic_reply_transport::file_part`).
//!
//! The document name is `relay::document_name` of the output's export ID, so a
//! replay names the same file. The import's request key and every attachment
//! ID derive from the output kind, export ID and the reply's table files: storing the
//! same output again replays the first import. A reply whose tables went as
//! text the first time and go as files now is another document.

use super::producer::{Document, Output};
use super::table_files;
use crate::message_attachments::{derived, export, ExportDir};
use crate::whatsapp::automatic_reply_transport::file_part;
use orkestr_v2_application::runtime::{Result, RuntimeStoreError};
use orkestr_v2_contracts::{
    AttachmentBundle, AttachmentContent, AttachmentImportRequest, AttachmentManifest,
    AttachmentReference, AttachmentReferenceMapping, AttachmentState, ConversationId, OwnerId,
};
use orkestr_v2_store_sqlite::{
    attachment_store::{AttachmentError, StoredObject},
    whatsapp_egress::ReplyPart,
    Store,
};
use sha2::{Digest, Sha256};

/// Import request key prefix of a stored reply document.
pub const REQUEST_PREFIX: &str = "whatsapp-reply-document:";

/// The owner-scoped attachment store and export directory of one binding.
pub struct DocumentStore<'a> {
    pub store: &'a Store,
    /// The owner's credential (the attachment store authenticates the owner).
    pub credential: &'a str,
    pub owner: &'a OwnerId,
    pub conversation: &'a ConversationId,
    pub export: &'a ExportDir,
    /// The reply's other files.
    pub files: &'a [AttachmentReference],
}

impl DocumentStore<'_> {
    /// The verified file part of `output.document` for the output group
    /// `effect`, after the document is stored and its delivery copy written;
    /// `None` without a document.
    pub async fn file_part(&self, output: &Output, effect: &str) -> Result<Option<ReplyPart>> {
        let Some(document) = &output.document else {
            return Ok(None);
        };
        let mut key = format!("{REQUEST_PREFIX}{}:{}", output.kind.id, output.export_id);
        let mut digest = Sha256::new();
        let mut tables = false;
        for file in self.files.iter().filter(|file| table_files::is_table(file)) {
            digest.update(file.reference_id);
            tables = true;
        }
        if tables {
            key.push_str(&format!(":{}", &format!("{:x}", digest.finalize())[..16]));
        }
        let file = generated(document);
        let request = import_request(self.owner, self.conversation, &key, &[file])?;
        let (reference, bytes) = match self
            .store
            .import_attachment_bundle_authenticated(
                self.credential,
                self.owner,
                self.conversation,
                &request,
            )
            .await
        {
            Ok(receipt) => {
                let reference = receipt.manifest.references.into_iter().next();
                let reference = reference.ok_or(RuntimeStoreError::Fenced)?;
                (reference, document.text.as_bytes().to_vec())
            }
            // Stored before an interrupted enqueue and rendered differently
            // since: the first document stays.
            Err(AttachmentError::Conflict) => self.imported(&request).await?,
            Err(error) => return Err(store_error(error)),
        };
        if reference.state != AttachmentState::Available {
            return Err(RuntimeStoreError::Fenced);
        }
        // Content-addressed: a replay finds the copy already there. A copy
        // that cannot be written must not hold the reply back.
        export(
            self.export,
            self.conversation,
            &reference.sha256,
            &reference.media_type,
            &reference.filename,
            &bytes,
        )
        .ok_or(RuntimeStoreError::InvalidInput)?;
        file_part(&self.export.dir, effect, self.conversation, &reference).map(Some)
    }

    /// The document stored earlier under the IDs of `request`.
    async fn imported(
        &self,
        request: &AttachmentImportRequest,
    ) -> Result<(AttachmentReference, Vec<u8>)> {
        let manifest = &request.target_manifest;
        let (reference, stored) = self
            .store
            .download_attachment_authenticated(
                self.credential,
                self.owner,
                self.conversation,
                manifest.manifest_id,
                manifest.references[0].reference_id,
            )
            .await
            .map_err(store_error)?;
        match stored {
            StoredObject::Plain(bytes) => Ok((reference, bytes)),
            StoredObject::Sealed { .. } => Err(RuntimeStoreError::Conflict),
        }
    }
}

fn generated(document: &Document) -> Generated<'_> {
    Generated {
        filename: &document.filename,
        media_type: super::relay::DOCUMENT_MIMETYPE,
        bytes: document.text.as_bytes(),
    }
}

/// One generated file to store.
pub struct Generated<'a> {
    pub filename: &'a str,
    pub media_type: &'a str,
    pub bytes: &'a [u8],
}

/// The import of `files` into `conversation`, with IDs derived from `key`.
pub(super) fn import_request(
    owner: &OwnerId,
    conversation: &ConversationId,
    key: &str,
    files: &[Generated<'_>],
) -> Result<AttachmentImportRequest> {
    if files.is_empty() || files.iter().any(|file| file.bytes.is_empty()) {
        return Err(RuntimeStoreError::InvalidInput);
    }
    let source: Vec<AttachmentReference> = files
        .iter()
        .enumerate()
        .map(|(index, file)| AttachmentReference {
            reference_id: derived(key, &format!("source-{index}")),
            message_id: None,
            filename: file.filename.to_owned(),
            media_type: file.media_type.to_owned(),
            byte_length: file.bytes.len() as u64,
            sha256: format!("{:x}", Sha256::digest(file.bytes)),
            state: AttachmentState::Available,
        })
        .collect();
    let target: Vec<AttachmentReference> = source
        .iter()
        .enumerate()
        .map(|(index, reference)| AttachmentReference {
            reference_id: derived(key, &format!("target-{index}")),
            ..reference.clone()
        })
        .collect();
    let manifest = |id: &str, conversation: ConversationId, references: &[AttachmentReference]| {
        AttachmentManifest {
            schema_version: 1,
            manifest_id: derived(key, id),
            owner_id: owner.clone(),
            conversation_id: conversation,
            references: references.to_vec(),
        }
    };
    Ok(AttachmentImportRequest {
        request_key: key.to_owned(),
        source: AttachmentBundle {
            manifest: manifest(
                "source-manifest",
                ConversationId(derived(key, "source-conversation")),
                &source,
            ),
            contents: source
                .iter()
                .zip(files)
                .map(|(reference, file)| AttachmentContent {
                    reference_id: reference.reference_id,
                    bytes: file.bytes.to_vec(),
                })
                .collect(),
        },
        target_manifest: manifest("target-manifest", conversation.clone(), &target),
        mapping: source
            .iter()
            .zip(&target)
            .map(|(source, target)| AttachmentReferenceMapping {
                source_reference_id: source.reference_id,
                target_reference_id: target.reference_id,
            })
            .collect(),
    })
}

pub(super) fn store_error(error: AttachmentError) -> RuntimeStoreError {
    match error {
        AttachmentError::Invalid => RuntimeStoreError::InvalidInput,
        AttachmentError::Conflict => RuntimeStoreError::Conflict,
        AttachmentError::Unavailable => RuntimeStoreError::Unavailable,
        // Not authorized for this owner, gone, or no key to seal it for.
        AttachmentError::Unauthorized
        | AttachmentError::NotFound
        | AttachmentError::Removed
        | AttachmentError::Inert
        | AttachmentError::EncryptionKeyRequired => RuntimeStoreError::Fenced,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn import_ids_follow_the_key_and_the_manifest_is_valid() {
        let owner = OwnerId(Uuid::from_u128(1));
        let conversation = ConversationId(Uuid::from_u128(2));
        let document = Document {
            filename: super::super::relay::document_name("export"),
            text: "# Long reply\n\nBody".into(),
        };
        let first = import_request(
            &owner,
            &conversation,
            "whatsapp-reply-document:k",
            &[generated(&document)],
        )
        .unwrap();
        let again = import_request(
            &owner,
            &conversation,
            "whatsapp-reply-document:k",
            &[generated(&document)],
        )
        .unwrap();
        assert_eq!(
            serde_json::to_string(&first).unwrap(),
            serde_json::to_string(&again).unwrap()
        );
        assert!(first.target_manifest.is_valid());
        assert!(first.source.manifest.is_valid());
        let target = &first.target_manifest.references[0];
        assert_eq!(target.media_type, "text/markdown");
        assert_eq!(target.byte_length, 18);
        assert_ne!(
            first.source.manifest.conversation_id,
            first.target_manifest.conversation_id
        );
        let empty = Document {
            filename: document.filename.clone(),
            text: String::new(),
        };
        assert!(matches!(
            import_request(&owner, &conversation, "k", &[generated(&empty)]),
            Err(RuntimeStoreError::InvalidInput)
        ));
    }
}
