//! Core producers for every WhatsApp output the Python adapter exports.
//!
//! Each output kind renders its text exactly as the adapter export plus the
//! scoped group relay would, registers one automatic reply input under the adapter's
//! export identity and queues the parts into the Core egress store. See
//! `docs/architecture/whatsapp-egress-inventory.md` for the inventory and the
//! kinds that still stay on the adapter.

pub mod acknowledgement;
pub mod adapter_exports;
#[path = "commands/command_answers.rs"]
pub mod command_answers;
#[path = "commands/commands.rs"]
pub mod commands;
#[path = "files/documents.rs"]
pub mod documents;
#[path = "notices/fence_alerts.rs"]
pub mod fence_alerts;
#[path = "notices/goals_footer.rs"]
pub mod goals_footer;
pub mod identity;
pub mod inrun;
pub mod kinds;
pub mod local_reply_mirror;
#[path = "notices/notices.rs"]
pub mod notices;
pub mod observer;
pub mod producer;
pub mod recovery;
pub mod refusals;
pub mod relay;
pub mod replies;
#[path = "files/reply_files.rs"]
pub mod reply_files;
#[cfg(unix)]
pub mod runtime;
pub mod sources;
#[path = "files/table_files.rs"]
pub mod table_files;
pub mod text;
#[path = "notices/work_notices.rs"]
pub mod work_notices;
