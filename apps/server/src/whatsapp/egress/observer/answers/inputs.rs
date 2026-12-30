//! The accepted Deep answer of a person's WhatsApp input, and the shared
//! final path of timer and ledger continuation inputs.
//!
//! The adapter matched the input's runs by its exact source tuple, took the
//! first run (in ID order) that Core reports as a Deep run, adopted that
//! run's canonical acceptance, rendered the payload through the reply
//! settings, took reply-file markers out, added the Needs-you footer and
//! exported the final (`Worker.observe`, `adopt_acceptance`, `timer_final`,
//! `Ledger.complete`). This module does the same for one awaited input.
//! An input whose Deep run waits for acceptance asks Core to accept it
//! (`CoreAction::Accept`); one that ends without an accepted answer is left
//! to the notice slice.

use super::super::super::adapter_exports::{
    self, append_goals, append_needs_you, scrub_twice, ExportIdentity, Parent, PseudoExport,
};
use super::super::super::identity::{self, uuid5};
use super::super::super::text::{py_strip, take_chars};
use super::super::super::{local_reply_mirror as local, notices};
use super::super::{CoreAction, CoreView, ObserverError, Pass};
use super::accepted::{self, phase, refused, run_id, DEEP_TERMINAL_PHASES};
use super::{kind_of, Emit, State};
use orkestr_v2_store_sqlite::whatsapp_egress::LocalInput;
use serde_json::Value;
use uuid::Uuid;

/// Inputs read per page of `/whatsapp-inputs`.
pub const INPUT_PAGE: u16 = 50;
/// How long an answer is awaited without a look at Core's own records
/// (`worker.WEB_ANSWER_MAX_S`, above the four-hour window ceiling); see
/// [`accepted::still_awaited`].
pub const ANSWER_MAX_MS: i64 = 5 * 3600 * 1000;

/// What the awaited input is.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Origin {
    /// A person's WhatsApp message.
    Person,
    Local(Box<LocalInput>),
    /// A timer occurrence (`origin: timer`) with its claim.
    Timer {
        claim_id: String,
        source_timer_id: String,
        label: String,
    },
    /// A task ledger system continuation (`origin: ledger`).
    Ledger {
        label: String,
    },
}

/// One input whose accepted answer is awaited.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InputWatch {
    pub message_id: String,
    /// Original WhatsApp input whose final identity is stable across attempts.
    pub original_input: Option<String>,
    pub event_id: String,
    pub sequence: i64,
    pub cursor: i64,
    pub since_ms: i64,
    pub runs: Vec<String>,
    pub origin: Origin,
    /// The acceptance Core was asked for, once.
    pub accept_requested: Option<String>,
}

impl InputWatch {
    pub fn new(
        message_id: &str,
        event_id: &str,
        sequence: i64,
        since_ms: i64,
        origin: Origin,
    ) -> Self {
        Self {
            message_id: message_id.to_owned(),
            original_input: None,
            event_id: event_id.to_owned(),
            sequence,
            cursor: sequence - 1,
            since_ms,
            runs: Vec::new(),
            origin,
            accept_requested: None,
        }
    }

    fn kind(&self) -> &'static str {
        match self.origin {
            Origin::Person => "reply_final",
            Origin::Local(_) => "local_reply_mirror",
            Origin::Timer { .. } => "timer_final",
            Origin::Ledger { .. } => "ledger_continuation_final",
        }
    }

    /// The pseudo timer parent the adapter lists for a timer-shaped input
    /// (`Ledger.enqueue_timer`).
    pub fn parent(&self) -> Option<Parent> {
        let (label, source) = match &self.origin {
            Origin::Person | Origin::Local(_) => return None,
            Origin::Timer {
                label,
                source_timer_id,
                ..
            } => (
                take_chars(
                    &format!("Scheduled timer: {label}"),
                    adapter_exports::TIMER_TEXT_LIMIT,
                ),
                source_timer_id.clone(),
            ),
            Origin::Ledger { label } => (label.clone(), "ledger".to_owned()),
        };
        Some(Parent {
            remote_id: uuid5(identity::TIMER, &self.message_id),
            label,
            timer_source_id: source,
            post_author: None,
        })
    }
}

/// Where an awaited input stands after one pass.
pub enum Progress {
    /// Keep awaiting.
    Wait,
    /// Done: emit these and stop awaiting.
    Done(Vec<Emit>),
}

/// The Deep run that answers `watch`, as Core reports it now.
///
/// Core knows the runs of an answer it accepted. A restarted observer meets
/// every old input here: without this it read the chat's journal for each.
async fn own_run<V: CoreView>(
    view: &V,
    watch: &mut InputWatch,
) -> Result<Option<Value>, ObserverError> {
    let answered = if watch.cursor < watch.sequence {
        let state = view.answer_state(&watch.message_id).await?;
        state.filter(|state| state.accepted)
    } else {
        None
    };
    let accepted = answered.is_some();
    if let Some(state) = answered {
        watch.runs = state.runs;
    } else {
        let (events, _caught_up) = accepted::page(view, watch.cursor).await?;
        accepted::note_runs(
            &events,
            (&watch.message_id, &watch.event_id),
            &mut watch.runs,
            &mut watch.cursor,
        )?;
    }
    // `own_statuses`: the first run in ID order Core reports as Deep, a
    // cancelled one only when there is no other. Of an accepted input it is
    // the run that was accepted: another one may have failed before it.
    let mut deep = None;
    for run in &watch.runs {
        if let Some(status) = view.execution(run, false).await? {
            if run_id(&status) == run {
                let other = match phase(&status) {
                    Some("cancelled") => true,
                    Some("completed") => false,
                    _ => accepted,
                };
                if !other || deep.is_none() {
                    deep = Some(status);
                }
                if !other {
                    break;
                }
            }
        }
    }
    if accepted {
        // Only now: after a failed read the next pass asks Core again.
        watch.cursor = watch.sequence;
    }
    Ok(deep)
}

/// Drive one awaited input once.
pub async fn drive_one<V: CoreView>(
    pass: &Pass<'_, V>,
    watch: &mut InputWatch,
) -> Result<Progress, ObserverError> {
    let view = pass.view;
    let kind = watch.kind();
    if watch.runs.is_empty() {
        match accepted::still_awaited(pass, &watch.message_id, watch.since_ms).await? {
            Some(runs) => watch.runs = runs,
            None => {
                return Ok(Progress::Done(vec![Emit::decide(
                    kind,
                    &watch.message_id,
                    "answer_timeout",
                )]))
            }
        }
    }
    let deep = own_run(view, watch).await?;
    let Some(deep) = deep else {
        return Ok(Progress::Wait);
    };
    let run = run_id(&deep).to_owned();
    match phase(&deep) {
        Some("completed") => {}
        Some("awaiting_acceptance") => {
            if watch.accept_requested.as_deref() == Some(run.as_str()) {
                return Ok(Progress::Wait);
            }
            let candidate = deep.get("acceptance_candidate");
            let completion = candidate
                .filter(|c| c.get("run_id").and_then(Value::as_str) == Some(run.as_str()))
                .and_then(|c| c.get("completion_event_id"))
                .and_then(Value::as_str);
            let revision = deep.get("revision").and_then(Value::as_i64);
            let (Some(completion), Some(revision)) = (completion, revision) else {
                return Err(refused("proposal_shape"));
            };
            watch.accept_requested = Some(run.clone());
            // The input stays awaited until the acceptance is observed.
            return Ok(Progress::Done(vec![Emit::Core(CoreAction::Accept {
                run_id: run,
                completion_event_id: completion.to_owned(),
                expected_revision: revision,
            })]));
        }
        Some("cancelled") if accepted::goes_on(pass, &watch.message_id).await? => {
            return Ok(Progress::Wait);
        }
        Some(phase) if DEEP_TERMINAL_PHASES.contains(&phase) => {
            // Refused or continued by the notice slice.
            return Ok(Progress::Done(vec![Emit::decide(
                kind,
                &watch.message_id,
                format!("deep_{phase}"),
            )]));
        }
        _ => return Ok(Progress::Wait),
    }
    // `adopt_acceptance`: exactly one canonical acceptance of this run.
    let rows = accepted::accepted_rows(view, watch.sequence, &run).await?;
    let row = match rows.as_slice() {
        [] => return Err(refused("execution_requires_review")),
        [row] => row,
        _ => return Err(refused("acceptance_receipt")),
    };
    let field = |key: &str| {
        row.get(key)
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
    };
    let (Some(acceptance), Some(_completion)) =
        (field("acceptance_event_id"), field("completion_event_id"))
    else {
        return Err(refused("acceptance_receipt"));
    };
    let payload_id = field("payload_id");
    let (Some(payload_id), Some(Value::Bool(false))) = (payload_id, row.get("payload_removed"))
    else {
        return Err(refused("payload_mismatch"));
    };
    let payload = view.payload(payload_id).await?;
    let raw = match (
        payload.get("run_id").and_then(Value::as_str),
        payload.get("payload_id").and_then(Value::as_str),
        payload.get("text").and_then(Value::as_str),
    ) {
        (Some(r), Some(p), Some(text))
            if r == run && p == payload_id && !py_strip(text).is_empty() =>
        {
            text.to_owned()
        }
        _ => return Err(refused("payload_mismatch")),
    };
    let acceptance = acceptance.to_owned();
    let text = final_text(pass, watch, &raw).await?;
    let identity = accepted::provider_identity(view, Some(&run), Some(&deep)).await;
    if let Origin::Local(input) = &watch.origin {
        let emit = local_final(pass, input, &acceptance, text.as_deref(), identity).await?;
        return Ok(Progress::Done(emit.into_iter().collect()));
    }
    let Some(text) = text else {
        // V1 never transports an exact NO_REPLY; nothing reaches the chat.
        return Ok(Progress::Done(vec![Emit::decide(
            kind,
            &watch.message_id,
            "no_reply",
        )]));
    };
    Ok(Progress::Done(vec![
        compose(pass, watch, &acceptance, &text, identity).await?,
    ]))
}

/// `Worker.timer_final` (timer outcome, then reply settings) or
/// `render_final` for any other input.
pub async fn final_text<V: CoreView>(
    pass: &Pass<'_, V>,
    watch: &InputWatch,
    raw: &str,
) -> Result<Option<String>, ObserverError> {
    if let Origin::Timer { claim_id, .. } = &watch.origin {
        if !claim_id.is_empty() {
            match pass.view.timer_outcome(claim_id, raw).await {
                Ok(value) => match value.get("deliver") {
                    Some(Value::Bool(true)) => {}
                    Some(Value::Bool(false)) => return Ok(None),
                    _ => return Err(refused("outcome_shape")),
                },
                Err(error) if error.status == Some(404) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    accepted::render_final(pass.view, raw).await
}

/// The final export: reply files out of the text, Needs you, the export
/// scrub and the goal footer; the route path for a person's input, the timer
/// path for a timer or ledger continuation.
async fn compose<V: CoreView>(
    pass: &Pass<'_, V>,
    watch: &InputWatch,
    acceptance: &str,
    text: &str,
    identity: ExportIdentity,
) -> Result<Emit, ObserverError> {
    let binding = pass.binding;
    let kind = kind_of(watch.kind());
    let export_id = match watch.parent() {
        None => uuid5(
            identity::CORE_FINAL,
            watch.original_input.as_deref().unwrap_or(&watch.message_id),
        ),
        Some(_) => Uuid::parse_str(acceptance).map_err(|_| refused("acceptance_receipt"))?,
    };
    // A restarted observer reads old answers again. One that was sent goes
    // nowhere, so it gets no files.
    let (mut body, files) = if pass.ledger.contains(kind.id, &export_id.to_string()) {
        (text.to_owned(), Vec::new())
    } else {
        accepted::answer_parts(binding, text).await?
    };
    let footer = accepted::needs_you(pass.view, &body).await;
    append_needs_you(&mut body, footer.as_ref(), binding.routine);
    let mut body = scrub_twice(&body, binding.audience);
    if binding.routine {
        append_goals(&mut body, binding.goals_line().await.as_deref());
    }
    match watch.parent() {
        None => Ok(Emit::Route {
            kind,
            export_id,
            text: body,
            identity,
            files,
        }),
        Some(parent) => Ok(Emit::Pseudo {
            files,
            kind,
            export: PseudoExport {
                id: export_id,
                parent,
                text: body,
                notice: false,
                source: "rust-v2-pilot",
                identity,
            },
        }),
    }
}

async fn local_final<V: CoreView>(
    pass: &Pass<'_, V>,
    input: &LocalInput,
    acceptance: &str,
    text: Option<&str>,
    identity: ExportIdentity,
) -> Result<Option<Emit>, ObserverError> {
    let binding = pass.binding;
    let (_, copy) = local::copy_ids(&input.message_id, acceptance);
    // Nothing goes to the chat, or it was sent before a restart: no files.
    if !input.group_mirror
        || pass
            .ledger
            .contains("local_reply_mirror", &copy.to_string())
    {
        return Ok(None);
    }
    let prepared = accepted::prepare_files(binding, text.unwrap_or_default()).await?;
    let author = local::LocalAuthor {
        role: &input.role,
        label: Some(&input.label),
        source: Some(&input.source),
        group_mirror: input.group_mirror,
        connected_assistant_label: input.connected_assistant_label.as_deref(),
    };
    let message = local::LocalFinal {
        id: acceptance,
        text: &prepared.text,
        notice: false,
        no_reply: text.is_none(),
        files: prepared
            .files
            .iter()
            .map(|file| file.reference.filename.as_str())
            .collect(),
        identity,
    };
    if !local::wanted(&author, &message) {
        return Ok(None);
    }
    let footer = accepted::needs_you(pass.view, &prepared.text).await;
    let goals = binding.goals_line().await;
    Ok(Some(Emit::Pseudo {
        files: prepared
            .files
            .iter()
            .map(|file| file.reference.clone())
            .collect(),
        kind: kind_of("local_reply_mirror"),
        export: local::copy(&local::GroupCopy {
            input: &input.message_id,
            request: &input.text,
            author,
            message,
            lang: notices::language_for(Some(&input.text), true, &[]),
            audience: binding.audience,
            routine: binding.routine,
            footer: footer.as_ref(),
            goals: goals.as_deref(),
        }),
    }))
}

pub(super) async fn drive_local<V: CoreView>(
    pass: &Pass<'_, V>,
    state: &mut State,
) -> Result<Vec<Emit>, ObserverError> {
    let mut cursor = state.start(state.local_cursor, pass.binding.policy.switched_sequence);
    loop {
        let inputs = pass.view.local_inputs(cursor, INPUT_PAGE).await?;
        let full = inputs.len() == usize::from(INPUT_PAGE);
        for input in inputs {
            if input.sequence <= cursor {
                return Err(refused("local_inputs_shape"));
            }
            cursor = input.sequence;
            if !super::super::notices::local::refusal_queued(pass.ledger, &input.message_id) {
                let evidence = pass.view.whatsapp_recovery(&input.message_id).await?;
                let mut watch = match evidence.as_ref().and_then(|e| e.attempts.last()) {
                    Some(attempt) if attempt.inbox_state == "retired" => continue,
                    Some(attempt) => InputWatch::new(
                        &attempt.message_id,
                        &attempt.event_id,
                        attempt.sequence,
                        attempt.admitted_ms.min(pass.now_ms),
                        Origin::Person,
                    ),
                    None => InputWatch::new(
                        &input.message_id,
                        &input.event_id,
                        input.sequence,
                        input.admitted_ms.min(pass.now_ms),
                        Origin::Person,
                    ),
                };
                watch.original_input =
                    (watch.message_id != input.message_id).then(|| input.message_id.clone());
                let Some(runs) =
                    accepted::still_awaited(pass, &watch.message_id, watch.since_ms).await?
                else {
                    continue;
                };
                watch.runs = runs;
                watch.origin = Origin::Local(Box::new(input));
                state.local.push(watch);
            }
        }
        state.local_cursor = Some(cursor);
        if !full {
            break;
        }
    }
    drive_all(pass, &mut state.local).await
}

/// Adopt new WhatsApp inputs and drive every awaited one.
pub async fn drive_inputs<V: CoreView>(
    pass: &Pass<'_, V>,
    state: &mut State,
) -> Result<Vec<Emit>, ObserverError> {
    let switch = pass.binding.policy.switched_sequence;
    let mut cursor = state.start(state.input_cursor, switch);
    loop {
        let value = pass.view.whatsapp_inputs(cursor, INPUT_PAGE).await?;
        let rows = value
            .get("inputs")
            .and_then(Value::as_array)
            .ok_or_else(|| refused("inputs_shape"))?;
        let mut discovered = Vec::new();
        for row in rows {
            let text = |key: &str| row.get(key).and_then(Value::as_str);
            let (Some(message), Some(event), Some(sequence)) = (
                text("message_id"),
                text("event_id"),
                row.get("sequence").and_then(Value::as_i64),
            ) else {
                return Err(refused("inputs_shape"));
            };
            if sequence <= cursor {
                return Err(refused("inputs_shape"));
            }
            cursor = sequence;
            let observed = row
                .get("observed_at_ms")
                .and_then(Value::as_i64)
                .unwrap_or(pass.now_ms);
            if super::super::notices::final_export(pass.ledger, message) {
                continue;
            }
            let evidence = pass.view.whatsapp_recovery(message).await?;
            let mut watch = InputWatch::new(message, event, sequence, observed, Origin::Person);
            if let Some(evidence) = &evidence {
                let Some(attempt) = evidence.attempts.last() else {
                    return Err(refused("recovery_without_attempts"));
                };
                if attempt.inbox_state == "retired" {
                    continue;
                }
                watch = InputWatch::new(
                    &attempt.message_id,
                    &attempt.event_id,
                    attempt.sequence,
                    attempt.admitted_ms,
                    Origin::Person,
                );
                watch.original_input = (attempt.message_id != message).then(|| message.to_owned());
            }
            if let Some(runs) =
                accepted::still_awaited(pass, &watch.message_id, watch.since_ms).await?
            {
                watch.runs = runs;
                watch.since_ms = watch.since_ms.min(pass.now_ms);
                discovered.push(watch);
            }
        }
        state.inputs.extend(discovered);
        state.input_cursor = Some(cursor);
        if rows.len() < usize::from(INPUT_PAGE) {
            break;
        }
    }
    drive_all(pass, &mut state.inputs).await
}

/// Drive awaited inputs in order; a refused input is dropped with its
/// reason, a failed read is retried next pass.
pub async fn drive_all<V: CoreView>(
    pass: &Pass<'_, V>,
    watches: &mut Vec<InputWatch>,
) -> Result<Vec<Emit>, ObserverError> {
    let mut out = Vec::new();
    let mut keep = Vec::with_capacity(watches.len());
    for mut watch in std::mem::take(watches) {
        match drive_one(pass, &mut watch).await {
            Ok(Progress::Wait) => keep.push(watch),
            Ok(Progress::Done(emits)) => {
                let accept = emits.iter().any(|e| matches!(e, Emit::Core(_)));
                out.extend(emits);
                if accept {
                    keep.push(watch);
                }
            }
            Err(ObserverError::Refused(reason)) => {
                out.push(Emit::decide(watch.kind(), &watch.message_id, reason));
            }
            Err(_) => keep.push(watch),
        }
    }
    *watches = keep;
    Ok(out)
}

#[cfg(test)]
#[path = "inputs_tests.rs"]
mod tests;
