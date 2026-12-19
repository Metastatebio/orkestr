//! Every WhatsApp output kind and chat command of the Python adapter path,
//! with where Core stands on it.
//!
//! The hard switch of a binding is allowed only when [`switch_blockers`] is
//! empty. `docs/architecture/whatsapp-egress-inventory.md` lists the same
//! kinds; a test keeps the two in step.

use super::identity;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Family {
    /// An answer to a person's WhatsApp input, a timer or a digest.
    Reply,
    /// A pseudo timer output: posts, web mirror, thread asks, task updates.
    Mirror,
    /// Lines a running turn produces before its answer.
    InRun,
    /// Adapter notices that close or continue an input.
    Notice,
    /// Adapter chat commands.
    Command,
    /// Text the V1 relay or V1 server writes on its own.
    Relay,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    /// Core renders, triggers and queues the output. Differential fixtures
    /// pin the text against the pinned adapter and relay.
    Core,
    /// Core renders the text byte-identically, but the event that emits it is
    /// still detected only by the adapter.
    TriggerOnAdapter {
        reason: &'static str,
        plan: &'static str,
    },
    /// Neither the text nor the trigger is in Core.
    KeepOnAdapter {
        reason: &'static str,
        plan: &'static str,
    },
    /// Core produces it only after a schema migration ships in its own
    /// release; the design is in the inventory document.
    NeedsMigration {
        migration: &'static str,
        reason: &'static str,
    },
    /// The live adapter configuration never emits it.
    NotProducedLive {
        evidence: &'static str,
        plan: &'static str,
    },
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Self::Core => "core",
            Self::TriggerOnAdapter { .. } => "trigger on adapter",
            Self::KeepOnAdapter { .. } => "keep on adapter",
            Self::NeedsMigration { .. } => "needs migration",
            Self::NotProducedLive { .. } => "not produced live",
        }
    }

    /// Whether switching a binding to Core would drop this output today.
    pub fn blocks_switch(self) -> bool {
        matches!(
            self,
            Self::TriggerOnAdapter { .. }
                | Self::KeepOnAdapter { .. }
                | Self::NeedsMigration { .. }
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Kind {
    pub id: &'static str,
    pub family: Family,
    /// Automatic reply input namespace; the adapter's uuid5 namespace.
    pub namespace: Uuid,
    pub status: Status,
}

const fn entry(id: &'static str, family: Family, namespace: Uuid, status: Status) -> Kind {
    Kind {
        id,
        family,
        namespace,
        status,
    }
}

/// Every output kind and command. Order follows the inventory document.
pub const KINDS: &[Kind] = &[
    // Replies
    entry(
        "reply_final",
        Family::Reply,
        identity::CORE_FINAL,
        Status::TriggerOnAdapter {
            reason: "Waits for the Core action applier (Accept and Readmit) on the observer pass.",
            plan: "Apply CoreAction in run_binding through the AppState window controller and release grants.",
        },
    ),
    entry(
        "reply_files",
        Family::Reply,
        identity::CORE_FINAL,
        Status::TriggerOnAdapter {
            reason: "Waits for the Core action applier (Accept and Readmit) on the observer pass.",
            plan: "Apply CoreAction in run_binding through the AppState window controller and release grants.",
        },
    ),
    entry(
        "reply_files_not_sent",
        Family::Reply,
        identity::CORE_FINAL,
        Status::TriggerOnAdapter {
            reason: "Waits for the Core action applier (Accept and Readmit) on the observer pass.",
            plan: "Apply CoreAction in run_binding through the AppState window controller and release grants.",
        },
    ),
    entry(
        "reply_long_document",
        Family::Reply,
        identity::CORE_FINAL,
        Status::Core,
    ),
    entry(
        "timer_final",
        Family::Reply,
        identity::TIMER,
        Status::Core,
    ),
    entry(
        "ledger_continuation_final",
        Family::Reply,
        identity::TIMER,
        Status::Core,
    ),
    entry(
        "digest",
        Family::Reply,
        identity::DIGEST,
        Status::Core,
    ),
    // Pseudo timer outputs
    entry(
        "post_coordinator",
        Family::Mirror,
        identity::POST,
        Status::Core,
    ),
    entry(
        "post_operator",
        Family::Mirror,
        identity::POST,
        Status::Core,
    ),
    entry(
        "post_agent",
        Family::Mirror,
        identity::POST,
        Status::Core,
    ),
    entry(
        "post_work_status",
        Family::Mirror,
        identity::POST,
        Status::Core,
    ),
    entry(
        "web_mirror",
        Family::Mirror,
        identity::WEB,
        Status::Core,
    ),
    entry(
        "web_answer",
        Family::Mirror,
        identity::WEB,
        Status::Core,
    ),
    entry(
        "web_answer_noted",
        Family::Mirror,
        identity::WEB,
        Status::Core,
    ),
    entry(
        "web_progress",
        Family::Mirror,
        identity::WEB,
        Status::TriggerOnAdapter {
            reason: "The answers slice does not call the ported web progress decision yet.",
            plan: "Call inrun::progress::web_progress from the web watch for live runs.",
        },
    ),
    entry(
        "thread_ask_answer",
        Family::Mirror,
        identity::WEB,
        Status::Core,
    ),
    entry(
        "task_update",
        Family::Mirror,
        identity::WEB,
        Status::Core,
    ),
    entry(
        "local_reply_mirror",
        Family::Mirror,
        identity::LOCAL_REPLY,
        Status::NeedsMigration {
            migration: "0145 message_local_origins",
            reason: "Core keeps only the role of a V1-local input; the copy needs its origin label, source and group-reply flag pinned at intake.",
        },
    ),
    // In-run lines
    entry(
        "progress_note",
        Family::InRun,
        identity::NOTICE,
        Status::Core,
    ),
    entry(
        "deep_update",
        Family::InRun,
        identity::DEEP_UPDATE,
        Status::Core,
    ),
    entry(
        "run_question",
        Family::InRun,
        identity::POST,
        Status::Core,
    ),
    entry(
        "heartbeat",
        Family::InRun,
        identity::NOTICE,
        Status::Core,
    ),
    entry(
        "heartbeat_waiting",
        Family::InRun,
        identity::NOTICE,
        Status::Core,
    ),
    entry(
        "activity_running",
        Family::InRun,
        identity::NOTICE,
        Status::Core,
    ),
    entry(
        "activity_missing",
        Family::InRun,
        identity::NOTICE,
        Status::Core,
    ),
    entry(
        "work_notice",
        Family::InRun,
        identity::NOTICE,
        Status::Core,
    ),
    entry(
        "first_response",
        Family::InRun,
        identity::FIRST_RESPONSE,
        Status::NotProducedLive {
            evidence: "legacy_companions is absent in adapter and Core config; single-agent mode never exports Quick replies.",
            plan: "Keep the switch refused for any binding whose adapter runs legacy_companions.",
        },
    ),
    entry(
        "grouped_deep_quote",
        Family::InRun,
        identity::NOTICE,
        Status::NotProducedLive {
            evidence: "Grouped Deep turns and their quoteSource exist only with legacy companions.",
            plan: "Same guard as first_response.",
        },
    ),
    // Notices
    entry(
        "refusal_notice",
        Family::Notice,
        identity::NOTICE,
        Status::TriggerOnAdapter {
            reason: "Waits for the Core action applier (Accept and Readmit) on the observer pass.",
            plan: "Apply CoreAction in run_binding through the AppState window controller and release grants.",
        },
    ),
    entry(
        "continuation_notice",
        Family::Notice,
        identity::NOTICE,
        Status::TriggerOnAdapter {
            reason: "Waits for the Core action applier (Accept and Readmit) on the observer pass.",
            plan: "Apply CoreAction in run_binding through the AppState window controller and release grants.",
        },
    ),
    // Commands
    entry(
        "cmd_help",
        Family::Command,
        identity::SWITCH_COMMAND,
        Status::Core,
    ),
    entry(
        "cmd_status",
        Family::Command,
        identity::SWITCH_COMMAND,
        Status::Core,
    ),
    entry(
        "cmd_model",
        Family::Command,
        identity::SWITCH_COMMAND,
        Status::NeedsMigration {
            migration: "0146 capability_core_calls",
            reason: "The capability gateway runs host tools only inside a model turn, returns no result to Core and caps results at 6,000 bytes.",
        },
    ),
    entry(
        "cmd_switch",
        Family::Command,
        identity::SWITCH_COMMAND,
        Status::NeedsMigration {
            migration: "0146 capability_core_calls",
            reason: "Same gateway limits as cmd_model; the switch also reads its root-owned record directory.",
        },
    ),
    entry(
        "cmd_goal",
        Family::Command,
        identity::GOALS_COMMAND,
        Status::Core,
    ),
    entry(
        "cmd_tasks",
        Family::Command,
        identity::GOALS_COMMAND,
        Status::Core,
    ),
    entry(
        "cmd_caps",
        Family::Command,
        identity::CAPS_COMMAND,
        Status::Core,
    ),
    entry(
        "cmd_lanes",
        Family::Command,
        identity::LANES_COMMAND,
        Status::NeedsMigration {
            migration: "0146 capability_core_calls",
            reason: "The root-owned lane file (up to 2 MB) needs a run-less host read with a result returned to Core.",
        },
    ),
    // Outputs the V1 relay and server wrote on the same route
    entry(
        "relay_working_ack",
        Family::Relay,
        identity::NOTICE,
        Status::Core,
    ),
    entry(
        "relay_input_refusal",
        Family::Relay,
        identity::NOTICE,
        Status::Core,
    ),
    entry(
        "mark_read",
        Family::Relay,
        identity::NOTICE,
        Status::NotProducedLive {
            evidence: "Host receipt config is absent, so effective WhatsApp mark-read is off.",
            plan: "Port read_receipts proofs to Core grants before enabling mark-read anywhere.",
        },
    ),
];

pub fn kind(id: &str) -> Option<&'static Kind> {
    KINDS.iter().find(|kind| kind.id == id)
}

/// Kinds a hard switch would drop today. The switch requires this empty.
pub fn switch_blockers() -> impl Iterator<Item = &'static Kind> {
    KINDS.iter().filter(|kind| kind.status.blocks_switch())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_unique() {
        for (index, kind) in KINDS.iter().enumerate() {
            assert!(
                KINDS[..index].iter().all(|other| other.id != kind.id),
                "{}",
                kind.id
            );
        }
    }

    /// The inventory's parity table lists exactly these kinds and statuses.
    #[test]
    fn inventory_document_matches_the_registry() {
        let doc = include_str!("../../../../../docs/architecture/whatsapp-egress-inventory.md");
        let table = doc
            .split("<!-- parity:start -->")
            .nth(1)
            .and_then(|rest| rest.split("<!-- parity:end -->").next())
            .expect("parity table markers");
        let mut listed = Vec::new();
        for line in table.lines().filter(|line| line.starts_with("| `")) {
            let cells: Vec<&str> = line.split('|').map(str::trim).collect();
            let id = cells[1].trim_matches('`');
            let status = cells[cells.len() - 2];
            listed.push((id.to_owned(), status.to_owned()));
        }
        let expected: Vec<(String, String)> = KINDS
            .iter()
            .map(|kind| (kind.id.to_owned(), kind.status.label().to_owned()))
            .collect();
        assert_eq!(listed, expected);
    }
}
