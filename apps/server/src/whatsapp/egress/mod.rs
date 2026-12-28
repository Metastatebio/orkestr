//! Core producers for every WhatsApp output the Python adapter exports.
//!
//! Each output kind renders its text exactly as the adapter export plus the
//! scoped group relay would, registers one automatic reply input under the adapter's
//! export identity and queues the parts into the Core egress store. See
//! `docs/architecture/whatsapp-egress-inventory.md` for the inventory and the
//! kinds that still stay on the adapter.

pub mod acknowledgement;
pub mod adapter_exports;
pub mod command_answers;
pub mod commands;
pub mod documents;
pub mod fence_alerts;
pub mod goals_footer;
pub mod host_tools;
pub mod identity;
pub mod inrun;
pub mod kinds;
pub mod local_reply_mirror;
pub mod notices;
pub mod observer;
pub mod producer;
pub mod recovery;
pub mod refusals;
pub mod relay;
pub mod replies;
pub mod reply_files;
#[cfg(unix)]
pub mod runtime;
pub mod sources;
pub mod table_files;
pub mod text;
pub mod work_notices;
