//! Heartbeats and activity notices of a running turn (`activity.py`).
//!
//! A person's input whose Deep run runs gets a short "still working" line
//! after quiet spells of 3, 5 and 7 minutes, then every 15 minutes, at most
//! six, one per chat per five minutes, never while an answer is on its way.
//! An input queued behind any working run of its conversation gets one
//! waiting line after the first quiet spell, and no alert. With heartbeats off, a running turn gets the 10-minute activity
//! notice (at most twice); a run that cannot be confirmed running gets the
//! missing-run notice every 30 minutes. Every line is a template on its own
//! `Status` parent, never model text.

use super::super::adapter_exports;
use super::super::identity::{uuid5, NOTICE};
use super::super::notices::{self, Template, Value};
use super::ledger::{self, RecordKind};
use super::pytext::{floordiv, int};
use super::run::{run_identity, RunIdentity, RunStatus};
use super::state::InputState;
use super::{Chat, Emit, InRunKind, Policy, PseudoParent, RunReads};

/// `activity.INTERVAL_S`.
pub const INTERVAL_S: f64 = 600.0;
/// `activity.MISSING_RUN_INTERVAL_S`.
pub const MISSING_RUN_INTERVAL_S: f64 = 1800.0;
/// `activity.SECOND_HEALTHY_AFTER_S`.
pub const SECOND_HEALTHY_AFTER_S: f64 = 3600.0;
/// `activity.POLL_GAP_S`: status reads further apart pause the clock.
pub const POLL_GAP_S: f64 = 60.0;
/// `activity.HEARTBEAT_GAPS_S`.
pub const HEARTBEAT_GAPS_S: [f64; 3] = [180.0, 300.0, 420.0];
/// `activity.HEARTBEAT_LATER_S`.
pub const HEARTBEAT_LATER_S: f64 = 900.0;
/// `activity.HEARTBEAT_MAX`.
pub const HEARTBEAT_MAX: i64 = 6;
/// `activity.HEARTBEAT_CHAT_SPACING_S`.
pub const HEARTBEAT_CHAT_SPACING_S: f64 = 300.0;
/// `activity.LAG_ALERT_S`.
pub const LAG_ALERT_S: f64 = 1200.0;
/// `activity.WAITING_CHECK_S`.
pub const WAITING_CHECK_S: f64 = 15.0;
/// `activity.WAITING_ROWS`.
pub const WAITING_ROWS: usize = 64;
/// `ledger.LIVE_HEAD_ACTIVITY_S` in milliseconds.
pub const LIVE_HEAD_ACTIVITY_MS: f64 = 120_000.0;

/// Deep phases after which no status line is due.
const ENDED: [&str; 8] = [
    "awaiting_acceptance",
    "completed",
    "failed",
    "lost",
    "blocked",
    "cancelled",
    "stopped",
    "interrupted",
];

/// `activity.heartbeat_gap`: the quiet spell before heartbeat `sent + 1`.
pub fn heartbeat_gap(sent: i64) -> Option<f64> {
    if sent >= HEARTBEAT_MAX {
        return None;
    }
    Some(
        usize::try_from(sent)
            .ok()
            .and_then(|index| HEARTBEAT_GAPS_S.get(index).copied())
            .unwrap_or(HEARTBEAT_LATER_S),
    )
}

/// `activity.heartbeat_applies`: only where a person waits.
pub fn heartbeat_applies(policy: Policy, input: &InputState) -> bool {
    policy.deep_heartbeat && input.origin.is_none() && input.human()
}

/// `activity.has_final`.
fn has_final(input: &InputState, chat: &Chat) -> bool {
    input.final_flagged() || ledger::has_final_export(&chat.records, &input.id)
}

/// Which status line `post_status` writes.
struct Line {
    kind: InRunKind,
    heartbeat: bool,
}

/// `activity.post_status`: one status line on its own `Status` parent.
fn post_status(
    policy: Policy,
    chat: &mut Chat,
    input: &InputState,
    text: &str,
    identity: RunIdentity,
    line: Line,
    now: f64,
) {
    let sequence = int(now * 1000.0);
    let source = format!("heartbeat:{}:{sequence}", input.id);
    let remote = uuid5(NOTICE, &format!("input:{source}"));
    let mut identity = identity;
    identity.attach_scope(&remote.to_string());
    let emit = Emit {
        kind: line.kind,
        export_id: uuid5(NOTICE, &format!("reply:{source}")),
        source_key: format!("final:{remote}"),
        input: remote.to_string(),
        reports_on: Some(input.id.clone()),
        parent: Some(PseudoParent {
            label: "Status".to_owned(),
            timer_source_id: "status",
            due_ms: sequence,
            post_author: None,
        }),
        progress: false,
        phase: "final_answer",
        source: "rust-v2-adapter",
        text: adapter_exports::scrub_twice(text, policy.audience()),
        identity,
        created_at: now,
    };
    chat.emit(
        emit,
        RecordKind::Status {
            heartbeat: line.heartbeat,
            until: None,
        },
    );
}

fn language(input: &InputState, chat: &Chat) -> notices::Lang {
    notices::language_for(input.text.as_deref(), input.origin.is_none(), &chat.recent)
}

/// `activity.match_lagging`: Core's journal head is past the input's own
/// cursor, so its run match may not be read yet.
fn match_lagging(reads: &dyn RunReads, input: &InputState) -> bool {
    reads.journal_head().is_some_and(|head| head > input.cursor)
}

/// `activity.observe`: called only after a successful status read of the
/// input's own runs (`deep` is the Deep status, if any).
pub fn observe(
    policy: Policy,
    input: &mut InputState,
    deep: Option<&RunStatus>,
    reads: &dyn RunReads,
    chat: &mut Chat,
    now: f64,
) {
    let Some(since) = input.admitted_at else {
        return;
    };
    if input.completed() || input.local() {
        return;
    }
    let mut deep = deep;
    if deep
        .and_then(|deep| deep.phase.as_deref())
        .is_some_and(|phase| ENDED.contains(&phase))
    {
        return;
    }
    let matched = deep
        .and_then(|deep| deep.run_id.as_deref())
        .is_some_and(|run| input.matched_runs.iter().any(|id| id == run));
    if !matched {
        deep = None;
        if now - since >= HEARTBEAT_GAPS_S[0] {
            if let Some(busy) = reads.busy_run() {
                queued_behind(policy, input, chat, &busy, now);
                return;
            }
        }
        if now - since >= INTERVAL_S && match_lagging(reads, input) {
            let activity = input.activity();
            let lag = *activity.match_lag_since.get_or_insert(now);
            if now - lag >= LAG_ALERT_S && !activity.match_lag_alerted {
                activity.match_lag_alerted = true;
                chat.alert("run_match_lagging");
            }
            return;
        }
        if let Some(activity) = input.activity.as_mut() {
            activity.match_lag_since = None;
        }
    }
    let phase = deep.and_then(|deep| deep.phase.clone());
    let running = phase.as_deref() == Some("running");
    let heartbeat = running && heartbeat_applies(policy, input);
    {
        let activity = input.activity();
        let gap = now - activity.observed_at.unwrap_or(now);
        if gap > POLL_GAP_S {
            // A missed status read is no evidence of a running task: the
            // clock pauses across it.
            activity.paused_s = Some(activity.paused() + gap);
            activity.progress_at = Some(now);
            activity.resumed_at = Some(now);
        }
        let payload = deep.and_then(|deep| deep.payload_id.clone());
        if payload.is_some() && payload != activity.payload_id {
            activity.payload_id = payload;
            activity.progress_at = Some(now);
        }
        activity.observed_at = Some(now);
        if running {
            activity.problem = false;
        }
    }
    let activity = input.activity.clone().unwrap_or_default();
    let paused = activity.paused();
    let mut times = if heartbeat {
        vec![
            since + paused,
            activity.resumed_at.unwrap_or(since),
            activity.heartbeat_at.unwrap_or(since),
        ]
    } else {
        vec![since + paused, activity.progress_at.unwrap_or(since)]
    };
    times.extend(ledger::delivered_times(
        &chat.records,
        &input.id,
        &input.questions.payloads,
        now,
    ));
    let mut in_transit = false;
    if heartbeat {
        let (answers, pending) = ledger::chat_answers(&chat.records, since, now);
        times.extend(answers);
        in_transit = pending || ledger::update_pending(&chat.records, &input.id);
    }
    if has_final(input, chat) || (heartbeat && in_transit) {
        return;
    }
    let due = if heartbeat {
        heartbeat_gap(activity.heartbeats)
    } else {
        Some(INTERVAL_S)
    };
    let quiet = times.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    if !due.is_some_and(|due| now - quiet >= due) {
        return;
    }
    if running {
        let count = activity.healthy_notices;
        if !heartbeat
            && (count >= 2 || (count != 0 && now - since - paused < SECOND_HEALTHY_AFTER_S))
        {
            return;
        }
    } else {
        let activity = input.activity();
        if !activity.problem {
            activity.problem = true;
            chat.alert("no_running_task");
        }
        if now
            - activity
                .missing_notice_at
                .unwrap_or(-MISSING_RUN_INTERVAL_S)
            < MISSING_RUN_INTERVAL_S
        {
            return;
        }
    }
    let spacing = match (running, heartbeat) {
        (true, true) => HEARTBEAT_CHAT_SPACING_S,
        (true, false) => INTERVAL_S,
        (false, _) => MISSING_RUN_INTERVAL_S,
    };
    if !ledger::status_slot_free(&chat.records, chat.work_delivered, now, spacing) {
        return;
    }
    let minutes = int(floordiv(now - since - paused, 60.0)).max(0);
    let lang = language(input, chat);
    let (text, kind) = if heartbeat {
        (
            notices::render(
                lang,
                Template::DeepHeartbeat,
                &[("minutes", Value::Int(minutes.max(1)))],
            ),
            InRunKind::Heartbeat,
        )
    } else if running {
        (
            notices::render(
                lang,
                Template::ActivityRunning,
                &[("minutes", Value::Int(minutes))],
            ),
            InRunKind::ActivityRunning,
        )
    } else {
        let state = phase
            .as_deref()
            .filter(|phase| !phase.is_empty())
            .unwrap_or("no run observed");
        (
            notices::render(
                lang,
                Template::ActivityMissing,
                &[
                    ("state", Value::Str(state)),
                    ("minutes", Value::Int(minutes)),
                ],
            ),
            InRunKind::ActivityMissing,
        )
    };
    post_status(
        policy,
        chat,
        input,
        &text,
        run_identity(deep),
        Line { kind, heartbeat },
        now,
    );
    let activity = input.activity();
    if running {
        activity.healthy_notices += 1;
        if heartbeat {
            activity.heartbeat_at = Some(now);
            activity.heartbeats += 1;
        }
    } else {
        activity.missing_notice_at = Some(now);
    }
}

/// `ledger._live_head_rowid`: the earliest running input whose own Deep run
/// was last seen running within two minutes.
fn live_head(inputs: &[InputState], now: f64) -> Option<usize> {
    inputs
        .iter()
        .enumerate()
        .filter(|(_, input)| !input.completed() && input.phase.as_deref() == Some("running"))
        .take(8)
        .find(|(_, input)| {
            input.transport.as_ref().is_some_and(|transport| {
                let age = now * 1000.0 - transport.observed_at_ms as f64;
                transport.deep_running
                    && !input.refused
                    && !input.absorbed
                    && (0.0..=LIVE_HEAD_ACTIVITY_MS).contains(&age)
            })
        })
        .map(|(index, _)| index)
}

/// `activity.tell_waiting`: tell a person once that an earlier task finishes
/// before their message. `None` when nothing is due for this input, `false`
/// when the chat must stay quiet for now, `true` when the line was posted.
fn tell_waiting(
    policy: Policy,
    input: &mut InputState,
    chat: &mut Chat,
    since: f64,
    identity: RunIdentity,
    now: f64,
) -> Option<bool> {
    let told = input
        .activity
        .as_ref()
        .is_some_and(|activity| activity.heartbeats > 0);
    if told || has_final(input, chat) {
        return None;
    }
    let (answers, in_transit) = ledger::chat_answers(&chat.records, since, now);
    if in_transit {
        return Some(false);
    }
    let quiet = ledger::delivered_times(&chat.records, &input.id, &input.questions.payloads, now)
        .into_iter()
        .chain(answers)
        .fold(since, f64::max);
    if now - quiet < HEARTBEAT_GAPS_S[0] {
        return None;
    }
    if !ledger::status_slot_free(
        &chat.records,
        chat.work_delivered,
        now,
        HEARTBEAT_CHAT_SPACING_S,
    ) {
        return Some(false);
    }
    let text = notices::render(language(input, chat), Template::DeepHeartbeatWaiting, &[]);
    let line = Line {
        kind: InRunKind::HeartbeatWaiting,
        heartbeat: true,
    };
    post_status(policy, chat, input, &text, identity, line, now);
    let activity = input.activity();
    activity.heartbeat_at = Some(now);
    activity.heartbeats = 1;
    Some(true)
}

/// `activity.queued_behind`: the input has no run yet, but the conversation
/// works on another task. The missing-run clock starts over.
fn queued_behind(
    policy: Policy,
    input: &mut InputState,
    chat: &mut Chat,
    busy: &RunStatus,
    now: f64,
) {
    let activity = input.activity();
    activity.observed_at = Some(now);
    activity.progress_at = Some(now);
    activity.problem = false;
    activity.match_lag_since = None;
    activity.match_lag_alerted = false;
    if !heartbeat_applies(policy, input) {
        return;
    }
    if let Some(since) = input.arrived_at.or(input.admitted_at) {
        tell_waiting(policy, input, chat, since, run_identity(Some(busy)), now);
    }
}

/// `activity.waiting`: the one line for a person's input queued behind a
/// running turn. `inputs` is the binding's inputs in arrival order.
pub fn waiting(policy: Policy, inputs: &mut [InputState], chat: &mut Chat, now: f64) {
    if !policy.deep_heartbeat {
        return;
    }
    if chat
        .waiting_checked
        .is_some_and(|checked| 0.0 <= now - checked && now - checked < WAITING_CHECK_S)
    {
        return;
    }
    chat.waiting_checked = Some(now);
    let Some(head) = live_head(inputs, now) else {
        return;
    };
    let identity = inputs[head]
        .transport
        .as_ref()
        .and_then(|transport| transport.deep_identity.clone())
        .unwrap_or_default();
    let rows: Vec<usize> = (head + 1..inputs.len())
        .filter(|index| !inputs[*index].completed())
        .take(WAITING_ROWS)
        .collect();
    for index in rows {
        let input = &inputs[index];
        let activity = input.activity.clone().unwrap_or_default();
        let Some(since) = input.arrived_at else {
            continue;
        };
        if !heartbeat_applies(policy, input)
            || input.absorbed
            || input.refused
            || input.blocked
            || input.steered
            || input.final_ready_at.is_some()
            || now - activity.observed_at.unwrap_or(-POLL_GAP_S - 1.0) <= POLL_GAP_S
        {
            continue;
        }
        let identity = identity.clone();
        if tell_waiting(policy, &mut inputs[index], chat, since, identity, now).is_none() {
            continue;
        }
        return;
    }
}
