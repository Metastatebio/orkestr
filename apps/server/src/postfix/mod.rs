//! Postfix custody ingress, reachable only through a local filesystem socket.

mod reader;
mod service;

pub use service::PostfixService;

use self::reader::RustInbox;
use axum::body::Bytes;
use orkestr_v2_mail_reader::{mime, MailFolder};
use orkestr_v2_store_sqlite::postfix_mail::{Consumer, Delivery, Reservation};
use orkestr_v2_store_sqlite::Store;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub(crate) fn tracker_folders(
    owner: uuid::Uuid,
    conversation: uuid::Uuid,
) -> Vec<(PathBuf, MailFolder, MailFolder)> {
    service::tracker_mailboxes()
        .into_iter()
        .filter(|box_| match box_.conversation_id {
            Some(id) => id == conversation,
            None => box_.owner_id == owner.to_string(),
        })
        .filter(|box_| box_.verify().is_ok())
        .map(|box_| {
            let sent = MailFolder::Mbox(box_.sent());
            (box_.profile, MailFolder::Maildir(box_.inbox), sent)
        })
        .collect()
}

const MIN_FREE_BYTES: u64 = 8_000_000_000;
const MAX_MESSAGE_BYTES: usize = 100 * 1024 * 1024;
const MAX_ENVELOPE_BYTES: usize = 8192;

#[derive(Debug)]
enum DispatchError {
    Configuration,
    Input,
    Binding,
    Custody,
}

impl From<std::io::Error> for DispatchError {
    fn from(_: std::io::Error) -> Self {
        Self::Configuration
    }
}

impl From<orkestr_v2_application::StoreError> for DispatchError {
    fn from(_: orkestr_v2_application::StoreError) -> Self {
        Self::Custody
    }
}

#[derive(Deserialize)]
struct Envelope {
    queue_id: String,
    sender: String,
    recipient: String,
    original_recipient: String,
}

impl Envelope {
    fn valid(&self) -> bool {
        !self.queue_id.is_empty()
            && self.queue_id.len() <= 64
            && self.queue_id.bytes().all(|b| b.is_ascii_alphanumeric())
            && !self.recipient.is_empty()
            && [&self.sender, &self.recipient, &self.original_recipient]
                .into_iter()
                .all(|s| s.len() <= 1024 && !s.chars().any(char::is_control))
    }

    fn custody_key(&self, queue_namespace: &str, mime_sha256: &str) -> String {
        let mut digest = Sha256::new();
        for field in [
            queue_namespace,
            &self.queue_id,
            &self.sender,
            &self.recipient,
            &self.original_recipient,
            mime_sha256,
        ] {
            digest.update((field.len() as u64).to_be_bytes());
            digest.update(field);
        }
        format!("{:x}", digest.finalize())
    }
}

struct Dispatcher {
    store: Store,
    queue_namespace: String,
    space_check_dir: PathBuf,
    mailboxes: BTreeMap<String, RustInbox>,
}

impl Dispatcher {
    async fn deliver(&self, envelope: Envelope, raw: Bytes) -> Result<(), DispatchError> {
        if !envelope.valid() || raw.is_empty() {
            return Err(DispatchError::Input);
        }
        let recipient = envelope.recipient.to_ascii_lowercase();
        let mailbox = self
            .mailboxes
            .get(&recipient)
            .or_else(|| {
                let (local, domain) = recipient.split_once('@')?;
                let (base, _) = local.split_once('+')?;
                self.mailboxes.get(&format!("{base}@{domain}"))
            })
            .ok_or(DispatchError::Binding)?;
        let key = envelope.custody_key(
            &self.queue_namespace,
            &format!("{:x}", Sha256::digest(&raw)),
        );
        if self
            .store
            .accepted_rust_postfix_mail(&key, &recipient, &mailbox.mailbox_id, &mailbox.owner_id)
            .await?
        {
            return Ok(());
        }
        check_space(&self.space_check_dir)?;
        let inspect = raw.clone();
        let attachment_count = tokio::task::spawn_blocking(move || {
            let (headers, body) = mime::split(&inspect);
            mime::content(&headers, body).attachment_count
        })
        .await
        .map_err(|_| DispatchError::Configuration)?;
        let delivery = Delivery {
            delivery_key: &key,
            dedupe_key: &key,
            queue_id: &envelope.queue_id,
            smtp_sender: &envelope.sender,
            recipient: &envelope.recipient,
            original_recipient: &envelope.original_recipient,
            route: &recipient,
            mailbox_id: &mailbox.mailbox_id,
            owner_id: &mailbox.owner_id,
            attachment_count,
        };
        let attachment_policy = match self
            .store
            .reserve_postfix_mail(&delivery, Consumer::Rust)
            .await?
        {
            Reservation::Accepted(Consumer::Rust) => return Ok(()),
            Reservation::Pending {
                consumer: Consumer::Rust,
                attachment_policy,
            } => attachment_policy,
            _ => return Err(DispatchError::Custody),
        };
        let mailbox = mailbox.clone();
        let publication_key = key.clone();
        let projection = tokio::task::spawn_blocking(move || {
            mailbox.archive(&publication_key, &raw)?;
            mailbox.deliver(&publication_key, &raw, attachment_policy)
        })
        .await
        .map_err(|_| DispatchError::Configuration)??;
        self.store
            .accept_postfix_mail(&key, Consumer::Rust, Some(&projection))
            .await?;
        Ok(())
    }
}

fn check_space(directory: &Path) -> Result<(), DispatchError> {
    let fs = rustix::fs::statvfs(directory).map_err(|_| DispatchError::Custody)?;
    let marker = directory.join(".postfix-low-space");
    if fs.f_bavail.saturating_mul(fs.f_frsize) < MIN_FREE_BYTES {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&marker)
        {
            Ok(file) => {
                eprintln!("Postfix custody alert: less than 8 GB free; deliveries deferred");
                file.sync_all()?;
                std::fs::File::open(directory)?.sync_all()?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        return Err(DispatchError::Custody);
    }
    match std::fs::remove_file(marker) {
        Ok(()) => std::fs::File::open(directory)?.sync_all()?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reused_queue_id_gets_distinct_custody_keys_for_distinct_mime() {
        let envelope = Envelope {
            queue_id: "F17E000001".into(),
            sender: "sender@example.test".into(),
            recipient: "jobs@example.test".into(),
            original_recipient: "jobs@example.test".into(),
        };
        let first = format!("{:x}", Sha256::digest("first MIME"));
        let second = format!("{:x}", Sha256::digest("unrelated MIME"));
        let previous = envelope.custody_key("same-queue-spool", &first);
        assert_eq!(previous, envelope.custody_key("same-queue-spool", &first));
        assert_ne!(previous, envelope.custody_key("same-queue-spool", &second));
    }
}
