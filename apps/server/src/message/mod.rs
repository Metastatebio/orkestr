//! Attachments, encrypted transfers, message receipts and revisions.

pub(crate) mod agent_attachments_http;
pub mod attachment_keys_http;
pub(crate) mod attachment_transfer;
pub(crate) mod encrypted_upload_http;
pub mod encrypted_upload_ingest;
pub mod message_attachments;
pub(crate) mod message_receipt_observer;
#[cfg(test)]
pub(crate) mod message_receipt_test_support;
pub(crate) mod message_revisions_http;
pub(crate) mod message_times_http;
