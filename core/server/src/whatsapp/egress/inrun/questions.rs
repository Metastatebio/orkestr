//! Questions a running turn asks while it keeps working (`questions.py`,
//! `Worker.capture_questions`).
//!
//! A progress payload that starts with [`QUESTION_PREFIX`] is sent at once as
//! its own assistant-question post, whatever the progress settings say, and
//! is never withdrawn. Progress that merely repeats a question already asked
//! is dropped.

use super::super::adapter_exports;
use super::super::identity::{uuid5, POST};
use super::ledger::{self, RecordKind};
use super::pytext::{casefold, collapse, int, len, strip_chars};
use super::run::{canonical_uuid, provider_identity, JournalEvent, PayloadRead};
use super::state::InputState;
use super::{Chat, Emit, InRunKind, PassError, Policy, PseudoParent, RunReads};
use crate::whatsapp::rendering::rewrite_local_paths;
use uuid::Uuid;

/// `questions.QUESTION_PREFIX`.
pub const QUESTION_PREFIX: &str = "\u{2753} Question while I keep working:\n\n";
/// `questions.QUESTION_LABEL`.
pub const QUESTION_LABEL: &str = "Question";
/// `questions.QUESTION_SCAN_LIMIT`.
pub const QUESTION_SCAN_LIMIT: usize = 1024;
/// `questions.QUESTION_TEXT_LIMIT`.
pub const QUESTION_TEXT_LIMIT: usize = 16;
/// `questions.QUESTION_TEXT_CHARS`.
pub const QUESTION_TEXT_CHARS: usize = 2000;
/// `questions.REPEAT_SLACK_CHARS`.
pub const REPEAT_SLACK_CHARS: usize = 16;

/// `questions._normal`.
pub fn normal(text: &str) -> String {
    casefold(&collapse(&text.replace(QUESTION_PREFIX, " ")))
}

/// `questions.repeats_question`: the progress text is essentially a question
/// this input already asked.
pub fn repeats_question(texts: &[String], text: &str) -> bool {
    let normalized = normal(text);
    let progress = strip_chars(&normalized, " :.-");
    texts.iter().any(|question| {
        let question = strip_chars(question, " :.-");
        !question.is_empty()
            && progress.contains(question)
            && len(progress) - len(question) <= REPEAT_SLACK_CHARS
    })
}

/// The bare question of a marked text, or `None` for any other text.
fn question_body(text: Option<&str>) -> Option<&str> {
    let rest = text?.strip_prefix(QUESTION_PREFIX)?;
    let body = super::super::text::py_strip(rest);
    (!body.is_empty()).then_some(body)
}

/// `questions.export_question`: `Ok(true)` when `text` is a question (newly
/// exported or already known), `Ok(false)` for any other text.
#[allow(clippy::too_many_arguments)]
pub fn export_question(
    policy: Policy,
    input: &mut InputState,
    reads: &dyn RunReads,
    chat: &mut Chat,
    payload_id: &str,
    text: Option<&str>,
    run_id: Option<&str>,
    now: f64,
) -> Result<bool, PassError> {
    let Some(body) = question_body(text) else {
        return Ok(false);
    };
    let questions = &mut input.questions;
    if questions.payloads.len() >= QUESTION_SCAN_LIMIT {
        if !questions.payload_cap_logged {
            questions.payload_cap_logged = true;
            chat.alert("question_payload_cap");
        }
        return Ok(true);
    }
    if questions.payloads.iter().any(|seen| seen == payload_id) {
        return Ok(true);
    }
    // `uuid.UUID(payload_id)`: a payload ID that is no UUID stops the pass.
    Uuid::parse_str(payload_id).map_err(|_| PassError::Read)?;
    if !ledger::question_exported(&chat.records, payload_id) {
        let status = run_id.and_then(|run| reads.status(run));
        let mut identity = provider_identity(run_id, status.as_ref());
        identity.source_input_id = canonical_uuid(&input.id).then(|| input.id.clone());
        // `Ledger.enqueue_post` rewrites paths in a shared chat, then the
        // export scrub runs.
        let body = if policy.scrub_paths {
            rewrite_local_paths(body, true).unwrap_or_else(|| body.to_owned())
        } else {
            body.to_owned()
        };
        let remote = uuid5(POST, &format!("post:{payload_id}"));
        let emit = Emit {
            kind: InRunKind::RunQuestion,
            export_id: uuid5(POST, &format!("reply:{payload_id}")),
            source_key: format!("final:{remote}"),
            input: remote.to_string(),
            reports_on: None,
            parent: Some(PseudoParent {
                label: QUESTION_LABEL.to_owned(),
                timer_source_id: adapter_exports::source::POST,
                due_ms: int(now * 1000.0),
                post_author: Some("assistant_question"),
            }),
            progress: false,
            phase: "final_answer",
            source: "rust-v2-pilot",
            text: adapter_exports::scrub(&body, policy.audience()),
            identity,
            created_at: now,
        };
        chat.emit(
            emit,
            RecordKind::Question {
                payload: payload_id.to_owned(),
            },
        );
    }
    let questions = &mut input.questions;
    questions.payloads.push(payload_id.to_owned());
    if questions.texts.len() < QUESTION_TEXT_LIMIT {
        let normalized = normal(body);
        questions
            .texts
            .push(normalized.chars().take(QUESTION_TEXT_CHARS).collect());
    }
    Ok(true)
}

/// `Worker.capture_questions`: export each question observation of the
/// input's runs `ids` in `events` at once.
pub fn capture_questions(
    policy: Policy,
    input: &mut InputState,
    reads: &dyn RunReads,
    chat: &mut Chat,
    events: &[JournalEvent],
    ids: &[String],
    now: f64,
) -> Result<(), PassError> {
    if input.questions.scanned.len() >= QUESTION_SCAN_LIMIT && !input.questions.scan_cap_logged {
        input.questions.scan_cap_logged = true;
        chat.alert("question_scan_cap");
    }
    for event in events {
        let Some(payload_id) = event.observation_payload_id.as_deref() else {
            continue;
        };
        let run = event.run_id.as_deref();
        if event.kind.as_deref() != Some("provider_observed")
            || event.schema_version != Some(8.0)
            || event.observation_kind.as_deref() != Some("progress_ref")
            || !run.is_some_and(|run| ids.iter().any(|id| id == run))
            || input
                .questions
                .scanned
                .iter()
                .any(|seen| seen == payload_id)
            || input.questions.scanned.len() >= QUESTION_SCAN_LIMIT
        {
            continue;
        }
        let value = match reads.payload(payload_id) {
            PayloadRead::Found(value) => Some(value),
            PayloadRead::Removed => None,
            PayloadRead::Failed => return Err(PassError::Read),
        };
        let text = value
            .as_ref()
            .filter(|value| value.payload_id.as_deref() == Some(payload_id))
            .and_then(|value| value.text.clone());
        if value
            .as_ref()
            .is_some_and(|value| value.run_id.as_deref() != run)
        {
            // The adapter refuses before its scan mark is stored.
            return Err(PassError::Refused("progress_payload_mismatch"));
        }
        input.questions.scanned.push(payload_id.to_owned());
        export_question(
            policy,
            input,
            reads,
            chat,
            payload_id,
            text.as_deref(),
            run,
            now,
        )?;
    }
    Ok(())
}
