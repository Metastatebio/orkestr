//! Owner messages typed in the web UI or sent through the owner API, and the
//! answers awaited for them (`Worker.discover_web`, `drive_web`,
//! `drive_web_one`, `web_answer`).
//!
//! Only snapshot rows marked `origin` `web` or `api` by an owner qualify,
//! never a message Core admitted from WhatsApp. Each is mirrored once under
//! a pseudo parent and its accepted Deep answer follows; an answer is
//! awaited while the message waits or its run works, a failed or silent run drops the watch, and
//! an operator note's silent answer is acknowledged with `Noted.`. Message
//! corrections and host tool results are awaited as task updates without a
//! mirror, and so are notes from another thread or the operator session. A
//! host result or note qualifies by Core's own admission records, once per
//! message, only for the conversation's one chat and only from the recorded
//! start of these answers on. Only its final answer is sent, no progress. The
//! messages of connected apps are shown by [`super::apps`]. When
//! the owner replies to an input the chat is never shown, the mirror leaves
//! out its excerpt.

use super::super::super::adapter_exports::{self, web_excerpt, web_text};
use super::super::super::inrun::{self, progress, run::RunStatus, state::WebWatchState};
use super::super::super::notices;
use super::super::super::text::py_strip;
use super::super::inrun::{policy, pseudo_export, Prefetched};
use super::super::ledger::recall_progress;
use super::super::{CoreView, ObserverError, Pass};
use super::accepted::{self, phase, refused, run_id, DEEP_TERMINAL_PHASES};
use super::inputs::ANSWER_MAX_MS;
use super::{kind_of, Emit, State, Watch};
use fancy_regex::Regex;
use orkestr_v2_store_sqlite::whatsapp_egress::{
    ConnectedAppMessage, HostResult, HOST_RESULT_ANSWER,
};
use serde_json::Value;
use std::collections::BTreeSet;
use std::sync::LazyLock;

/// `worker.WEB_PAGE`, `WEB_PAGES`.
pub const WEB_PAGE: u16 = 50;
pub const WEB_PAGES: usize = 4;
/// Accepted answers one pass reads; the next pass follows at once. Messages
/// without an accepted answer never count: one that joined another turn gets
/// no run of its own, and many of them would hold back the answers behind.
pub const WEB_ANSWERS_PER_PASS: usize = 8;
/// `worker.WEB_NO_RUN_GRACE_S`.
pub const WEB_NO_RUN_GRACE_MS: i64 = 120 * 1000;
/// `ledger.OPERATOR_NOTE_PATTERN`.
static OPERATOR_NOTE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\[Operator note \(not typed by [^)\]\r\n]+\)[^\]\r\n]*\]").expect("note pattern")
});

fn operator_note(text: &str) -> bool {
    let head: String = text.chars().take(400).collect();
    OPERATOR_NOTE.is_match(&head).unwrap_or(false)
}

pub(super) fn has_watch(state: &State, message_id: &str) -> bool {
    state.watches.iter().any(|w| w.message_id == message_id)
}

/// `Ledger.await_internal_context`: idempotent by message ID.
fn await_internal(state: &mut State, row: &Value, excerpt: &str, since_ms: i64) {
    let message_id = row["message_id"].as_str().unwrap_or_default();
    if has_watch(state, message_id) {
        return;
    }
    let sequence = row["sequence"].as_i64().unwrap_or_default();
    state.watches.push(Watch {
        message_id: message_id.to_owned(),
        sequence,
        event_id: None,
        cursor: sequence - 1,
        since_ms,
        runs: Vec::new(),
        excerpt: excerpt.to_owned(),
        operator_note: None,
        thread_ask: None,
        thread_name: None,
        internal_context: true,
        host_result: false,
        connected_app: None,
        progress: None,
    });
}

/// Whether an answer of `watch` is already queued (after a restart).
pub fn answered<V>(pass: &Pass<'_, V>, watch: &Watch) -> bool {
    let answer = adapter_exports::web_answer(
        &watch.labels(),
        "",
        None,
        pass.binding.audience,
        false,
        None,
        Default::default(),
    )
    .id
    .to_string();
    [
        "web_answer",
        "web_answer_noted",
        "thread_ask_answer",
        "task_update",
        HOST_RESULT_ANSWER,
    ]
    .iter()
    .any(|kind| pass.ledger.contains(kind, &answer))
}

/// The WhatsApp messages Core admitted after `after` (never mirrored).
async fn whatsapp_ids<V: CoreView>(
    view: &V,
    mut after: i64,
) -> Result<BTreeSet<String>, ObserverError> {
    let mut ids = BTreeSet::new();
    loop {
        let value = view.whatsapp_inputs(after, 500).await?;
        let rows = value
            .get("inputs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for row in &rows {
            if let Some(id) = row.get("message_id").and_then(Value::as_str) {
                ids.insert(id.to_owned());
            }
            after = after.max(row.get("sequence").and_then(Value::as_i64).unwrap_or(after));
        }
        if rows.len() < 500 {
            return Ok(ids);
        }
    }
}

/// `Worker.discover_web`: mirror new owner web and API messages and start
/// awaiting their answers.
pub async fn discover<V: CoreView>(
    pass: &Pass<'_, V>,
    state: &mut State,
) -> Result<Vec<Emit>, ObserverError> {
    let policy = &pass.binding.policy;
    if !policy.web_mirror {
        return Ok(Vec::new());
    }
    let mut cursor = state.start(state.web_cursor, policy.switched_sequence);
    let mut own: Option<BTreeSet<String>> = None;
    let mut out = Vec::new();
    for _ in 0..WEB_PAGES {
        let value = pass.view.snapshot(Some(cursor), WEB_PAGE).await?;
        // Read after the page: one read before it can lack a message that was
        // admitted in between, and the cursor would pass that message.
        let mut host_results: Option<Vec<HostResult>> = None;
        let mut apps: Option<Vec<ConnectedAppMessage>> = None;
        let rows = value
            .get("messages")
            .and_then(Value::as_array)
            .filter(|rows| rows.len() <= usize::from(WEB_PAGE))
            .ok_or_else(|| refused("snapshot_shape"))?
            .clone();
        for row in &rows {
            let sequence = row.get("sequence").filter(|s| s.is_i64() || s.is_u64());
            let (Some(sequence), Some(message_id), Some(text)) = (
                sequence.and_then(Value::as_i64),
                row.get("message_id").and_then(Value::as_str),
                row.get("text").and_then(Value::as_str),
            ) else {
                return Err(refused("snapshot_shape"));
            };
            if sequence <= cursor {
                return Err(refused("snapshot_shape"));
            }
            let origin = row.get("origin").and_then(Value::as_str);
            let notified = origin == Some("revision")
                && row.pointer("/revisions/notice_for/agent_notified") == Some(&Value::Bool(true));
            if notified {
                // A correction is never mirrored as chat text; the agent's
                // answer to it still reaches the group.
                uuid::Uuid::parse_str(message_id).map_err(|_| refused("snapshot_shape"))?;
                await_internal(state, row, "Message correction", pass.now_ms);
                // After a restart its answer may be queued already.
                state
                    .watches
                    .retain(|w| w.message_id != message_id || !answered(pass, w));
            }
            // `actor_kind` is the message's author.
            let author = row.get("actor_kind").and_then(Value::as_str);
            if origin == Some("api") && author == Some("v1_agent") {
                if host_results.is_none() {
                    host_results = Some(match pass.view.host_results(policy.answers_since).await {
                        Ok(found) => found,
                        // Keep what this pass found; the row is read again.
                        Err(_) if !out.is_empty() => return Ok(out),
                        Err(error) => return Err(error.into()),
                    });
                }
                let found = host_results
                    .iter()
                    .flatten()
                    .find(|result| result.message_id == message_id);
                if let Some(result) = found {
                    await_internal(state, row, "Task update", result.admitted_ms);
                    if let Some(watch) = state
                        .watches
                        .iter_mut()
                        .find(|watch| watch.message_id == message_id)
                    {
                        watch.host_result = true;
                    }
                    // After a restart its answer may be queued already.
                    state
                        .watches
                        .retain(|w| w.message_id != message_id || !answered(pass, w));
                } else {
                    let row = (message_id, sequence, text);
                    match from_app(pass, state, &mut apps, row).await {
                        Ok(shown) => out.extend(shown),
                        // Keep what this pass found; the row is read again.
                        Err(_) if !out.is_empty() => return Ok(out),
                        Err(error) => return Err(error),
                    }
                }
            }
            if matches!(origin, Some("web" | "api"))
                && author == Some("owner")
                && !py_strip(text).is_empty()
            {
                if own.is_none() {
                    own = Some(whatsapp_ids(pass.view, policy.switched_sequence).await?);
                }
                if !own.as_ref().is_some_and(|ids| ids.contains(message_id)) {
                    uuid::Uuid::parse_str(message_id).map_err(|_| refused("snapshot_shape"))?;
                    let text = match quoted_input(row, text) {
                        Some((quoted, own_text)) => match pass.view.internal_input(quoted).await {
                            Ok(true) => own_text,
                            Ok(false) => text,
                            Err(_) if !out.is_empty() => return Ok(out),
                            Err(error) => return Err(error.into()),
                        },
                        None => text,
                    };
                    let body = web_text(text, policy.attachments);
                    if !body.is_empty() {
                        out.extend(mirror(pass, state, row, message_id, sequence, &body));
                    }
                }
            }
            cursor = sequence;
            state.web_cursor = Some(cursor);
        }
        state.web_cursor = Some(cursor);
        if value.get("next_cursor").is_none_or(Value::is_null) {
            return Ok(out);
        }
    }
    state.behind = true;
    Ok(out)
}

/// A connected app's message, read once per page into `apps`.
async fn from_app<V: CoreView>(
    pass: &Pass<'_, V>,
    state: &mut State,
    apps: &mut Option<Vec<ConnectedAppMessage>>,
    (message_id, sequence, text): (&str, i64, &str),
) -> Result<Option<Emit>, ObserverError> {
    if apps.is_none() {
        let since = pass.binding.policy.answers_since.connected_apps;
        *apps = Some(pass.view.connected_app_messages(since).await?);
    }
    let found = apps
        .iter()
        .flatten()
        .find(|message| message.message_id == message_id);
    match found {
        Some(message) => super::apps::show(pass, state, message, sequence, text).await,
        None => Ok(None),
    }
}

/// The message ID the owner's reply quotes, and the text without the line that
/// holds its excerpt.
fn quoted_input<'a>(row: &'a Value, text: &'a str) -> Option<(&'a str, &'a str)> {
    let quoted = row.pointer("/reply_to/message_id")?.as_str()?;
    let (line, own_text) = text.split_once("\n\n")?;
    line.starts_with("[Replying to ")
        .then_some((quoted, own_text))
}

/// `Ledger.enqueue_web`: the mirror and its watch, once per message.
fn mirror<V>(
    pass: &Pass<'_, V>,
    state: &mut State,
    row: &Value,
    message_id: &str,
    sequence: i64,
    body: &str,
) -> Vec<Emit> {
    let identity = adapter_exports::ExportIdentity {
        model: Some("unreported".to_owned()),
        ..Default::default()
    };
    let export = adapter_exports::web_mirror(message_id, body, pass.binding.audience, identity);
    let mirrored = pass
        .ledger
        .output(&format!("whatsapp-egress:web_mirror:{}", export.id));
    let watch = Watch {
        message_id: message_id.to_owned(),
        sequence,
        event_id: None,
        cursor: sequence - 1,
        since_ms: mirrored.as_ref().map_or(pass.now_ms, |m| m.created_ms),
        runs: Vec::new(),
        excerpt: web_excerpt(body),
        operator_note: Some(operator_note(row["text"].as_str().unwrap_or_default())),
        thread_ask: None,
        thread_name: None,
        internal_context: false,
        host_result: false,
        connected_app: None,
        progress: None,
    };
    if has_watch(state, message_id) || answered(pass, &watch) {
        return Vec::new();
    }
    state.watches.push(watch);
    if pass.ledger.contains("web_mirror", &export.id.to_string()) {
        return Vec::new();
    }
    vec![Emit::Pseudo {
        files: Vec::new(),
        kind: kind_of("web_mirror"),
        export,
    }]
}

fn dropped(watch: &Watch, reason: &str) -> Emit {
    Emit::decide(watch.answer_kind(false).id, &watch.message_id, reason)
}

/// `Worker.drive_web`: deliver the accepted answer of each awaited message.
pub async fn drive<V: CoreView>(
    pass: &Pass<'_, V>,
    state: &mut State,
) -> Result<Vec<Emit>, ObserverError> {
    let mut out = Vec::new();
    let mut active = Vec::new();
    let mut index = 0;
    while index < state.watches.len() {
        let watch = &mut state.watches[index];
        if watch.runs.is_empty() && pass.now_ms - watch.since_ms > ANSWER_MAX_MS {
            match accepted::still_awaited(pass, &watch.message_id, watch.since_ms).await {
                Ok(Some(runs)) => watch.runs = runs,
                Ok(None) => {
                    let watch = state.watches.remove(index);
                    out.push(dropped(&watch, "answer_timeout"));
                    continue;
                }
                // Transient: asked again at the next pass.
                Err(_) => {}
            }
            if watch.runs.is_empty() {
                index += 1;
                continue;
            }
        }
        active.push(index);
        index += 1;
    }
    if active.is_empty() {
        return Ok(out);
    }
    let cursor = active
        .iter()
        .map(|&i| state.watches[i].cursor)
        .min()
        .unwrap_or_default();
    let (events, caught_up) = accepted::page(pass.view, cursor).await?;
    let mut shared = Shared {
        events,
        caught_up,
        out,
        answers: 0,
        behind: false,
        window_closed: None,
    };
    let mut finished = BTreeSet::new();
    let mut failed = None;
    for &i in &active {
        let watch = &mut state.watches[i];
        match drive_one(pass, watch, &mut shared).await {
            Ok(Some(emits)) => {
                shared.out.extend(emits);
                finished.insert(i);
            }
            Ok(None) => {}
            Err(ObserverError::Refused(reason)) => {
                shared.out.push(dropped(watch, &reason));
                finished.insert(i);
            }
            Err(error) => failed = Some(format!("{error:?}")),
        }
    }
    // A failed read is retried like any failed slice, never at once.
    state
        .errors
        .extend(failed.map(|error| ("drive_web", error)));
    let earliest = active
        .iter()
        .filter(|i| !finished.contains(i))
        .map(|&i| state.watches[i].cursor)
        .min();
    let moved = earliest.is_some_and(|earliest| earliest > cursor);
    let mut index = 0;
    state.watches.retain(|_| {
        let keep = !finished.contains(&index);
        index += 1;
        keep
    });
    state.behind |= shared.behind || (!caught_up && moved);
    Ok(shared.out)
}

/// What the watches of one pass share.
struct Shared {
    /// The journal from the earliest cursor on, and whether it ends there.
    events: Vec<Value>,
    caught_up: bool,
    out: Vec<Emit>,
    /// The accepted answers read so far.
    answers: usize,
    /// The limit was reached: these answers left, and more may be ready.
    behind: bool,
    /// Whether the conversation's window is closed, once read.
    window_closed: Option<bool>,
}

/// `Worker.drive_web_one`: `Some` when the watch is finished.
async fn drive_one<V: CoreView>(
    pass: &Pass<'_, V>,
    watch: &mut Watch,
    shared: &mut Shared,
) -> Result<Option<Vec<Emit>>, ObserverError> {
    let view = pass.view;
    if watch.event_id.is_none() {
        let first = view.events(watch.sequence - 1, 1).await?;
        let event = first.first();
        let matches = event.is_some_and(|event| {
            accepted::sequence(event) == watch.sequence
                && event.pointer("/payload_ref_or_safe_payload/message_id")
                    == Some(&Value::String(watch.message_id.clone()))
        });
        let Some(event_id) = event
            .filter(|_| matches)
            .and_then(|event| event.get("event_id"))
            .and_then(Value::as_str)
        else {
            return Err(refused("web_event_mismatch"));
        };
        watch.event_id = Some(event_id.to_owned());
        watch.cursor = watch.sequence;
    }
    let known = |event: &Value| accepted::sequence(event) <= watch.cursor;
    let events = &shared.events[shared.events.partition_point(known)..];
    let event_id = watch.event_id.clone().unwrap_or_default();
    accepted::note_runs(
        events,
        (&watch.message_id, &event_id),
        &mut watch.runs,
        &mut watch.cursor,
    )?;
    let sent: Vec<String> = events
        .iter()
        .filter_map(inrun::run::JournalEvent::from_json)
        .filter(|event| {
            let run = event.run_id.as_deref();
            run.is_some_and(|run| watch.runs.iter().any(|own| own == run))
        })
        .filter_map(|event| event.observation_payload_id)
        .collect();
    let progress = web_state(watch);
    let labels = progress.watch.clone();
    let replaced = recall_progress(&mut progress.seen, &mut progress.progress_at, sent, |id| {
        pass.ledger.web_progress_output(&labels, id)
    });
    if !watch.runs.is_empty() && shared.answers == WEB_ANSWERS_PER_PASS {
        shared.behind = true;
        return Ok(None);
    }
    let deep = accepted::deep_statuses(view, &watch.runs).await?;
    if let Some(done) = deep.iter().rev().find(|d| phase(d) == Some("completed")) {
        let answer = web_answer(pass, watch, run_id(done)).await?;
        let answer = super::apps::guard(pass, watch, answer).await?;
        shared.answers += 1;
        return Ok(Some(answer));
    }
    let mut live = false;
    for status in deep
        .iter()
        .filter(|d| !phase(d).is_some_and(|p| DEEP_TERMINAL_PHASES.contains(&p)))
    {
        live = true;
        if !watch.host_result && watch.connected_app.is_none() && shared.caught_up {
            if let Some(note) = web_progress(pass, watch, status).await? {
                shared.out.push(note);
                if !replaced.is_empty() {
                    shared.out.push(Emit::Replace(replaced.clone()));
                }
            }
        }
    }
    if live {
        return Ok(None);
    }
    if let Some(last) = deep.last() {
        if deep.iter().any(|run| phase(run) == Some("cancelled"))
            && accepted::goes_on(pass, &watch.message_id).await?
        {
            return Ok(None);
        }
        if let Some(text) = policy_notice(last, &watch.runs) {
            let identity = policy_identity(last);
            let notice = vec![answer(pass, watch, &text, None, identity, false).await];
            return Ok(Some(super::apps::guard(pass, watch, notice).await?));
        }
        let phase = phase(last).map_or("None".to_owned(), str::to_owned);
        return Ok(Some(vec![dropped(watch, &format!("deep_{phase}"))]));
    }
    if !shared.caught_up || pass.now_ms - watch.since_ms < WEB_NO_RUN_GRACE_MS {
        return Ok(None);
    }
    let closed = match shared.window_closed {
        Some(closed) => closed,
        None => {
            let window = view.window().await?;
            let state = window.as_ref().map(|w| w.get("state"));
            let closed = state.is_none_or(|s| s.and_then(Value::as_str) == Some("closed"));
            *shared.window_closed.insert(closed)
        }
    };
    if !closed {
        return Ok(None);
    }
    if accepted::goes_on(pass, &watch.message_id).await? {
        // Its turn comes with the next window, or came during this pass.
        return Ok(None);
    }
    Ok(Some(vec![dropped(watch, "no_run")]))
}

/// The progress record of `watch`, started with it.
fn web_state(watch: &mut Watch) -> &mut WebWatchState {
    let labels = watch.labels();
    watch.progress.get_or_insert_with(|| WebWatchState {
        watch: labels,
        since: watch.since_ms as f64 / 1000.0,
        seen: Vec::new(),
        progress_at: None,
        hold: None,
    })
}

async fn web_progress<V: CoreView>(
    pass: &Pass<'_, V>,
    watch: &mut Watch,
    status: &Value,
) -> Result<Option<Emit>, ObserverError> {
    let policy = policy(&pass.binding.policy);
    let status = RunStatus::from_json(status);
    if !policy.progress_updates || !status.phase_is("running") {
        return Ok(None);
    }
    let now = pass.now_ms as f64 / 1000.0;
    let progress = web_state(watch);
    let Some(payload) = progress::web_progress_payload(policy, progress, &status, now) else {
        return Ok(None);
    };
    let mut reads = Prefetched::default();
    reads.read_payload(pass.view, payload).await;
    let mut chat = inrun::Chat::default();
    progress::web_progress(policy, progress, &status, &reads, &mut chat, now).map_err(|error| {
        match error {
            inrun::PassError::Refused(code) => refused(code),
            inrun::PassError::Read => {
                super::super::ViewError::unavailable("progress_payload").into()
            }
        }
    })?;
    Ok(chat.actions.into_iter().find_map(|action| match action {
        inrun::Action::Emit(emit) => pseudo_export(&emit).map(|export| Emit::Pseudo {
            files: Vec::new(),
            kind: kind_of("web_progress"),
            export,
        }),
        _ => None,
    }))
}

fn model_token(status: &Value, key: &str) -> Option<String> {
    status
        .get("models")
        .and_then(|m| m.get(key))
        .and_then(Value::as_str)
        .filter(|v| {
            (1..=64).contains(&v.len())
                && v.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-_:".contains(&b))
        })
        .map(str::to_owned)
}

fn refused_model(status: &Value) -> String {
    model_token(status, "refused_model")
        .or_else(|| model_token(status, "resolved_model"))
        .unwrap_or_else(|| "unreported".to_owned())
}

/// `policy_refusal.notice`: the English text a web answer carries when the
/// provider refused the run under its content policy.
fn policy_notice(status: &Value, runs: &[String]) -> Option<String> {
    let own = runs.iter().any(|run| run == run_id(status));
    let policy = status.pointer("/failure/class").and_then(Value::as_str) == Some("policy");
    if !own || !matches!(phase(status), Some("failed" | "cancelled")) || !policy {
        return None;
    }
    let model = refused_model(status);
    let shown = if model == "unreported" {
        "unreported model"
    } else {
        model.as_str()
    };
    Some(notices::render(
        notices::Lang::En,
        notices::Template::Policy,
        &[("model", notices::Value::Str(shown))],
    ))
}

/// The identity a policy notice carries.
fn policy_identity(status: &Value) -> adapter_exports::ExportIdentity {
    adapter_exports::ExportIdentity {
        provider: model_token(status, "provider"),
        model: Some(refused_model(status)),
        ..Default::default()
    }
}

/// `Worker.web_answer`.
async fn web_answer<V: CoreView>(
    pass: &Pass<'_, V>,
    watch: &Watch,
    run: &str,
) -> Result<Vec<Emit>, ObserverError> {
    let raw = accepted::accepted_text(pass.view, watch.sequence, run).await?;
    let identity = accepted::provider_identity(pass.view, Some(run), None).await;
    let Some(text) = accepted::render_final(pass.view, &raw).await? else {
        if watch.operator_note != Some(true) {
            return Ok(vec![dropped(watch, "no_reply")]);
        }
        let noted = notices::SILENT_FINAL_ACKNOWLEDGEMENT;
        return Ok(vec![answer(pass, watch, noted, None, identity, true).await]);
    };
    let (text, files) = accepted::answer_parts(pass.binding, &text).await?;
    let footer = accepted::needs_you(pass.view, &text).await;
    let mut emit = answer(pass, watch, &text, footer, identity, false).await;
    if let Emit::Pseudo { files: slot, .. } = &mut emit {
        *slot = files;
    }
    Ok(vec![emit])
}

/// `Ledger.complete_web`.
async fn answer<V>(
    pass: &Pass<'_, V>,
    watch: &Watch,
    text: &str,
    footer: Option<adapter_exports::NeedsYouFooter>,
    identity: adapter_exports::ExportIdentity,
    noted: bool,
) -> Emit {
    let binding = pass.binding;
    let goals = binding.goals_line().await;
    let export = adapter_exports::web_answer(
        &watch.labels(),
        text,
        footer.as_ref(),
        binding.audience,
        binding.routine,
        goals.as_deref(),
        identity,
    );
    Emit::Pseudo {
        files: Vec::new(),
        kind: watch.answer_kind(noted),
        export,
    }
}
