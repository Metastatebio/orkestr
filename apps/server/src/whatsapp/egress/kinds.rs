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
            Self::NotProducedLive { .. } => "not produced live",
        }
    }

    /// Whether switching a binding to Core would drop this output today.
    pub fn blocks_switch(self) -> bool {
        matches!(
            self,
            Self::TriggerOnAdapter { .. } | Self::KeepOnAdapter { .. }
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

const TRIGGER_FINAL: &str =
    "Core has no producer on the accepted-result path yet; the adapter matches the run, \
applies render_final and exports.";
const PLAN_FINAL: &str =
    "Call the egress producer from the accepted-final transaction of a WhatsApp-sourced input \
(W3-06 sender owner) and pin it with the existing rendering fixtures.";
const TRIGGER_RUN: &str =
    "The cadence rules read adapter ledger state (quiet spells, slots, withdrawals).";
const PLAN_RUN: &str =
    "Port activity.py/deep_updates.py scheduling as pure functions over Core run events, with \
fixtures replaying the adapter's clock decisions.";
const TRIGGER_NOTICE: &str =
    "The adapter's recovery state machine decides when an input is refused or continued.";
const PLAN_NOTICE: &str =
    "Emit from Core's own terminal-run and continuation decisions; text comes from \
egress::notices (fixture-pinned).";

/// Every output kind and command. Order follows the inventory document.
pub const KINDS: &[Kind] = &[
    // Replies
    entry("reply_final", Family::Reply, identity::CORE_FINAL, Status::TriggerOnAdapter { reason: TRIGGER_FINAL, plan: PLAN_FINAL }),
    entry("reply_files", Family::Reply, identity::CORE_FINAL, Status::TriggerOnAdapter {
        reason: "Core stages reply files (automatic_reply_transport::reply_files) but no producer calls it.",
        plan: "Queue file parts after the text parts of reply_final with the same producer call.",
    }),
    entry("reply_files_not_sent", Family::Reply, identity::CORE_FINAL, Status::KeepOnAdapter {
        reason: "The 'Not sent on WhatsApp: ...' line is composed by reply_files.py and the relay's retry ladder.",
        plan: "Port the line and the three-attempt ladder next to reply_files staging.",
    }),
    entry("reply_long_document", Family::Reply, identity::CORE_FINAL, Status::KeepOnAdapter {
        reason: "Over-budget replies go as a generated Markdown document; Core egress files need attachment custody.",
        plan: "Store the generated document as a Core attachment object before enqueue, then reuse file parts.",
    }),
    entry("timer_final", Family::Reply, identity::TIMER, Status::TriggerOnAdapter { reason: TRIGGER_FINAL, plan: PLAN_FINAL }),
    entry("ledger_continuation_final", Family::Reply, identity::TIMER, Status::TriggerOnAdapter { reason: TRIGGER_FINAL, plan: PLAN_FINAL }),
    entry("digest", Family::Reply, identity::DIGEST, Status::Core),
    // Pseudo timer outputs
    entry("post_coordinator", Family::Mirror, identity::POST, Status::Core),
    entry("post_operator", Family::Mirror, identity::POST, Status::Core),
    entry("post_agent", Family::Mirror, identity::POST, Status::Core),
    entry("post_work_status", Family::Mirror, identity::POST, Status::KeepOnAdapter {
        reason: "Delivery needs the relay's work admission (scoped-work-admission, deadline <= now+300 s).",
        plan: "Port work_delivery.admit into the Core dispatcher before the send attempt.",
    }),
    entry("web_mirror", Family::Mirror, identity::WEB, Status::TriggerOnAdapter {
        reason: "Core does not yet scan owner web/API messages per binding.",
        plan: "Scan the conversation snapshot after the binding switch sequence and call adapter_exports::web_mirror.",
    }),
    entry("web_answer", Family::Mirror, identity::WEB, Status::TriggerOnAdapter { reason: TRIGGER_FINAL, plan: PLAN_FINAL }),
    entry("web_answer_noted", Family::Mirror, identity::WEB, Status::TriggerOnAdapter { reason: TRIGGER_FINAL, plan: PLAN_FINAL }),
    entry("web_progress", Family::Mirror, identity::WEB, Status::TriggerOnAdapter { reason: TRIGGER_RUN, plan: PLAN_RUN }),
    entry("thread_ask_answer", Family::Mirror, identity::WEB, Status::TriggerOnAdapter { reason: TRIGGER_FINAL, plan: PLAN_FINAL }),
    entry("task_update", Family::Mirror, identity::WEB, Status::TriggerOnAdapter { reason: TRIGGER_FINAL, plan: PLAN_FINAL }),
    entry("local_reply_mirror", Family::Mirror, identity::LOCAL_REPLY, Status::KeepOnAdapter {
        reason: "V1-local input exists only while V1 forwards it; the header text uses notices templates.",
        plan: "Retire with V1 (W3-10/W4) or port local_reply_mirror.compose once Core admits V1-local input.",
    }),
    // In-run lines
    entry("progress_note", Family::InRun, identity::NOTICE, Status::TriggerOnAdapter { reason: TRIGGER_RUN, plan: PLAN_RUN }),
    entry("deep_update", Family::InRun, identity::DEEP_UPDATE, Status::KeepOnAdapter { reason: TRIGGER_RUN, plan: PLAN_RUN }),
    entry("run_question", Family::InRun, identity::POST, Status::KeepOnAdapter {
        reason: "Questions are matched from the run journal by the adapter.",
        plan: "Emit from Core's question event as an assistant_question pseudo post.",
    }),
    entry("heartbeat", Family::InRun, identity::NOTICE, Status::TriggerOnAdapter { reason: TRIGGER_RUN, plan: PLAN_RUN }),
    entry("heartbeat_waiting", Family::InRun, identity::NOTICE, Status::TriggerOnAdapter { reason: TRIGGER_RUN, plan: PLAN_RUN }),
    entry("activity_running", Family::InRun, identity::NOTICE, Status::TriggerOnAdapter { reason: TRIGGER_RUN, plan: PLAN_RUN }),
    entry("activity_missing", Family::InRun, identity::NOTICE, Status::TriggerOnAdapter { reason: TRIGGER_RUN, plan: PLAN_RUN }),
    entry("work_notice", Family::InRun, identity::NOTICE, Status::KeepOnAdapter {
        reason: "Gated by ORKESTR_V2_WORK_RELAY_V1 and the relay's work admission; English-only line from work_notices.py.",
        plan: "Port work_notices._line plus admission into the dispatcher together with post_work_status.",
    }),
    entry("first_response", Family::InRun, identity::FIRST_RESPONSE, Status::NotProducedLive {
        evidence: "legacy_companions is absent in adapter and Core config; single-agent mode never exports Quick replies.",
        plan: "Keep the switch refused for any binding whose adapter runs legacy_companions.",
    }),
    entry("grouped_deep_quote", Family::InRun, identity::NOTICE, Status::NotProducedLive {
        evidence: "Grouped Deep turns and their quoteSource exist only with legacy companions.",
        plan: "Same guard as first_response.",
    }),
    // Notices
    entry("refusal_notice", Family::Notice, identity::NOTICE, Status::TriggerOnAdapter { reason: TRIGGER_NOTICE, plan: PLAN_NOTICE }),
    entry("continuation_notice", Family::Notice, identity::NOTICE, Status::TriggerOnAdapter { reason: TRIGGER_NOTICE, plan: PLAN_NOTICE }),
    // Commands
    entry("cmd_help", Family::Command, identity::SWITCH_COMMAND, Status::TriggerOnAdapter {
        reason: "Core ingress admits /help as a model message; the capture step is adapter intake.",
        plan: "Run egress::commands::capture in Core ingress before queue admission and answer through the producer.",
    }),
    entry("cmd_status", Family::Command, identity::SWITCH_COMMAND, Status::TriggerOnAdapter {
        reason: "Same capture gap; the text already comes from Core's /ledger/whatsapp-status.",
        plan: "Same as cmd_help, calling the status renderer in-process.",
    }),
    entry("cmd_model", Family::Command, identity::SWITCH_COMMAND, Status::KeepOnAdapter {
        reason: "Changes run the root-owned model-switch tool; Core runs unprivileged.",
        plan: "Expose the switch as a Core host-tool capability (ADR 0003) and keep egress::commands for parsing and text.",
    }),
    entry("cmd_switch", Family::Command, identity::SWITCH_COMMAND, Status::KeepOnAdapter {
        reason: "Same root tool and its record directory.",
        plan: "Same as cmd_model.",
    }),
    entry("cmd_goal", Family::Command, identity::GOALS_COMMAND, Status::TriggerOnAdapter {
        reason: "Capture gap; replies are rendered from Core's goals JSON.",
        plan: "Same as cmd_help, calling the goals routes in-process.",
    }),
    entry("cmd_tasks", Family::Command, identity::GOALS_COMMAND, Status::TriggerOnAdapter {
        reason: "Capture gap; replies are rendered from Core's tasks JSON.",
        plan: "Same as cmd_goal.",
    }),
    entry("cmd_caps", Family::Command, identity::CAPS_COMMAND, Status::TriggerOnAdapter {
        reason: "Capture gap; Core already renders the text (chat_caps).",
        plan: "Same as cmd_help.",
    }),
    entry("cmd_lanes", Family::Command, identity::LANES_COMMAND, Status::KeepOnAdapter {
        reason: "Reads a root-owned host lane file for one configured conversation.",
        plan: "Publish lane state through a Core read capability, then reuse egress::commands rendering.",
    }),
    // V1 relay and V1 server outputs on the same route
    entry("relay_working_ack", Family::Relay, identity::NOTICE, Status::KeepOnAdapter {
        reason: "The relay sends 'Received ✓, working on it' from the adapter's /activity hints and private config.",
        plan: "Port acknowledgement-language.js and the 20 s/300 s rule over Core run state.",
    }),
    entry("relay_input_refusal", Family::Relay, identity::NOTICE, Status::KeepOnAdapter {
        reason: "V1 writes 'The Rust runtime did not accept this message (<reason>). It was not run.' on a definite intake refusal.",
        plan: "Emit from Core ingress refusals with the same text and no footer.",
    }),
    entry("mark_read", Family::Relay, identity::NOTICE, Status::NotProducedLive {
        evidence: "Host receipt config is absent, so effective WhatsApp mark-read is off.",
        plan: "Port read_receipts proofs to Core grants before enabling mark-read anywhere.",
    }),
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
