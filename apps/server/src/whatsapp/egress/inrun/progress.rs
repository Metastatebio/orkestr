//! Progress notes of a running turn (`Worker.capture_progress`,
//! `Ledger.add_progress`, `Worker.web_progress`).
//!
//! With `progress_updates` on, the chat gets up to three distinct progress
//! payloads of the input's own running Deep run, at least a minute apart. A
//! task that runs on then sends its newest one at most every ten minutes
//! ([`Policy::long_task_notes`]); what lies between is never sent later. A
//! snapshot the model is still writing is held until it ends a sentence and
//! settles for five seconds, or stays unchanged for twenty
//! (`outbound_text.py`), so neither half a sentence nor the final answer
//! itself goes out as progress.

use super::super::adapter_exports;
use super::super::identity::{uuid5, NOTICE};
use super::super::text::{py_rstrip, py_strip};
use super::ledger::{self, RecordKind};
use super::pytext::{int, len};
use super::questions::{export_question, repeats_question, QUESTION_PREFIX};
use super::run::{provider_identity, PayloadRead, RunStatus};
use super::state::{Added, Hold, InputState, WebWatchState};
use super::updates;
use super::{Chat, Emit, InRunKind, PassError, Policy, PseudoParent, RunReads};

/// `ledger.PROGRESS_LIMIT`: payloads examined per input or web message.
pub const PROGRESS_LIMIT: usize = 3;
/// `worker.PROGRESS_INTERVAL_S`.
pub const PROGRESS_INTERVAL_S: f64 = 60.0;
/// The pace after the first [`PROGRESS_LIMIT`] notes of a long task.
pub const PROGRESS_LATER_S: f64 = 600.0;
/// `worker.PROGRESS_MAX_CHARS`.
pub const PROGRESS_MAX_CHARS: usize = 3500;
/// `outbound_text.PROGRESS_HOLD_S`: an unfinished snapshot is sent once it
/// stayed the latest this long.
pub const PROGRESS_HOLD_S: f64 = 20.0;
/// `outbound_text.PROGRESS_SETTLE_S`: a finished snapshot must stay the latest
/// this long while the run still runs.
pub const PROGRESS_SETTLE_S: f64 = 5.0;

const TERMINALS: &str = ".!?\u{2026}\u{3002}\u{ff01}\u{ff1f}";
const CLOSERS: &str = "*_`)]}\"'\u{201d}\u{2019}\u{bb}";

/// `outbound_text.complete_progress`: the snapshot ends at a sentence or
/// paragraph boundary.
pub fn complete_progress(text: Option<&str>) -> bool {
    let Some(text) = text else { return false };
    if text.ends_with("\n\n") && !py_strip(text).is_empty() {
        return true;
    }
    let body = py_rstrip(text);
    let stripped = py_rstrip(body.trim_end_matches(|c| CLOSERS.contains(c)));
    stripped
        .chars()
        .next_back()
        .is_some_and(|last| TERMINALS.contains(last))
}

/// Whether another note may go out after `sent` of them, the last at `last`.
fn note_due(policy: Policy, sent: usize, last: f64, now: f64) -> bool {
    let gap = if sent < PROGRESS_LIMIT {
        PROGRESS_INTERVAL_S
    } else if policy.long_task_notes {
        PROGRESS_LATER_S
    } else {
        return false;
    };
    now - last >= gap
}

/// `outbound_text.progress_hold_s`.
pub fn hold_s(hold: &Hold) -> f64 {
    if hold.complete {
        PROGRESS_SETTLE_S
    } else {
        PROGRESS_HOLD_S
    }
}

/// The held snapshot `payload_id` is still within its hold.
pub fn still_held(hold: Option<&Hold>, payload_id: &str, now: f64) -> bool {
    hold.is_some_and(|hold| hold.payload_id == payload_id && now - hold.since < hold_s(hold))
}

/// `text[:3500].rstrip() + " …"` for a text over the limit.
pub fn cut(text: &str) -> String {
    if len(text) > PROGRESS_MAX_CHARS {
        let head: String = text.chars().take(PROGRESS_MAX_CHARS).collect();
        format!("{} \u{2026}", py_rstrip(&head))
    } else {
        text.to_owned()
    }
}

/// `ledger.no_reply`.
pub fn no_reply(text: &str) -> bool {
    py_strip(text) == "NO_REPLY"
}

fn read(reads: &dyn RunReads, payload_id: &str) -> Result<super::run::Payload, PassError> {
    match reads.payload(payload_id) {
        PayloadRead::Found(payload) => Ok(payload),
        // Progress reads do not tolerate a removed payload: the pass stops.
        PayloadRead::Removed | PayloadRead::Failed => Err(PassError::Read),
    }
}

/// Whether the run's newest text is the first one it began after the chat added
/// a message to it. That one does not wait for the pace of the notes.
fn answers_added(input: &mut InputState, status: &RunStatus, reads: &dyn RunReads) -> bool {
    let Some(added) = &input.added else {
        return false;
    };
    let text = match status.payload_id.as_deref().map(|id| reads.payload(id)) {
        Some(PayloadRead::Found(payload)) => payload.text.unwrap_or_default(),
        Some(_) => return false,
        None => String::new(),
    };
    match added {
        // A text the turn still writes on is the old one.
        Added::After(old) if old.is_empty() || !text.starts_with(old.as_str()) => {
            !py_strip(&text).is_empty()
        }
        _ => {
            input.added = Some(Added::After(text));
            false
        }
    }
}

/// `Worker.capture_progress`: export a distinct intermediate payload of the
/// input's own running run, bounded and spaced.
pub fn capture_progress(
    policy: Policy,
    input: &mut InputState,
    status: Option<&RunStatus>,
    ids: &[String],
    reads: &dyn RunReads,
    chat: &mut Chat,
    now: f64,
) -> Result<(), PassError> {
    let Some(status) = status.filter(|status| {
        policy.progress_updates && status.phase_is("running") && reads.caught_up()
    }) else {
        return Ok(());
    };
    let run = status.run_id.as_deref();
    let answers_added = answers_added(input, status, reads);
    let Some(payload_id) = status.payload_id.as_deref() else {
        return Ok(());
    };
    if !run.is_some_and(|run| ids.iter().any(|id| id == run))
        || input.progress_seen.iter().any(|seen| seen == payload_id)
    {
        return Ok(());
    }
    if input
        .questions
        .payloads
        .iter()
        .any(|seen| seen == payload_id)
    {
        return Ok(());
    }
    if updates::sent(input, run, payload_id) {
        return Ok(());
    }
    let last = input.progress_at.or(input.admitted_at).unwrap_or(now);
    if !answers_added && !note_due(policy, input.progress_seen.len(), last, now) {
        return Ok(());
    }
    if still_held(input.progress_hold.as_ref(), payload_id, now) {
        return Ok(());
    }
    let payload = read(reads, payload_id)?;
    if payload.run_id.as_deref() != run || payload.payload_id.as_deref() != Some(payload_id) {
        return Err(PassError::Refused("progress_payload_mismatch"));
    }
    let text = payload.text.as_deref();
    if export_question(policy, input, reads, chat, payload_id, text, run, now)? {
        return Ok(());
    }
    let held_here = input
        .progress_hold
        .as_ref()
        .is_some_and(|hold| hold.payload_id == payload_id);
    if let Some(text) = text.filter(|text| !py_strip(text).is_empty() && !held_here) {
        input.progress_hold = Some(Hold {
            payload_id: payload_id.to_owned(),
            since: now,
            complete: complete_progress(Some(text)),
        });
        return Ok(());
    }
    input.progress_hold = None;
    input.progress_seen.push(payload_id.to_owned());
    input.progress_at = Some(now);
    let Some(text) = text.filter(|text| {
        !py_strip(text).is_empty()
            && !no_reply(text)
            && !repeats_question(&input.questions.texts, text)
    }) else {
        return Ok(());
    };
    let text = cut(text);
    // `Ledger.add_progress`: at most three progress notes per input.
    if !answers_added
        && !policy.long_task_notes
        && ledger::progress_notes(&chat.records, &input.id) >= PROGRESS_LIMIT
    {
        return Ok(());
    }
    if answers_added {
        input.added = None;
    }
    let source_key = input_source_key(&input.id, payload_id);
    let mut identity = provider_identity(run, Some(status));
    identity.attach_scope(&input.id);
    let emit = Emit {
        kind: InRunKind::ProgressNote,
        export_id: uuid5(NOTICE, &source_key),
        source_key,
        input: input.id.clone(),
        reports_on: Some(input.id.clone()),
        parent: None,
        progress: true,
        phase: "commentary",
        source: "rust-v2-adapter",
        text: adapter_exports::scrub(&text, policy.audience()),
        identity,
        created_at: now,
    };
    chat.emit(emit, RecordKind::ProgressNote);
    Ok(())
}

/// The source key shared by progress exports and their delivery lookup.
pub fn input_source_key(input: &str, payload: &str) -> String {
    format!("progress:{input}:{payload}")
}

/// The payload to read once the watch's spacing and hold permit it.
pub fn web_progress_payload<'a>(
    policy: Policy,
    watch: &WebWatchState,
    status: &'a RunStatus,
    now: f64,
) -> Option<&'a str> {
    if !policy.progress_updates || !status.phase_is("running") {
        return None;
    }
    let payload_id = status.payload_id.as_deref()?;
    if watch.seen.iter().any(|seen| seen == payload_id)
        || !note_due(
            policy,
            watch.seen.len(),
            watch.progress_at.unwrap_or(watch.since),
            now,
        )
        || still_held(watch.hold.as_ref(), payload_id, now)
    {
        return None;
    }
    Some(payload_id)
}

/// `Worker.web_progress` and `Ledger.web_progress`: one progress note of an
/// awaited web, thread-ask or internal answer's running run.
pub fn web_progress(
    policy: Policy,
    watch: &mut WebWatchState,
    status: &RunStatus,
    reads: &dyn RunReads,
    chat: &mut Chat,
    now: f64,
) -> Result<(), PassError> {
    let Some(payload_id) = web_progress_payload(policy, watch, status, now) else {
        return Ok(());
    };
    let payload = read(reads, payload_id)?;
    if payload.run_id != status.run_id || payload.payload_id.as_deref() != Some(payload_id) {
        return Err(PassError::Refused("progress_payload_mismatch"));
    }
    let text = payload.text.as_deref();
    let held_here = watch
        .hold
        .as_ref()
        .is_some_and(|hold| hold.payload_id == payload_id);
    if let Some(text) = text.filter(|text| {
        !py_strip(text).is_empty() && !text.starts_with(QUESTION_PREFIX) && !held_here
    }) {
        watch.hold = Some(Hold {
            payload_id: payload_id.to_owned(),
            since: now,
            complete: complete_progress(Some(text)),
        });
        return Ok(());
    }
    watch.hold = None;
    watch.progress_at = Some(now);
    watch.seen.push(payload_id.to_owned());
    let Some(text) = text.filter(|text| {
        !py_strip(text).is_empty() && !no_reply(text) && !text.starts_with(QUESTION_PREFIX)
    }) else {
        return Ok(());
    };
    let run = status.run_id.as_deref();
    let export = adapter_exports::web_progress(
        &watch.watch,
        payload_id,
        text,
        policy.audience(),
        adapter_exports::ExportIdentity::default(),
    );
    let mut identity = provider_identity(run, Some(status));
    identity.attach_scope(&export.parent.remote_id.to_string());
    let emit = Emit {
        kind: InRunKind::WebProgress,
        export_id: export.id,
        source_key: format!("final:{}", export.parent.remote_id),
        input: export.parent.remote_id.to_string(),
        reports_on: None,
        parent: Some(PseudoParent {
            label: export.parent.label,
            timer_source_id: if watch.watch.internal_context {
                adapter_exports::source::TASK_UPDATE_PROGRESS
            } else {
                adapter_exports::source::WEB_PROGRESS
            },
            due_ms: int(now * 1000.0),
            post_author: None,
        }),
        progress: false,
        phase: "final_answer",
        source: export.source,
        text: export.text,
        identity,
        created_at: now,
    };
    chat.emit(emit, RecordKind::Other);
    Ok(())
}
