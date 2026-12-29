//! Rebuild a notice row from the ingress root and the current Core attempt.

use super::{Admission, EgressLedger, InputState};
use crate::whatsapp::egress::{
    identity::{uuid5, NOTICE},
    recovery::{ENDED_CONFIRM_S, ORPHAN_GRACE_S, RETRY_BACKOFF_S},
};
use orkestr_v2_contracts::InputAuthor;
use orkestr_v2_store_sqlite::{
    whatsapp_egress::{RecoveryAttempt, RecoveryEvidence, EXPIRED_RETIREMENT},
    whatsapp_ingress::READMIT_REQUEST_PREFIX,
};
use serde_json::{json, Value};

pub(super) fn seconds(ms: i64) -> f64 {
    ms as f64 / 1000.0
}

/// Whether nothing but Core has kept the message waiting since `since_ms`.
pub(in crate::whatsapp::egress) fn waits_since(evidence: &RecoveryEvidence, since_ms: i64) -> bool {
    let Some(latest) = evidence.attempts.last() else {
        return false;
    };
    !evidence.waiting_behind
        && latest.hold_ms.is_none()
        && latest
            .admitted_ms
            .max(evidence.waited_until_ms.unwrap_or_default())
            < since_ms
}

fn receipt(attempt: &RecoveryAttempt) -> Value {
    json!({
        "message_id": attempt.message_id, "event_id": attempt.event_id,
        "sequence": attempt.sequence,
    })
}

pub(in crate::whatsapp::egress) fn apply(
    row: &mut InputState,
    evidence: &RecoveryEvidence,
    ledger: &EgressLedger,
) {
    // Evidence always starts at its ingress root; without one there is
    // nothing to restore.
    let (Some(root), Some(latest)) = (evidence.attempts.first(), evidence.attempts.last()) else {
        return;
    };
    let arrived = seconds(root.admitted_ms);
    let admitted = seconds(latest.admitted_ms);
    let changed = row.intake_message() != Some(&latest.message_id);
    row.arrived_at = Some(arrived);
    row.queued_at = Some(admitted);
    row.admitted_at = Some(admitted);
    row.text = Some(root.text.clone());
    row.intake_text = Some(latest.text.clone());
    if changed {
        row.cursor = Some(latest.sequence - 1);
    }
    row.intake = Some(receipt(latest));

    let mut retries = Vec::new();
    for pair in evidence.attempts.windows(2) {
        let [previous, next] = [&pair[0], &pair[1]];
        if next.retry_of.is_some() {
            retries.push(json!({
                "attempt": retries.len() + 1,
                "at": seconds(next.admitted_ms),
                "previous": {
                    "message_id": previous.message_id, "event_id": previous.event_id,
                    "window_id": previous.window_id,
                },
            }));
        }
        if let Some(run) = &next.source_run_id {
            let notice = ledger.output(&format!(
                "whatsapp-egress:continuation_notice:{}",
                uuid5(NOTICE, &format!("continued:{}", row.remote_id))
            ));
            row.continued = Some(json!({
                "previous_message_id": previous.message_id,
                "at": seconds(notice.map_or(next.admitted_ms, |notice| notice.created_ms)),
            }));
            row.continuation_guard = Some(json!({
                "source_run_id": run,
                "provider": next.source_provider,
                "provider_generation": next.provider_generation,
            }));
        }
    }
    let retry_count = retries.len();
    row.readmitted = retries.pop();
    row.readmissions = (!retries.is_empty()).then_some(retries);
    row.matched_runs = Some(evidence.runs.iter().map(|run| run.run_id.clone()).collect());
    // A turn that is cut or tried again repeats every message it took in.
    row.deep_group = (!evidence.joining.is_empty()).then(|| json!({"inputs": evidence.joining}));
    row.deep_stop_seen_ms = evidence.runs.first().and_then(|run| run.terminal_ms);
    row.stop_window_state = if latest.window_reconciled {
        Some(Some("reconciliation_required".into()))
    } else {
        latest.window_state.clone().map(Some)
    };
    row.waiting_behind_at = evidence.waited_until_ms.map(seconds);
    row.held_carry_of = (latest.retirement.as_deref()
        == Some("adapter_carried_into_release_continuation"))
    .then(|| json!({"retired": true}));

    // A window that did not become ready still names the message until Core has
    // closed it and put the message back in line: the message waits, it did
    // not fail.
    let unready = latest.window_state.as_deref() == Some("reconciliation_required")
        && latest.hold_ms.is_none();
    let in_line = latest.window_id.is_none()
        && (latest.queue_state.as_deref() == Some("queued") || latest.queue_state.is_none());
    let waiting =
        evidence.runs.is_empty() && latest.inbox_state == "queued" && (in_line || unready);
    (row.phase, row.window) = match latest.retirement.as_deref() {
        Some(EXPIRED_RETIREMENT) => ("waiting_for_window".into(), None),
        Some(reason) if reason != "adapter_readmit" => ("completed".into(), None),
        // The turn that took it in may still put it back in line.
        _ if evidence.joined_live => ("waiting_for_window".into(), None),
        _ if evidence.joined => ("completed".into(), None),
        _ if waiting => ("waiting_for_window".into(), None),
        _ => (
            "running".into(),
            Some(latest.window_id.as_ref().map_or_else(
                || json!({}),
                |id| json!({"window_id": id, "work_deadline_ms": latest.window_deadline_ms}),
            )),
        ),
    };
    clocks(row, latest, retry_count);
}

fn clocks(row: &mut InputState, latest: &RecoveryAttempt, retries: usize) {
    let admitted = seconds(latest.admitted_ms);
    let orphan_ready = admitted + ORPHAN_GRACE_S;
    let ended = latest
        .window_ended_ms
        .or(latest.queued_ms)
        .map_or(admitted, seconds);
    let failure = if let Some(ms) = row.deep_stop_seen_ms {
        seconds(ms)
    } else {
        ended.max(orphan_ready)
    };
    let retry_due = RETRY_BACKOFF_S
        .get(retries)
        .filter(|_| retries > 0)
        .map(|backoff| failure + backoff);
    row.deep_missing_since = Some(admitted);
    row.unstarted_since = Some(admitted);
    row.retry_due_at = retry_due;
    row.ended_seen_at = Some(
        retry_due.unwrap_or(failure).max(ended).min(
            latest
                .retired_ms
                .map_or(f64::INFINITY, |ms| seconds(ms) - ENDED_CONFIRM_S),
        ),
    );
    row.retry_wait_since = Some(latest.hold_ms.map_or_else(
        || retry_due.unwrap_or(failure),
        |hold| seconds(hold).max(admitted),
    ));
}

pub(super) fn unfinished_retry(row: &InputState, latest: &RecoveryAttempt) -> Option<Admission> {
    let previous = latest.retry_of.as_deref()?;
    if latest.inbox_state != "queued"
        || latest.queue_state.is_some()
        || latest.window_id.is_some()
        || latest.request_key != format!("{READMIT_REQUEST_PREFIX}{}:{previous}", row.remote_id)
        || row
            .matched_runs
            .as_ref()
            .is_some_and(|runs| !runs.is_empty())
    {
        return None;
    }
    Some(Admission {
        input: row.remote_id.clone(),
        text: latest.text.clone(),
        author: match row.role() {
            Some("owner") => Some(InputAuthor::Owner),
            Some("member") => Some(InputAuthor::Member),
            _ => None,
        },
        retry_of: Some(previous.to_owned()),
        expected_provider_generation: None,
        continuation_source_run_id: None,
    })
}
