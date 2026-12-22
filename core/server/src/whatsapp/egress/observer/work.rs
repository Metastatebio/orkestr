//! Thread work notices and coordinator background posts as an observer
//! slice.
//!
//! Every [`POLL_S`](work_notices::POLL_S) while the binding's work-notice
//! gate is on, the slice reads the work activity, settles the receipts the
//! sender recorded for earlier notices, withdraws the notices whose evidence
//! changed and queues the next one as a `work-status` status line. The
//! sender calls [`admit`] (or [`admit_background_post`]) just before it sends
//! a work notice or a background post.

use super::super::adapter_exports::{self, ExportIdentity, Parent, PseudoExport};
use super::super::kinds;
use super::super::producer::Output;
use super::super::work_notices::{self, Receipt, Row, Slot, WorkNotices};
use super::extras::ExtrasView;
use super::{Action, ObserverError, Pass};
use std::sync::Arc;
use tokio::sync::Mutex;
use uuid::Uuid;

pub type SharedNotices = Arc<Mutex<WorkNotices>>;

/// Status outputs that share the chat's status slot.
pub const STATUS_KINDS: [&str; 6] = [
    "heartbeat",
    "heartbeat_waiting",
    "activity_running",
    "activity_missing",
    "work_notice",
    "post_work_status",
];
/// Answers to a person's input: one in transit holds the notice back.
pub const ANSWER_KINDS: [&str; 2] = ["reply_final", "refusal_notice"];

/// The slice's rebuildable state.
#[derive(Debug, Default)]
pub struct State {
    pub notices: SharedNotices,
    next_poll_ms: i64,
}

fn notice_output(notice: &work_notices::Notice) -> Output {
    notice.output()
}

/// The chat's status slot and in-transit answers from what the binding queued.
fn slot<V>(pass: &Pass<'_, V>, notices: &WorkNotices, now_ms: i64) -> Slot {
    let spacing = (work_notices::SPACING_S * 1000.0) as i64;
    let since_delivery = notices
        .work_delivered()
        .map(|at| now_ms as f64 / 1000.0 - at);
    let mut free =
        since_delivery.is_none_or(|elapsed| !(0.0..work_notices::SPACING_S).contains(&elapsed));
    for kind in STATUS_KINDS {
        for output in pass.ledger.outputs_of(kind) {
            let recent = now_ms - output.created_ms < spacing;
            let expired = matches!(kind, "work_notice" | "post_work_status")
                && now_ms - output.created_ms >= (work_notices::INTERVAL_S * 1000.0) as i64;
            if recent || (!output.settled() && !output.withdrawn && !expired) {
                free = false;
            }
        }
    }
    let answer_in_transit = ANSWER_KINDS
        .iter()
        .flat_map(|kind| pass.ledger.outputs_of(kind))
        .any(|output| !output.settled() && !output.withdrawn);
    Slot {
        free,
        answer_in_transit,
    }
}

/// One pass of the work-notice slice.
pub async fn step<V: ExtrasView>(
    pass: &Pass<'_, V>,
    state: &mut State,
) -> Result<Vec<Action>, ObserverError> {
    let mut actions = Vec::new();
    let now = pass.now_ms as f64 / 1000.0;
    let mut notices = state.notices.lock().await;
    if !pass.binding.policy.ledger_work_notices() {
        // Never listed while off: withdraw what is still queued.
        let pass_result = notices.observe(now, None, Slot::default());
        for export in pass_result.withdrawn {
            if let Some(notice) = notices.notice(export) {
                actions.push(Action::withdraw(&notice_output(notice), "work_notices_off"));
            }
        }
        return Ok(actions);
    }
    if pass.monotonic_ms < state.next_poll_ms {
        return Ok(actions);
    }
    state.next_poll_ms = pass.monotonic_ms + (work_notices::POLL_S * 1000.0) as i64;
    // Receipts the sender recorded; repeated ones change nothing.
    let outputs: Vec<_> = pass.ledger.outputs_of("work_notice").collect();
    for output in outputs {
        let Ok(export) = Uuid::parse_str(&output.identity) else {
            continue;
        };
        if notices.notice(export).is_none() {
            continue;
        }
        let receipt = if let Some(at) = output.delivered_ms {
            Receipt::Delivered {
                at: Some(at as f64 / 1000.0),
            }
        } else if output
            .states
            .iter()
            .any(|state| state == "terminal_unknown")
        {
            Receipt::Uncertain
        } else if output.states.iter().any(|state| state == "refused") && !output.withdrawn {
            Receipt::NotSent
        } else {
            continue;
        };
        notices.receipt(export, receipt, output.attempted);
    }
    let page = pass.view.whatsapp_activity().await?;
    let conversation = pass.binding.conversation.to_string();
    let Ok(rows) = work_notices::validate(&page, &conversation, now) else {
        // Never infer a transition from a bad read.
        return Ok(actions);
    };
    let slot = slot(pass, &notices, pass.now_ms);
    let observed = notices.observe(now, rows.as_deref(), slot);
    for export in &observed.withdrawn {
        if let Some(notice) = notices.notice(*export) {
            actions.push(Action::withdraw(
                &notice_output(notice),
                "work_evidence_changed",
            ));
        }
    }
    if let Some(notice) = observed.notice {
        let (remote, _) = work_notices::export_ids(&notice.parent, notice.issued);
        let audience = pass.binding.policy.audience();
        let export = PseudoExport {
            id: notice.export_id,
            parent: Parent {
                remote_id: remote,
                label: "Status".to_owned(),
                timer_source_id: adapter_exports::source::WORK_STATUS.to_owned(),
                post_author: None,
            },
            text: adapter_exports::scrub_twice(&notice.text, audience),
            notice: false,
            source: "rust-v2-adapter",
            identity: ExportIdentity::default(),
        };
        let kind = kinds::kind("work_notice").expect("registered work notice kind");
        if let Some(output) = pass.binding.sources.pseudo_timer_output(kind, &export)? {
            actions.push(Action::queue(output));
        }
    }
    Ok(actions)
}

/// The sender's admission of the work notice `export_id` just before its
/// send: unchanged evidence (`rows` read now) within its deadline.
pub async fn admit(
    notices: &SharedNotices,
    now_ms: i64,
    export_id: Uuid,
    rows: Option<&[Row]>,
    gate: bool,
) -> bool {
    let mut notices = notices.lock().await;
    let Some(deadline) = notices
        .notice(export_id)
        .map(work_notices::Notice::deadline_ms)
    else {
        return false;
    };
    notices.admit(now_ms as f64 / 1000.0, export_id, deadline, rows, gate)
}

/// The sender's admission of a coordinator background post.
pub fn admit_background_post(
    now_ms: i64,
    request_key: &str,
    deadline_ms: i64,
    rows_enabled: bool,
    gate: bool,
) -> bool {
    work_notices::admit_background_post(
        now_ms as f64 / 1000.0,
        request_key,
        deadline_ms,
        rows_enabled,
        gate,
    )
}
