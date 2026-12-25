//! Throttled `Update:` lines of a long Deep run (`deep_updates.py`).
//!
//! While the input's own Deep run runs, the chat gets that run's latest
//! progress text, prefixed `Update:` and cut near 600 characters: the first
//! once the run has run 15 minutes, then at most one every 30 minutes, never
//! within two minutes of the input's heartbeat and never a text the input
//! already sent. A person's input gets the line as its own progress; a timer
//! run or a locally made request mirrored to the group gets a group copy on a
//! `status` parent as well. The input's final retires every line not sent
//! yet.

use super::super::adapter_exports;
use super::super::identity::{uuid5, DEEP_UPDATE};
use super::super::text::py_strip;
use super::ledger::{self, RecordKind};
use super::progress::{complete_progress, no_reply, still_held};
use super::pytext::{casefold, collapse, int, len, skip_chars};
use super::questions::{repeats_question, QUESTION_PREFIX};
use super::run::{
    event_time, provider_identity, JournalEvent, PayloadRead, RunIdentity, RunStatus,
};
use super::state::{Hold, InputState, Route, UpdateRun, Updates};
use super::{Chat, Emit, InRunKind, PassError, Policy, PseudoParent, RunReads};
use sha2::{Digest, Sha256};

/// `deep_updates.FIRST_AFTER_S`.
pub const FIRST_AFTER_S: f64 = 900.0;
/// `deep_updates.INTERVAL_S`.
pub const INTERVAL_S: f64 = 1800.0;
/// `deep_updates.MAX_CHARS`.
pub const MAX_CHARS: usize = 600;
/// `deep_updates.WORD_SLACK_CHARS`.
pub const WORD_SLACK_CHARS: usize = 120;
/// `deep_updates.PREFIX`.
pub const PREFIX: &str = "Update:";
/// `deep_updates.AFTER_STATUS_S`.
pub const AFTER_STATUS_S: f64 = 120.0;
/// `deep_updates.DIGEST_LIMIT`.
pub const DIGEST_LIMIT: usize = 64;
/// `deep_updates.RUN_LIMIT`.
pub const RUN_LIMIT: usize = 128;
/// `deep_updates.COPY_SOURCE_ID`.
pub const COPY_SOURCE_ID: &str = "status";
/// `deep_updates.COPY_LABEL`.
pub const COPY_LABEL: &str = "Update";

/// `deep_updates.body`: the update line for a progress text, or `None`.
pub fn body(text: Option<&str>) -> Option<String> {
    let text = text?;
    if no_reply(text) || py_strip(text).is_empty() {
        return None;
    }
    let mut text = py_strip(text).to_owned();
    let head: String = text.chars().take(len(PREFIX)).collect();
    if casefold(&head) == casefold(PREFIX) {
        text = py_strip(skip_chars(&text, len(PREFIX))).to_owned();
        if text.is_empty() {
            return None;
        }
    }
    if len(&text) > MAX_CHARS {
        let cut: Vec<char> = text.chars().take(MAX_CHARS).collect();
        let end = cut.iter().rposition(|c| *c == ' ' || *c == '\n');
        let mut cut: String = match end {
            Some(end) if end >= MAX_CHARS - WORD_SLACK_CHARS => cut[..end].iter().collect(),
            _ => cut.into_iter().collect(),
        };
        cut = super::super::text::py_rstrip(&cut).to_owned();
        text = format!("{cut} \u{2026}");
    }
    Some(format!("{PREFIX} {text}"))
}

/// `deep_updates.digest`.
pub fn digest(line: &str) -> String {
    let hash = Sha256::digest(casefold(&collapse(line)).as_bytes());
    hash.iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>()[..32]
        .to_owned()
}

/// `deep_updates.note_runs`: remember when each new run of the input started
/// (the first event naming it); call before `matched_runs` takes `ids`.
pub fn note_runs(input: &mut InputState, events: &[JournalEvent], ids: &[String], now: f64) {
    let known_runs: Vec<String> = input
        .updates
        .as_ref()
        .map(|updates| updates.runs.keys().cloned().collect())
        .unwrap_or_default();
    let mut new: Vec<&String> = ids.iter().filter(|id| !known_runs.contains(id)).collect();
    new.sort();
    new.dedup();
    if new.is_empty() {
        return;
    }
    let matched = input.matched_runs.clone();
    let admitted = input.admitted_at;
    let runs = &mut input.updates.get_or_insert_with(Updates::default).runs;
    for run in new {
        if runs.len() >= RUN_LIMIT {
            break;
        }
        if matched.contains(run) {
            let started = admitted.map_or(now, |admitted| now.min(admitted));
            runs.insert(run.clone(), UpdateRun::started(started));
            continue;
        }
        let started = events
            .iter()
            .filter(|event| event.run_id.as_deref() == Some(run.as_str()))
            .filter_map(|event| event_time(event.occurred_at.as_deref()))
            .filter(|at| *at <= now)
            .fold(now, f64::min);
        let started = admitted.map_or(started, |admitted| started.max(admitted));
        runs.insert(run.clone(), UpdateRun::started(started));
    }
}

impl UpdateRun {
    fn started(started_at: f64) -> Self {
        Self {
            started_at,
            ..Self::default()
        }
    }
}

/// `deep_updates.sent`: `payload_id` is the run's last `Update:` line.
pub fn sent(input: &InputState, run: Option<&str>, payload_id: &str) -> bool {
    let entry = run.and_then(|run| input.updates.as_ref()?.runs.get(run));
    !payload_id.is_empty() && entry.and_then(|entry| entry.payload.as_deref()) == Some(payload_id)
}

/// `deep_updates._sent_before`: the input already exported this text.
fn sent_before(input: &InputState, chat: &Chat, line: &str) -> bool {
    let value = digest(line);
    if input
        .updates
        .as_ref()
        .is_some_and(|updates| updates.digests.contains(&value))
    {
        return true;
    }
    ledger::progress_texts(&chat.records, &input.id).any(|text| {
        digest(text) == value || body(Some(text)).is_some_and(|line| digest(&line) == value)
    })
}

/// `deep_updates.capture`: one `Update:` line when the input's own running
/// Deep run is due.
pub fn capture(
    policy: Policy,
    input: &mut InputState,
    status: Option<&RunStatus>,
    ids: &[String],
    reads: &dyn RunReads,
    chat: &mut Chat,
    now: f64,
) -> Result<(), PassError> {
    let Some(status) = status.filter(|_| policy.deep_updates) else {
        return Ok(());
    };
    if policy.long_task_notes && policy.progress_updates && input.origin.is_none() && input.human()
    {
        // Its progress notes go on for the whole task: no second stream.
        return Ok(());
    }
    let route = input.update_route();
    let (Some(run), Some(payload_id), Some(route)) =
        (status.run_id.clone(), status.payload_id.clone(), route)
    else {
        return Ok(());
    };
    if !status.phase_is("running") || !ids.contains(&run) {
        return Ok(());
    }
    if input.final_flagged() {
        return Ok(());
    }
    let entry = input
        .updates
        .get_or_insert_with(Updates::default)
        .runs
        .entry(run.clone())
        .or_insert_with(|| UpdateRun::started(now));
    let due = match entry.sent_at {
        None => entry.started_at + FIRST_AFTER_S,
        Some(last) => last + INTERVAL_S,
    };
    if now < due {
        return Ok(());
    }
    let heartbeat = input
        .activity
        .as_ref()
        .and_then(|activity| activity.heartbeat_at);
    if heartbeat.is_some_and(|at| 0.0 <= now - at && now - at < AFTER_STATUS_S) {
        return Ok(());
    }
    let entry = input
        .updates
        .as_mut()
        .and_then(|updates| updates.runs.get_mut(&run))
        .expect("entry inserted above");
    if entry.examined.as_deref() == Some(payload_id.as_str())
        || input.questions.payloads.contains(&payload_id)
    {
        return Ok(());
    }
    if still_held(entry.held.as_ref(), &payload_id, now) {
        return Ok(());
    }
    let mut payload = match reads.payload(&payload_id) {
        PayloadRead::Found(payload) => Some(payload),
        PayloadRead::Removed => None,
        PayloadRead::Failed => return Err(PassError::Read),
    };
    if payload.as_ref().is_some_and(|payload| {
        payload.run_id.as_deref() != Some(run.as_str())
            || payload.payload_id.as_deref() != Some(payload_id.as_str())
    }) {
        chat.alert("deep_update_payload_mismatch");
        payload = None;
    }
    let text = payload
        .and_then(|payload| payload.text)
        .filter(|text| !text.starts_with(QUESTION_PREFIX));
    let line = body(text.as_deref());
    let held_here = entry
        .held
        .as_ref()
        .is_some_and(|hold| hold.payload_id == payload_id);
    if line.is_some() && !held_here {
        entry.held = Some(Hold {
            payload_id: payload_id.clone(),
            since: now,
            complete: complete_progress(text.as_deref()),
        });
        return Ok(());
    }
    entry.held = None;
    entry.examined = Some(payload_id.clone());
    let Some(line) = line else { return Ok(()) };
    if repeats_question(&input.questions.texts, text.as_deref().unwrap_or_default()) {
        return Ok(());
    }
    let identity = provider_identity(Some(&run), Some(status));
    export(
        policy,
        input,
        chat,
        &run,
        &payload_id,
        &line,
        identity,
        route,
        now,
    );
    Ok(())
}

/// `deep_updates.export`: the line (and its group copy) with the run's
/// last-sent time and digest. Nothing when the final came first or the
/// input already sent this text.
#[allow(clippy::too_many_arguments)]
fn export(
    policy: Policy,
    input: &mut InputState,
    chat: &mut Chat,
    run: &str,
    payload_id: &str,
    line: &str,
    mut identity: RunIdentity,
    route: Route,
    now: f64,
) {
    if input.final_flagged() || ledger::has_final_export(&chat.records, &input.id) {
        return;
    }
    if sent_before(input, chat, line) {
        return;
    }
    let source_key = format!("update:{}:{run}:{payload_id}", input.id);
    let export_id = uuid5(DEEP_UPDATE, &source_key);
    identity.attach_scope(&input.id);
    let text = adapter_exports::scrub(line, policy.audience());
    let update = Emit {
        kind: InRunKind::DeepUpdate,
        export_id,
        source_key,
        input: input.id.clone(),
        reports_on: Some(input.id.clone()),
        parent: None,
        progress: true,
        phase: "commentary",
        source: "rust-v2-adapter",
        text: text.clone(),
        identity: identity.clone(),
        created_at: now,
    };
    chat.emit(update, RecordKind::Update);
    if route == Route::Copy {
        let export_id = export_id.to_string();
        let remote = uuid5(DEEP_UPDATE, &format!("copy:{export_id}"));
        let copy = Emit {
            kind: InRunKind::DeepUpdateCopy,
            export_id: uuid5(DEEP_UPDATE, &format!("copy-reply:{export_id}")),
            source_key: format!("final:{remote}"),
            input: remote.to_string(),
            reports_on: Some(input.id.clone()),
            parent: Some(PseudoParent {
                label: COPY_LABEL.to_owned(),
                timer_source_id: COPY_SOURCE_ID,
                due_ms: int(now * 1000.0),
                post_author: None,
            }),
            progress: false,
            phase: "final_answer",
            source: "rust-v2-adapter",
            text: adapter_exports::scrub_twice(&text, policy.audience()),
            identity,
            created_at: now,
        };
        chat.emit(copy, RecordKind::UpdateCopy { update: export_id });
    }
    let value = digest(line);
    let updates = input.updates.get_or_insert_with(Updates::default);
    if let Some(entry) = updates.runs.get_mut(run) {
        entry.sent_at = Some(now);
        entry.sent += 1;
        entry.digest = Some(value.clone());
        entry.payload = Some(payload_id.to_owned());
    }
    updates.digests.push(value);
    let excess = updates.digests.len().saturating_sub(DIGEST_LIMIT);
    updates.digests.drain(..excess);
}
