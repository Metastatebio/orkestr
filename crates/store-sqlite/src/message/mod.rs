//! Store operations for attachment integrity and message retries.

#[cfg(unix)]
pub mod attachment_files;
pub mod attachment_integrity;
pub(crate) mod message_retries;
