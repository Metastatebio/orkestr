//! Durable send authority and evidence for the Core-owned WhatsApp sender.

mod attachment;
pub(crate) mod delegated;
mod evidence;
mod queue;
mod sender;
#[cfg(test)]
pub(crate) mod tests;

use crate::{AutomaticReplyProducer, Store};
use orkestr_v2_application::runtime::{Result, RuntimeStoreError};
use sqlx::{sqlite::SqliteRow, Row, SqliteConnection};
use uuid::Uuid;

pub use attachment::AttachmentClaim;
pub use evidence::{AckCorrelation, CorrelatedOutcome, DeliveryState, ProviderAck};
pub use queue::{FileCustody, ReplyPart};
#[cfg(test)]
pub(crate) use sender::TEST_UNKNOWN_RELEASE_TIMEOUT_MS;
pub(in crate::whatsapp) use sender::{install_sender, retire_sender};
pub use sender::{Dispatch, PendingDispatch, SenderPeer, SenderStatus};

const MAX_FRAME: usize = 256 * 1024;
const MAX_FILES: usize = 8;
const MAX_FILE_BYTES: i64 = 64 * 1024 * 1024;

fn db(error: sqlx::Error) -> RuntimeStoreError {
    if error
        .as_database_error()
        .is_some_and(|error| error.is_unique_violation())
    {
        return RuntimeStoreError::Conflict;
    }
    crate::store_diagnostics::unavailable(&error, module_path!());
    RuntimeStoreError::Unavailable
}

/// The immutable physical audience stored with a send.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SendScope {
    pub binding_id: String,
    pub account_id: String,
    pub chat_id: String,
    pub chat_kind: String,
}

fn valid_id(value: &str) -> bool {
    (1..=256).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_graphic())
}

fn scope(row: &SqliteRow) -> SendScope {
    SendScope {
        binding_id: row.get("binding_id"),
        account_id: row.get("account_id"),
        chat_id: row.get("chat_id"),
        chat_kind: row.get("chat_kind"),
    }
}
