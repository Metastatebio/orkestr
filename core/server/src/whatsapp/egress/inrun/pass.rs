//! One observation pass of an input, and what a final does to the lines
//! still waiting.
//!
//! [`observe_input`] runs the in-run rules in the adapter's order for the
//! input at the head of the binding (`Worker.observe` in single-agent mode):
//! note new runs, send questions, record the run's activity, then progress
//! notes, `Update:` lines and the status line. [`final_exported`] and
//! [`final_settled`] retire the lines a final overtakes.

use super::run::{run_identity, JournalEvent, RunStatus};
use super::state::{InputState, Transport};
use super::{activity, ledger, progress, questions, updates};
use super::{Chat, PassError, Policy, RunReads};

/// `worker.observe`'s limit on matched runs per input.
pub const RUN_ID_LIMIT: usize = 128;

/// `input_activity.record`: the last status read of the input's own Deep run.
fn record_transport(input: &mut InputState, deep: Option<&RunStatus>, ids: &[String], now: f64) {
    let running = deep.is_some_and(|deep| {
        deep.phase_is("running") && deep.run_id.as_ref().is_some_and(|run| ids.contains(run))
    });
    let identity = if running {
        Some(run_identity(deep)).filter(|identity| !identity.fields().is_empty())
    } else {
        None
    };
    input.transport = Some(Transport {
        observed_at_ms: super::pytext::int(now * 1000.0),
        deep_running: running,
        deep_identity: identity,
    });
}

/// The in-run part of one observation of `input`. `events` are the journal
/// events after the input's cursor and `new_runs` the run IDs they prove for
/// the input.
pub fn observe_input(
    policy: Policy,
    input: &mut InputState,
    events: &[JournalEvent],
    new_runs: &[String],
    reads: &dyn RunReads,
    chat: &mut Chat,
    now: f64,
) -> Result<(), PassError> {
    let mut ids = input.matched_runs.clone();
    ids.extend(new_runs.iter().cloned());
    ids.sort();
    ids.dedup();
    if ids.len() > RUN_ID_LIMIT {
        return Err(PassError::Refused("too_many_runs"));
    }
    updates::note_runs(input, events, &ids, now);
    input.matched_runs = ids.clone();
    input.cursor = events
        .iter()
        .map(|event| event.sequence)
        .fold(input.cursor, i64::max);
    // `Worker.own_statuses`: the first run, in ID order, Core reports on.
    let deep = ids.iter().find_map(|run| {
        reads
            .status(run)
            .filter(|status| status.run_id.as_deref() == Some(run.as_str()))
    });
    let question_ids: Vec<String> = deep
        .as_ref()
        .and_then(|deep| deep.run_id.clone())
        .into_iter()
        .collect();
    questions::capture_questions(policy, input, reads, chat, events, &question_ids, now)?;
    record_transport(input, deep.as_ref(), &ids, now);
    if deep.as_ref().is_some_and(|deep| {
        deep.run_id.as_ref().is_some_and(|run| ids.contains(run))
            && (deep.phase_is("awaiting_acceptance") || deep.phase_is("completed"))
    }) {
        input.final_ready_at.get_or_insert(now);
    }
    if input.origin.as_deref() == Some("timer") && deep.is_none() {
        // The occurrence keeps waiting for its Deep run.
        return Ok(());
    }
    progress::capture_progress(policy, input, deep.as_ref(), &ids, reads, chat, now)?;
    updates::capture(policy, input, deep.as_ref(), &ids, reads, chat, now)?;
    activity::observe(policy, input, deep.as_ref(), reads, chat, now);
    Ok(())
}

/// A final of `input` was just exported (`Ledger._export`): a chat input's
/// answer retires every unsent heartbeat line of the chat, and the input's
/// unsent `Update:` lines and group copies.
pub fn final_exported(input: &InputState, chat: &mut Chat) {
    if input.origin.is_none() {
        let keys = ledger::withdraw_heartbeats(&mut chat.records);
        chat.withdraw(keys);
    }
    if input.updates.is_some() {
        let keys = ledger::withdraw_updates(&mut chat.records, &input.id);
        chat.withdraw(keys);
    }
}

/// The final of `input` got a terminal outcome (`Ledger._settle`): its unsent
/// progress outputs are retired.
pub fn final_settled(input: &str, chat: &mut Chat) {
    let keys = ledger::settle(&mut chat.records, input);
    chat.withdraw(keys);
}
