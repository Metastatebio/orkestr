//! Refusal and continuation notices of a Core-owned binding.
//!
//! The slice follows each WhatsApp input Core admitted for the binding and
//! runs the decisions of [`crate::whatsapp::egress::recovery`] on the
//! serial head every pass: wait, retry, continue in a new turn, close with
//! one notice, or settle silently. Notices become queue actions (route path,
//! compact footer). Input retirements run in process through [`Effects`]
//! only while Core sends for the binding; a re-admission or continuation is
//! returned as a [`CoreAction::Readmit`] with its full request in
//! [`State::admissions`], and the caller reports Core's receipt back with
//! [`State::admitted`]. Attempt lineage and recovery clocks come from
//! durable Core evidence. Alert cooldowns and model reservations are cached.

mod bridge;
pub mod effects;
pub(super) mod local;
pub(in crate::whatsapp::egress) mod restore;

use super::{Action, CoreAction, CoreView, EgressLedger, ObserverError, Pass};
use crate::whatsapp::egress::identity::{uuid5, CORE_FINAL, NOTICE};
use crate::whatsapp::egress::kinds;
use crate::whatsapp::egress::notices::{self, Lang};
use crate::whatsapp::egress::producer::Output;
use crate::whatsapp::egress::recovery::export::{Notice, NoticeExport, Refuse};
use crate::whatsapp::egress::recovery::observe::{Observation, Outcome};
use crate::whatsapp::egress::recovery::{self, InputState};
use crate::whatsapp::egress::relay::{self, ChunkInput, Delivery, Entry};
pub use effects::{Effects, StoreEffects};
use orkestr_v2_contracts::{InputAuthor, MessageId};
use orkestr_v2_store_sqlite::whatsapp_egress::EXPIRED_RETIREMENT;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

/// Inputs one pass lists.
const INPUTS_PAGE: u16 = 50;
/// Journal pages one observation reads (`worker.OBSERVE_PAGES`).
const OBSERVE_PAGES: usize = 20;
/// How long a message waits for a turn that nothing but Core holds up before
/// its chat is told, once.
const DELAY_NOTICE_MS: i64 = 5 * 60_000;
/// Completed rows kept for steered and grouped lookups.
const KEPT_COMPLETED: usize = 64;

/// A re-admission or continuation the caller submits as an owner message
/// (`intake.admit`: `POST /messages`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Admission {
    /// The Core message of the input's first attempt (the row identity).
    pub input: String,
    pub text: String,
    pub author: Option<InputAuthor>,
    /// The retired earlier attempt (`retry_of`).
    pub retry_of: Option<String>,
    /// `expected_provider_generation` of a continuation.
    pub expected_provider_generation: Option<i64>,
    /// `continuation_source_run_id` of a deadline, release or server continuation.
    pub continuation_source_run_id: Option<String>,
}

/// The slice's rebuildable state for one binding.
#[derive(Clone, Debug, Default)]
pub struct State {
    /// Followed inputs in Core sequence order.
    pub rows: Vec<InputState>,
    /// The last listed input sequence.
    pub after_sequence: i64,
    /// The last listing reached the newest input.
    pub listed: bool,
    pub local_after: i64,
    pub local_inputs: BTreeMap<String, orkestr_v2_store_sqlite::whatsapp_egress::LocalInput>,
    /// The chat language memory (`notices.remember`).
    pub recent: Vec<Lang>,
    /// Model alert cooldowns by model.
    pub alerts: BTreeMap<String, f64>,
    /// Windows whose one model recovery is reserved.
    pub reserved: BTreeSet<String>,
    /// Admissions waiting for the caller.
    pub admissions: Vec<Admission>,
}

impl State {
    /// The inputs not closed yet, once every input was listed.
    pub(super) fn open_inputs(&self) -> Option<Vec<String>> {
        self.listed.then(|| {
            self.rows
                .iter()
                .filter(|row| row.phase != "completed")
                .map(|row| row.remote_id.clone())
                .collect()
        })
    }

    /// The caller admitted `input` again: Core's receipt and, when known,
    /// the window it was admitted to.
    pub fn admitted(
        &mut self,
        input: &str,
        message_id: &str,
        event_id: &str,
        sequence: i64,
        window_id: Option<&str>,
        now_ms: i64,
    ) {
        self.admissions.retain(|a| a.input != input);
        if let Some(row) = self.rows.iter_mut().find(|r| r.remote_id == input) {
            row.intake = Some(json!({
                "message_id": message_id, "event_id": event_id, "sequence": sequence,
            }));
            row.cursor = Some(sequence - 1);
            row.phase = "admitted".into();
            row.admitted_at = Some(now_ms as f64 / 1000.0);
            row.window = Some(match window_id {
                Some(id) => json!({"window_id": id}),
                None => json!({}),
            });
        }
    }
}

fn view_error(error: super::ViewError) -> recovery::CoreError {
    let code = if error.status == Some(409) {
        "window_reconciling".to_owned()
    } else if error.status.is_some() {
        "unexpected_status".to_owned()
    } else {
        error.code
    };
    recovery::CoreError {
        code,
        status: error.status,
    }
}

/// The oldest message that is not closed. One that joined a turn which still
/// works needs nothing until that turn has ended, and holds up no other.
async fn first_open<V: CoreView>(
    pass: &Pass<'_, V>,
    state: &State,
) -> Result<Option<usize>, ObserverError> {
    for (index, row) in state.rows.iter().enumerate() {
        if row.phase == "completed" {
            continue;
        }
        let evidence = pass.view.whatsapp_recovery(&row.remote_id).await?;
        if !evidence.is_some_and(|evidence| evidence.joined_live) {
            return Ok(Some(index));
        }
    }
    Ok(None)
}

/// A message behind `first` that needs a word of its own, whatever still
/// holds the first one: it was closed as expired by an earlier release of
/// Core, or it waits long and its chat was not told yet.
async fn waiting_behind<V: CoreView>(
    pass: &Pass<'_, V>,
    state: &State,
    first: usize,
) -> Result<Option<usize>, ObserverError> {
    for (index, row) in state.rows.iter().enumerate().skip(first + 1) {
        if row.phase == "completed" {
            continue;
        }
        let Some(evidence) = pass.view.whatsapp_recovery(&row.remote_id).await? else {
            continue;
        };
        if evidence.joined_live {
            continue;
        }
        let mut waiting = row.clone();
        restore::apply(&mut waiting, &evidence, pass.ledger);
        let Some(latest) = evidence.attempts.last() else {
            continue;
        };
        if waiting.phase == "waiting_for_window"
            && (latest.retirement.as_deref() == Some(EXPIRED_RETIREMENT)
                || delay_notice(pass, state, &waiting, &evidence)
                    .await?
                    .is_some())
        {
            return Ok(Some(index));
        }
    }
    Ok(None)
}

/// The one notice of a message that waits long for its turn. Core keeps the
/// message in line and answers it; nothing closes it.
async fn delay_notice<V: CoreView>(
    pass: &Pass<'_, V>,
    state: &State,
    row: &InputState,
    evidence: &orkestr_v2_store_sqlite::whatsapp_egress::RecoveryEvidence,
) -> Result<Option<Output>, ObserverError> {
    let since_ms = pass.now_ms - DELAY_NOTICE_MS;
    if !restore::waits_since(evidence, since_ms) {
        return Ok(None);
    }
    let lang = notices::language_for(row.text.as_deref(), row.origin.is_none(), &state.recent);
    let source_key = format!("delayed:{}", row.remote_id);
    let export = NoticeExport {
        export_id: uuid5(NOTICE, &source_key),
        input_id: row.remote_id.clone(),
        kind: "progress",
        source_key,
        message: json!({"text": notices::delayed_text(lang)}),
    };
    let rendered = match state.local_inputs.get(&export.input_id) {
        Some(input) => local::output(pass, input, &export, &state.recent).await?,
        None => output(pass, &export),
    };
    Ok(rendered.filter(|output| {
        !pass
            .ledger
            .contains(output.kind.id, &output.export_id.to_string())
    }))
}

/// One pass of the notice slice.
pub async fn step_with<V: CoreView, E: Effects>(
    pass: &Pass<'_, V>,
    state: &mut State,
    effects: &mut E,
) -> Result<Vec<Action>, ObserverError> {
    discover(pass, state).await?;
    local::discover(pass, state).await?;
    for row in state.rows.iter_mut().filter(|row| row.phase != "completed") {
        if final_export(pass.ledger, &row.remote_id)
            || (state.local_inputs.contains_key(&row.remote_id)
                && local::refusal_queued(pass.ledger, &row.remote_id))
        {
            row.phase = "completed".into();
        }
    }
    let Some(first) = first_open(pass, state).await? else {
        return Ok(Vec::new());
    };
    let index = waiting_behind(pass, state, first).await?.unwrap_or(first);
    if let Some(admission) = state
        .admissions
        .iter()
        .find(|a| a.input == state.rows[index].remote_id)
    {
        return Ok(vec![readmit_action(admission)]);
    }
    let mut head = state.rows[index].clone();
    let evidence = pass.view.whatsapp_recovery(&head.remote_id).await?;
    let mut expired = false;
    let mut unconfirmed = false;
    if let Some(evidence) = &evidence {
        let Some(latest) = evidence.attempts.last() else {
            return Err(ObserverError::Refused("recovery_without_attempts".into()));
        };
        restore::apply(&mut head, evidence, pass.ledger);
        if head.phase == "completed" {
            state.rows[index] = head;
            prune(state);
            return Ok(Vec::new());
        }
        if evidence.settling {
            state.rows[index] = head;
            return Ok(Vec::new());
        }
        unconfirmed = evidence.unconfirmed;
        if let Some(admission) = restore::unfinished_retry(&head, latest) {
            let action = readmit_action(&admission);
            state.admissions.push(admission);
            state.rows[index] = head;
            return Ok(vec![action]);
        }
        if head.phase == "waiting_for_window" {
            expired = latest.retirement.as_deref() == Some(EXPIRED_RETIREMENT);
            if !expired {
                let delayed = delay_notice(pass, state, &head, evidence).await?;
                state.rows[index] = head;
                return Ok(delayed.map(Action::queue).into_iter().collect());
            }
        }
    }
    let seen = if expired || unconfirmed {
        Observation {
            deep: None,
            ids: BTreeSet::new(),
            caught_up: true,
        }
    } else {
        let seen = observe(pass, &mut head).await?;
        if let Some(deep) = &seen.deep {
            let payload = deep["progress"]["payload_id"].as_str();
            if let Some(output) =
                payload.and_then(|payload| pass.ledger.progress_output(&head.remote_id, payload))
            {
                head.progress_report_wait_since = Some(restore::seconds(
                    head.deep_stop_seen_ms
                        .unwrap_or_default()
                        .max(output.created_ms),
                ));
            }
        }
        seen
    };
    if seen
        .deep
        .as_ref()
        .is_some_and(|status| status["phase"] == "completed")
    {
        head.phase = "completed".into();
        state.rows[index] = head;
        prune(state);
        return Ok(Vec::new());
    }
    let binding = recovery::Binding {
        conversation: pass.binding.conversation.to_string(),
        owner_only: pass.binding.policy.owner_only_verified && !pass.binding.policy.participants,
        scrub_paths: pass.binding.audience.scrub_paths,
        release_interruptions: effects.release_interruptions(),
        recent: state.recent.clone(),
    };
    let now = pass.now_ms as f64 / 1000.0;
    effects.recovery_source(&head.remote_id);
    let (outcome, exports) = {
        let mut core = bridge::Bridge::new(pass, state, effects);
        let mut recovery_pass = recovery::Pass::new(&mut core, &binding, now);
        let outcome = if expired {
            recovery_pass
                .refuse(&mut head, "input_expired", Refuse::default())
                .await;
            Outcome::Refused("input_expired".into())
        } else if unconfirmed {
            let how = Refuse {
                alert: true,
                notice: Some(Notice::template(notices::Template::SteerUnknown)),
                ..Refuse::default()
            };
            recovery_pass
                .refuse(&mut head, "steer_delivery_unknown", how)
                .await;
            Outcome::Refused("steer_delivery_unknown".into())
        } else {
            recovery_pass.drive(&mut head, &seen).await
        };
        (outcome, std::mem::take(&mut recovery_pass.exports))
    };
    // Recovery found it closable; the retirement itself commits with the notice.
    let closing =
        matches!(&outcome, Outcome::Refused(reason) if reason == notices::RELEASE_UNANSWERED)
            .then(|| head.intake_message().and_then(|id| id.parse().ok()))
            .flatten()
            .map(MessageId);
    let mut actions = Vec::new();
    for export in &exports {
        let rendered = match state.local_inputs.get(&export.input_id) {
            Some(input) => local::output(pass, input, export, &state.recent).await?,
            None => output(pass, export),
        };
        let Some(output) = rendered else {
            continue;
        };
        if !pass
            .ledger
            .contains(output.kind.id, &output.export_id.to_string())
        {
            actions.push(match (&closing, output.kind.id) {
                (Some(message), "refusal_notice") => Action::Close {
                    output,
                    message: message.clone(),
                },
                _ => Action::queue(output),
            });
        }
    }
    if head.phase == "queued" && head.intake.is_none() {
        let admission = admission(&head);
        actions.push(readmit_action(&admission));
        state.admissions.push(admission);
    }
    if let Outcome::Refused(reason) | Outcome::Upstream(reason) = &outcome {
        let kind = kinds::kind("refusal_notice").expect("registered notice kind");
        actions.push(Action::decide(kind, head.remote_id.clone(), reason.clone()));
    }
    state.rows[index] = head;
    prune(state);
    Ok(actions)
}

pub(in crate::whatsapp::egress) fn final_export(ledger: &EgressLedger, input: &str) -> bool {
    ledger.contains("reply_final", &uuid5(CORE_FINAL, input).to_string())
        || ledger.contains("refusal_notice", &uuid5(NOTICE, input).to_string())
}

/// New WhatsApp inputs Core admitted for the binding become rows.
async fn discover<V: CoreView>(pass: &Pass<'_, V>, state: &mut State) -> Result<(), ObserverError> {
    let after = state
        .after_sequence
        .max(pass.binding.policy.switched_sequence);
    let page = pass.view.whatsapp_inputs(after, INPUTS_PAGE).await?;
    let inputs = page["inputs"].as_array().cloned().unwrap_or_default();
    state.listed = inputs.len() < INPUTS_PAGE as usize;
    let current = pass.view.window().await.ok().flatten();
    for input in inputs {
        let (Some(message), Some(event), Some(sequence)) = (
            input["message_id"].as_str(),
            input["event_id"].as_str(),
            input["sequence"].as_i64(),
        ) else {
            continue;
        };
        if sequence <= pass.binding.policy.switched_sequence
            || state.rows.iter().any(|r| r.remote_id == message)
        {
            state.after_sequence = state.after_sequence.max(sequence);
            continue;
        }
        let evidence = pass.view.whatsapp_recovery(message).await?;
        let root = evidence
            .as_ref()
            .and_then(|evidence| evidence.attempts.first());
        let text = if let Some(root) = root {
            root.text.clone()
        } else {
            let snapshot = pass.view.snapshot(Some(sequence - 1), 1).await?;
            snapshot["messages"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|m| m["message_id"] == message)
                .and_then(|m| m["text"].as_str())
                .unwrap_or_default()
                .to_owned()
        };
        let role = input["author_role"].as_str().map(str::to_owned);
        if notices::chat_role(role.as_deref()) {
            notices::remember(&mut state.recent, &text);
        }
        let arrived = input["observed_at_ms"]
            .as_i64()
            .map_or(pass.now_ms as f64 / 1000.0, |ms| ms as f64 / 1000.0);
        let window = current
            .as_ref()
            .filter(|w| matches!(w["state"].as_str(), Some("opening" | "active")))
            .and_then(|w| w["window_id"].as_str())
            .map_or_else(|| json!({}), |id| json!({"window_id": id}));
        let mut row = InputState {
            remote_id: message.to_owned(),
            phase: "running".into(),
            text: Some(text.clone()),
            intake_text: Some(text),
            author: role.map(|role| json!({"role": role, "id": input["participant_id"]})),
            chat_id: Some(json!(pass.binding.scope.chat_id.as_str())),
            account_id: Some(json!(pass.binding.scope.account_id.as_str())),
            public_thread_id: Some(json!(pass.binding.scope.binding_id.as_str())),
            arrived_at: Some(arrived),
            queued_at: Some(arrived),
            intake: Some(json!({"message_id": message, "event_id": event, "sequence": sequence})),
            cursor: Some(sequence - 1),
            window: Some(window),
            ..InputState::default()
        };
        if let Some(evidence) = &evidence {
            restore::apply(&mut row, evidence, pass.ledger);
        }
        state.rows.push(row);
        state.after_sequence = state.after_sequence.max(sequence);
    }
    Ok(())
}

/// `Worker.observe` before its tail: read the journal from the input's
/// cursor, match its own runs and read its own Deep status.
async fn observe<V: CoreView>(
    pass: &Pass<'_, V>,
    row: &mut InputState,
) -> Result<Observation, ObserverError> {
    let mut ids: BTreeSet<String> = row
        .matched_runs
        .clone()
        .unwrap_or_default()
        .into_iter()
        .collect();
    let (Some(message), Some(event)) = (
        row.intake_message().map(str::to_owned),
        row.intake_event().map(str::to_owned),
    ) else {
        return Ok(Observation {
            deep: None,
            ids,
            caught_up: true,
        });
    };
    let mut cursor = row.cursor.unwrap_or(0);
    let mut caught_up = false;
    for _ in 0..OBSERVE_PAGES {
        let events = pass.view.events(cursor, 100).await?;
        if events.is_empty() {
            caught_up = true;
            break;
        }
        ids.extend(super::view::matching_run_ids(&events, &message, &event));
        cursor = events
            .iter()
            .filter_map(|e| e["sequence"].as_i64())
            .fold(cursor, i64::max);
    }
    row.cursor = Some(cursor);
    let mut deep = None;
    for run in &ids {
        if let Some(status) = pass.view.execution(run, false).await? {
            if status["run_id"] == run.as_str() {
                deep = Some(status);
                break;
            }
        }
    }
    Ok(Observation {
        deep,
        ids,
        caught_up,
    })
}

fn readmit_action(admission: &Admission) -> Action {
    Action::Core(CoreAction::Readmit {
        message_id: admission.input.clone(),
        text: admission.text.clone(),
    })
}

/// The request `intake.admit` sends for a re-queued input.
fn admission(row: &InputState) -> Admission {
    let guard = row.continuation_guard.as_ref();
    let model_retry =
        row.continued.as_ref().and_then(|c| c["cause"].as_str()) == Some("model_unavailable");
    Admission {
        input: row.remote_id.clone(),
        text: row.intake_text.clone().unwrap_or_default(),
        author: row
            .author
            .as_ref()
            .and_then(|author| match author["role"].as_str()? {
                "owner" => Some(InputAuthor::Owner),
                "member" => Some(InputAuthor::Member),
                _ => None,
            }),
        retry_of: row
            .readmitted
            .as_ref()
            .and_then(|r| r["previous"]["message_id"].as_str())
            .map(str::to_owned),
        expected_provider_generation: row
            .continued()
            .then(|| guard.and_then(|g| g["provider_generation"].as_i64()))
            .flatten(),
        continuation_source_run_id: (row.continued() && !model_retry)
            .then(|| {
                guard
                    .and_then(|g| g["source_run_id"].as_str())
                    .map(str::to_owned)
            })
            .flatten(),
    }
}

/// The relay's route path for one notice export: prefix, numbered parts and
/// the compact footer (quota and queue lines).
fn output<V>(pass: &Pass<'_, V>, export: &NoticeExport) -> Option<Output> {
    let (kind, delivery) = match export.kind {
        "final" => ("refusal_notice", Delivery::Final),
        _ => ("continuation_notice", Delivery::Progress),
    };
    let text = relay::trim_js(export.message["text"].as_str()?);
    if text.is_empty() {
        return None;
    }
    let settings = &pass.binding.relay;
    let footer = (settings.append_debug_footer && !settings.footer_suppressed)
        .then(|| pass.binding.footer.block(None));
    let entries = relay::chunks(&ChunkInput {
        text,
        delivery,
        reply_prefix: &settings.reply_prefix,
        limit: settings.limit,
        strip_footer: true,
        footer: footer.as_deref(),
        message_id: None,
    })
    .ok()?;
    let parts: Vec<String> = entries
        .into_iter()
        .filter_map(|entry| match entry {
            Entry::Text(text) => Some(text),
            Entry::Document { .. } => None,
        })
        .collect();
    (!parts.is_empty()).then(|| Output {
        kind: kinds::kind(kind).expect("registered notice kind"),
        export_id: export.export_id,
        parts,
        quote: None,
        document: None,
    })
}

/// Drop the oldest completed rows beyond [`KEPT_COMPLETED`].
fn prune(state: &mut State) {
    let completed = state.rows.iter().filter(|r| r.phase == "completed").count();
    let mut excess = completed.saturating_sub(KEPT_COMPLETED);
    state.rows.retain(|row| {
        if excess > 0 && row.phase == "completed" {
            excess -= 1;
            state.local_inputs.remove(&row.remote_id);
            return false;
        }
        true
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn row(changes: Value) -> InputState {
        let mut value = json!({"remote_id": "11111111-0000-4000-8000-000000000001",
                               "phase": "queued", "intake_text": "again"});
        for (key, change) in changes.as_object().unwrap() {
            value[key] = change.clone();
        }
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn admissions_carry_the_intake_fields() {
        let readmitted = row(json!({"readmitted": {"attempt": 1,
            "previous": {"message_id": "22222222-0000-4000-8000-000000000001"}}}));
        let retry = admission(&readmitted);
        assert_eq!(
            retry.retry_of.as_deref(),
            Some("22222222-0000-4000-8000-000000000001")
        );
        assert_eq!(retry.continuation_source_run_id, None);
        assert_eq!(retry.expected_provider_generation, None);
        let guard = json!({"provider": "codex", "provider_generation": 3, "source_run_id": "run"});
        let continued =
            row(json!({"continued": {"cause": "release"}, "continuation_guard": guard}));
        let release = admission(&continued);
        assert_eq!(release.continuation_source_run_id.as_deref(), Some("run"));
        assert_eq!(release.expected_provider_generation, Some(3));
        let model = row(json!({"continued": {"cause": "model_unavailable"},
            "continuation_guard": guard}));
        let switched = admission(&model);
        assert_eq!(switched.continuation_source_run_id, None);
        assert_eq!(switched.expected_provider_generation, Some(3));
        assert_eq!(switched.text, "again");
    }

    #[test]
    fn a_reported_admission_reopens_the_row() {
        let mut state = State {
            rows: vec![row(json!({}))],
            ..State::default()
        };
        state.admissions.push(admission(&state.rows[0]));
        let input = state.rows[0].remote_id.clone();
        state.admitted(&input, "m2", "e2", 41, Some("w2"), 1_800_000_000_000);
        assert!(state.admissions.is_empty());
        let row = &state.rows[0];
        assert_eq!(row.phase, "admitted");
        assert_eq!(row.cursor, Some(40));
        assert_eq!(row.intake_message(), Some("m2"));
        assert_eq!(row.own_window(), Some("w2"));
    }
}
