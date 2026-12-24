//! Durable send authority and evidence for the Core-owned WhatsApp sender.

mod answer_state;
mod attachment;
mod coverage;
pub(crate) mod delegated;
mod dispatch;
mod evidence;
mod hold_receipts;
mod host_results;
mod inventory;
mod ledger;
mod local_origins;
mod plan;
mod policy;
mod presentation;
mod queue;
mod recovery;
mod sender;
#[cfg(test)]
pub(crate) mod tests;
mod work;

use crate::{AutomaticReplyProducer, Store};
use orkestr_v2_application::runtime::{Result, RuntimeStoreError};
use sqlx::{sqlite::SqliteRow, Row, SqliteConnection};
use uuid::Uuid;

pub use answer_state::{AnswerState, StatusState, STATUS_LINES};
pub use attachment::AttachmentClaim;
pub(crate) use coverage::{
    append_core_chat_in, handover_cut_matches_in, no_cut_in, open_cut_in, open_cut_member_in,
    open_handover_cut_in, seal_latest_cut_in, unchanged_handback_in,
};
pub use coverage::{
    ExportContext, OpenCut, SealStatus, CORE_PRODUCER, LEGACY_OUTBOX, LEGACY_REDISCOVERY,
};
pub use dispatch::DispatchCandidate;
pub use evidence::{AckCorrelation, CorrelatedOutcome, DeliveryState, ProviderAck};
pub(crate) use hold_receipts::release_stop_hold;
pub use hold_receipts::NativeHoldInterval;
pub use host_results::{HostResult, HOST_RESULT_ANSWER};
pub use inventory::{
    seal_whatsapp_reversal_in, seal_with_reason_in, ExportDisposition, ExportReceipt,
    ProducerCoverage, ProducerFence, ReversalInventory, ReversalPolicy, SealRefusal,
    SealedReversal,
};
pub use ledger::{parse_effect, EgressRecord, IngressInput, MAX_EFFECTS, MAX_LEDGER_PAGE};
pub(crate) use local_origins::record_local_origin;
pub use local_origins::LocalInput;
pub use plan::{
    open_whatsapp_export_cut_in, ExportBody, ExportCohort, ExportGroup, ExportKey, ExportSource,
    Silence,
};
pub use policy::{
    enroll_whatsapp_egress_policy_in, EgressPolicy, EgressPresentation, EgressSettings,
    LeafMembership, PolicyUpdate,
};
pub(crate) use policy::{
    restart_whatsapp_egress_policy_in, reviewed_policy_digest, whatsapp_egress_policy_in,
    StoredPolicy,
};
pub use presentation::{ChatPresentation, PresentationEdit, PresentationRefusal};
pub use queue::{FileCustody, ReplyPart};
pub use recovery::{RecoveryAttempt, RecoveryEvidence, RecoveryRun, EXPIRED_RETIREMENT};
#[cfg(test)]
pub(crate) use sender::TEST_UNKNOWN_RELEASE_TIMEOUT_MS;
pub(in crate::whatsapp) use sender::{install_sender, retire_sender};
pub use sender::{Dispatch, PendingDispatch, SendMetadata, SenderPeer, SenderStatus};
pub use work::{EgressWork, RunLeases};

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
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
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

fn canonical<T: serde::Serialize>(value: &T) -> Result<String> {
    serde_json::to_string(value).map_err(|_| RuntimeStoreError::InvalidInput)
}

fn canonical_digest<T: serde::Serialize>(value: &T) -> Result<String> {
    Ok(crate::digest(&canonical(value)?))
}

fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

/// The same host-local offset used to display time in coordination exports.
pub fn local_utc_offset(utc_seconds: i64) -> i64 {
    jiff::Timestamp::from_second(utc_seconds).map_or(0, |time| {
        i64::from(jiff::tz::TimeZone::system().to_offset(time).seconds())
    })
}
