//! Postfix custody ingress, reachable only through local filesystem sockets.

mod legacy;
mod service;

pub use service::PostfixService;

use self::legacy::{Binding, Legacy, Receipt};
use orkestr_v2_store_sqlite::postfix_mail::{Consumer, Delivery, Reservation};
use orkestr_v2_store_sqlite::Store;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

const MAX_MESSAGE_BYTES: usize = 100 * 1024 * 1024;
const MAX_ENVELOPE_BYTES: usize = 8192;

#[derive(Debug)]
enum DispatchError {
    Configuration,
    Input,
    Binding,
    Legacy,
    Custody,
    RoutePending,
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

    fn custody_key(&self, queue_namespace: &str) -> String {
        let mut digest = Sha256::new();
        for field in [
            queue_namespace,
            &self.queue_id,
            &self.recipient,
            &self.original_recipient,
        ] {
            digest.update((field.len() as u64).to_be_bytes());
            digest.update(field);
        }
        format!("{:x}", digest.finalize())
    }
}

#[derive(Copy, Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Target {
    Legacy,
    Rust,
}

impl From<Target> for Consumer {
    fn from(target: Target) -> Self {
        match target {
            Target::Legacy => Self::Legacy,
            Target::Rust => Self::Rust,
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct Selection {
    binding: Binding,
    consumer: Target,
}

#[derive(Deserialize)]
struct Switch {
    address: String,
    consumer: Target,
}

type Routes = BTreeMap<String, Selection>;

struct Dispatcher {
    store: Store,
    legacy: Legacy,
    route_file: PathBuf,
    queue_namespace: String,
}

impl Dispatcher {
    async fn deliver(
        &self,
        routes: &Routes,
        envelope: Envelope,
        raw: &[u8],
    ) -> Result<(), DispatchError> {
        if !envelope.valid() || raw.is_empty() {
            return Err(DispatchError::Input);
        }
        let binding = self.legacy.lookup(&envelope.recipient).await?;
        let route = binding.route_key();
        let selection = match routes.get(&binding.address) {
            Some(selection) if selection.binding != binding => return Err(DispatchError::Binding),
            Some(selection) => selection.consumer,
            None => Target::Legacy,
        };
        let spool = self.legacy.stage(raw).await?;
        let inspection = self.legacy.inspect(&spool, &envelope, &binding).await?;
        if inspection.binding != binding
            || inspection.mime_sha256 != format!("{:x}", Sha256::digest(raw))
        {
            return Err(DispatchError::Binding);
        }
        let expected = Receipt {
            custody_key: envelope.custody_key(&self.queue_namespace),
            binding,
            dedupe_key: inspection.dedupe_key,
        };
        let delivery = Delivery {
            delivery_key: &expected.custody_key,
            dedupe_key: &expected.dedupe_key,
            queue_id: &envelope.queue_id,
            smtp_sender: &envelope.sender,
            recipient: &envelope.recipient,
            original_recipient: &envelope.original_recipient,
            route: &route,
            mailbox_id: &expected.binding.mailbox_id,
            owner_id: &expected.binding.owner_id,
            attachment_count: inspection.attachment_count,
        };
        let consumer = match self
            .store
            .reserve_postfix_mail(&delivery, selection.into())
            .await?
        {
            Reservation::Accepted(_) => return Ok(()),
            Reservation::Pending(consumer) => consumer,
        };
        let reader_message = match consumer {
            Consumer::Legacy => {
                self.legacy
                    .accept(&spool, &envelope, &expected, &inspection.mime_sha256)
                    .await?;
                None
            }
            Consumer::Rust => {
                if expected.binding.route != "main"
                    || self.legacy.lookup(&envelope.recipient).await? != expected.binding
                {
                    return Err(DispatchError::Binding);
                }
                Some(reader_projection(raw))
            }
        };
        self.store
            .accept_postfix_mail(&expected.custody_key, consumer, reader_message.as_deref())
            .await?;
        Ok(())
    }

    async fn change(
        &self,
        routes: &mut Option<Routes>,
        request: Switch,
    ) -> Result<(), DispatchError> {
        let current = routes.as_ref().ok_or(DispatchError::Configuration)?;
        let binding = self.legacy.lookup(&request.address).await?;
        if current
            .get(&binding.address)
            .is_some_and(|entry| entry.binding != binding)
            || (request.consumer == Target::Rust && binding.route != "main")
        {
            return Err(DispatchError::Binding);
        }
        let route = binding.route_key();
        for (custody_key, dedupe_key) in self
            .store
            .pending_legacy_postfix_mail(&route, &binding.mailbox_id, &binding.owner_id)
            .await?
        {
            let receipt = self.legacy.acceptance(&custody_key).await?;
            if receipt
                == Some(Receipt {
                    custody_key: custody_key.clone(),
                    dedupe_key,
                    binding: binding.clone(),
                })
            {
                self.store
                    .accept_postfix_mail(&custody_key, Consumer::Legacy, None)
                    .await?;
            }
        }
        if self.store.postfix_mail_route_pending(&route).await? {
            return Err(DispatchError::RoutePending);
        }
        if self.legacy.lookup(&request.address).await? != binding {
            return Err(DispatchError::Binding);
        }
        let mut next = current.clone();
        next.insert(
            binding.address.clone(),
            Selection {
                binding,
                consumer: request.consumer,
            },
        );
        // Stop dispatching if the on-disk selector's commit becomes uncertain.
        *routes = None;
        save_routes(&self.route_file, &next)?;
        *routes = Some(next);
        Ok(())
    }
}

fn save_routes(path: &Path, routes: &Routes) -> Result<(), DispatchError> {
    use std::os::unix::fs::OpenOptionsExt;
    let parent = path.parent().ok_or(DispatchError::Configuration)?;
    let temp = parent.join(format!(".postfix-routes-{}", uuid::Uuid::new_v4()));
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&temp)?;
    let mut save = || -> Result<(), DispatchError> {
        serde_json::to_writer(&mut file, routes).map_err(|_| DispatchError::Configuration)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        std::fs::rename(&temp, path)?;
        std::fs::File::open(parent)?.sync_all()?;
        Ok(())
    };
    let result = save();
    if result.is_err() {
        let _ = std::fs::remove_file(temp);
    }
    result
}

fn reader_projection(raw: &[u8]) -> String {
    let message = orkestr_v2_mail_reader::envelope::parse(raw);
    // Bound serialized text even when every input byte requires JSON escaping.
    serde_json::json!({
        "messageRef": message.message_ref,
        "dateMs": message.date_ms,
        "from": message.from_addr.chars().take(500).collect::<String>(),
        "subject": message.subject,
        "text": message.text.chars().take(8_000).collect::<String>(),
    })
    .to_string()
}
