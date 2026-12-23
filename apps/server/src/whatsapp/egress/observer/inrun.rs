//! The in-run slice of a Core-owned binding: progress notes, `Update:`
//! lines, run questions, heartbeats and activity notices for the binding's
//! WhatsApp inputs.
//!
//! Each pass adopts the person inputs Core admitted after the switch point,
//! notes which of them already have a final (queued by the answer or notice
//! slices), runs the queued-input heartbeat check and observes the head
//! input: its journal events, its own run status and progress payloads,
//! through the rules in [`crate::whatsapp::egress::inrun`]. The outputs'
//! sender outcomes come from the [`EgressLedger`] on every pass; the rest of
//! the state is an in-memory cache. After a restart the cache is rebuilt
//! from Core's journal and the egress store, erring towards fewer lines (see
//! [`State::rebuild`]).

use super::super::adapter_exports::{ExportIdentity, Parent, PseudoExport};
use super::super::identity::{self, uuid5};
use super::super::inrun::ledger::{Ack, Outcome, Record, RecordKind};
use super::super::inrun::run::{JournalEvent, Payload, PayloadRead, RunStatus};
use super::super::inrun::state::InputState;
use super::super::inrun::{self, activity, pass as inrun_pass, Chat, Emit, Policy, RunReads};
use super::super::kinds;
use super::super::notices;
use super::super::producer::Output;
use super::super::relay::{self, ChunkInput, Delivery, Entry};
use super::super::sources::{RelaySettings, SourceError};
use super::view::{matching_run_ids, CoreView};
use super::{Action, BindingPolicy, Decision, EgressLedger, ObserverError, Pass};
use crate::whatsapp::rendering::{DebugFooter, FooterDelivery, ObservedAgent};
use serde_json::Value;
use std::collections::BTreeMap;

/// Inputs read per page (`whatsapp_inputs`) and journal events per pass.
const PAGE: u16 = 100;
/// Timer occurrences read per page (`worker.TIMER_PAGE`).
const TIMER_PAGE: u16 = 50;
/// Journal pages one pass reads for the head input (`worker.OBSERVE_PAGES`).
const OBSERVE_PAGES: usize = 20;

/// One adopted input and the source tuple its runs are matched by.
#[derive(Clone, Debug, Default)]
struct Tracked {
    state: InputState,
    message_id: String,
    event_id: String,
    sequence: i64,
    /// The final's effect once one was queued, and whether it settled.
    final_effect: Option<String>,
    settled: bool,
}

/// The slice's rebuildable state for one binding.
#[derive(Debug, Default)]
pub struct State {
    inputs: Vec<Tracked>,
    /// Conversation sequence through which person inputs were adopted.
    input_cursor: Option<i64>,
    /// Conversation sequence through which timer occurrences were adopted.
    timer_cursor: Option<i64>,
    chat: Chat,
    /// Effect of every output this slice made, by source key.
    effects: BTreeMap<String, String>,
    rebuilt: bool,
    /// A head input was observed since the slice started.
    headed: bool,
}

/// The binding settings the in-run rules read.
pub fn policy(binding: &BindingPolicy) -> Policy {
    Policy {
        progress_updates: binding.progress_updates,
        deep_heartbeat: binding.deep_heartbeat,
        deep_updates: binding.deep_updates_enabled(),
        scrub_paths: binding.scrubs_paths(),
    }
}

/// The Core reads one observation needs, read before the pure pass runs.
#[derive(Debug, Default)]
pub(super) struct Prefetched {
    statuses: BTreeMap<String, RunStatus>,
    payloads: BTreeMap<String, PayloadRead>,
    head: Option<i64>,
    busy: Option<RunStatus>,
}

impl Prefetched {
    pub(super) async fn read_payload<V: CoreView>(&mut self, view: &V, id: &str) {
        let payload = match view.payload(id).await {
            Ok(value) => PayloadRead::Found(Payload::from_json(&value)),
            Err(error) if matches!(error.status, Some(404 | 410)) => PayloadRead::Removed,
            Err(_) => PayloadRead::Failed,
        };
        self.payloads.insert(id.to_owned(), payload);
    }
}

impl RunReads for Prefetched {
    fn status(&self, run: &str) -> Option<RunStatus> {
        self.statuses.get(run).cloned()
    }

    fn payload(&self, id: &str) -> PayloadRead {
        self.payloads
            .get(id)
            .cloned()
            .unwrap_or(PayloadRead::Failed)
    }

    fn journal_head(&self) -> Option<i64> {
        self.head
    }

    fn busy_run(&self) -> Option<RunStatus> {
        self.busy.clone()
    }
}

/// The sender's outcome of an output, as the in-run rules read it: a
/// provider acceptance counts as delivered (the relay's own delivery
/// report), a refusal before any attempt as retired.
fn outcome(ledger: &EgressLedger, effect: &str) -> (Option<Outcome>, Option<Ack>) {
    let Some(output) = ledger.output(effect) else {
        return (None, None);
    };
    if output.withdrawn {
        return (Some(Outcome::Superseded), None);
    }
    if let Some(at) = output.accepted_ms.or(output.delivered_ms) {
        return (
            Some(Outcome::Delivered),
            Some(Ack {
                delivered_at: Some(at as f64 / 1000.0),
            }),
        );
    }
    if output.settled() {
        return (Some(Outcome::Failed), Some(Ack { delivered_at: None }));
    }
    (None, None)
}

fn final_effects(message_id: &str) -> [String; 2] {
    [
        format!(
            "whatsapp-egress:reply_final:{}",
            uuid5(identity::CORE_FINAL, message_id)
        ),
        format!(
            "whatsapp-egress:refusal_notice:{}",
            uuid5(identity::NOTICE, message_id)
        ),
    ]
}

impl State {
    /// After a restart: status lines from the egress store, so the chat's
    /// spacing and the one-unresolved-line rule hold; each adopted input
    /// counts every heartbeat made after it arrived as its own.
    fn rebuild(&mut self, ledger: &EgressLedger) {
        for kind in [
            "heartbeat",
            "heartbeat_waiting",
            "activity_running",
            "activity_missing",
        ] {
            for output in ledger.outputs_of(kind) {
                if self.effects.values().any(|effect| *effect == output.effect) {
                    continue;
                }
                let key = format!("rebuilt:{}", output.effect);
                self.effects.insert(key.clone(), output.effect.clone());
                self.chat.records.push(Record {
                    export_id: output.identity.clone(),
                    source_key: key,
                    input: output.identity.clone(),
                    reports_on: None,
                    kind: RecordKind::Status {
                        heartbeat: kind.starts_with("heartbeat"),
                        until: None,
                    },
                    text: None,
                    created_at: output.created_ms as f64 / 1000.0,
                    outcome: None,
                    ack: None,
                    settled: false,
                });
            }
        }
        self.chat
            .records
            .sort_by(|a, b| a.created_at.total_cmp(&b.created_at));
        self.rebuilt = true;
    }

    fn adopt(&mut self, input: &Value, timer: bool, text: Option<String>, ledger: &EgressLedger) {
        let field = |key: &str| input[key].as_str().map(str::to_owned);
        let (Some(message_id), Some(event_id), Some(sequence)) = (
            field("message_id"),
            field("event_id"),
            input["sequence"].as_i64(),
        ) else {
            return;
        };
        if self
            .inputs
            .iter()
            .any(|tracked| tracked.message_id == message_id)
        {
            return;
        }
        let role = if timer { None } else { field("author_role") };
        if notices::chat_role(role.as_deref()) {
            if let Some(text) = &text {
                notices::remember(&mut self.chat.recent, text);
            }
        }
        let arrived = input[if timer { "due_ms" } else { "observed_at_ms" }]
            .as_i64()
            .map(|ms| ms as f64 / 1000.0);
        let mut state = InputState {
            id: message_id.clone(),
            origin: timer.then(|| "timer".to_owned()),
            timer,
            role,
            text,
            arrived_at: arrived,
            phase: Some("queued".to_owned()),
            cursor: sequence,
            ..InputState::default()
        };
        // Heartbeats made after the input arrived (a restart lost their owner).
        let since = arrived.unwrap_or(f64::INFINITY);
        let earlier: Vec<f64> = ["heartbeat", "heartbeat_waiting"]
            .into_iter()
            .flat_map(|kind| ledger.outputs_of(kind).collect::<Vec<_>>())
            .map(|output| output.created_ms as f64 / 1000.0)
            .filter(|at| *at >= since)
            .collect();
        if !earlier.is_empty() {
            let activity = state.activity();
            activity.heartbeats = i64::try_from(earlier.len()).unwrap_or(i64::MAX);
            activity.heartbeat_at = earlier.iter().copied().reduce(f64::max);
        }
        // The binding serves its inputs in conversation order.
        let at = self
            .inputs
            .partition_point(|tracked| tracked.sequence < sequence);
        self.inputs.insert(
            at,
            Tracked {
                state,
                message_id,
                event_id,
                sequence,
                final_effect: None,
                settled: false,
            },
        );
    }

    /// Note finals other slices queued: the first sight retires the lines a
    /// final overtakes, a terminal outcome retires the input's unsent
    /// progress.
    fn note_finals(&mut self, ledger: &EgressLedger, now: f64) {
        let chat = &mut self.chat;
        for tracked in &mut self.inputs {
            if tracked.final_effect.is_none() {
                let found = if tracked.state.timer {
                    // A timer's answer is ready once its run proposed it.
                    tracked
                        .state
                        .final_ready_at
                        .map(|_| format!("final-ready:{}", tracked.message_id))
                } else {
                    final_effects(&tracked.state.id)
                        .into_iter()
                        .find(|effect| ledger.complete(effect))
                };
                let Some(effect) = found else {
                    continue;
                };
                let id = tracked.state.id.clone();
                let (reported, ack) = outcome(ledger, &effect);
                chat.records.push(Record {
                    export_id: effect.clone(),
                    source_key: format!("final:{id}"),
                    input: id.clone(),
                    reports_on: None,
                    kind: if tracked.state.timer {
                        RecordKind::OtherFinal
                    } else {
                        RecordKind::ChatFinal
                    },
                    text: None,
                    created_at: now,
                    outcome: reported,
                    ack,
                    settled: false,
                });
                self.effects.insert(format!("final:{id}"), effect.clone());
                tracked.final_effect = Some(effect);
                tracked.state.phase = Some("completed".to_owned());
                inrun_pass::final_exported(&tracked.state, chat);
            }
            let Some(effect) = tracked.final_effect.as_deref() else {
                continue;
            };
            let (reported, _) = outcome(ledger, effect);
            if !tracked.settled && reported.is_some_and(Outcome::terminal) {
                tracked.settled = true;
                inrun_pass::final_settled(&tracked.state.id, chat);
            }
        }
    }

    fn refresh(&mut self, ledger: &EgressLedger) {
        for record in &mut self.chat.records {
            let Some(effect) = self.effects.get(&record.source_key) else {
                continue;
            };
            let (outcome, ack) = outcome(ledger, effect);
            if outcome.is_some() || ledger.output(effect).is_some() {
                record.outcome = outcome.or(record.outcome);
                record.ack = ack.or(record.ack);
            }
        }
    }
}

async fn read_inputs<V: CoreView>(
    view: &V,
    ledger: &EgressLedger,
    switched: i64,
    state: &mut State,
) -> Result<(), ObserverError> {
    let mut cursor = *state.input_cursor.get_or_insert(switched);
    loop {
        let page = view.whatsapp_inputs(cursor, PAGE).await?;
        let inputs = page["inputs"].as_array().cloned().unwrap_or_default();
        for input in &inputs {
            let sequence = input["sequence"].as_i64().unwrap_or(cursor);
            // The input's own text decides its notices' language.
            let text = match view.snapshot(Some(sequence - 1), 1).await {
                Ok(snapshot) => snapshot["messages"]
                    .as_array()
                    .and_then(|messages| {
                        messages
                            .iter()
                            .find(|message| message["message_id"] == input["message_id"])
                    })
                    .and_then(|message| message["text"].as_str().map(str::to_owned)),
                Err(_) => None,
            };
            state.adopt(input, false, text, ledger);
            cursor = cursor.max(sequence);
        }
        state.input_cursor = Some(cursor);
        if inputs.len() < usize::from(PAGE) {
            return Ok(());
        }
    }
}

async fn read_timers<V: CoreView>(
    view: &V,
    ledger: &EgressLedger,
    switched: i64,
    state: &mut State,
) -> Result<(), ObserverError> {
    let mut cursor = *state.timer_cursor.get_or_insert(switched);
    loop {
        let page = view.timer_inputs(cursor, TIMER_PAGE, false).await?;
        let inputs = page["inputs"].as_array().cloned().unwrap_or_default();
        for input in &inputs {
            state.adopt(input, true, None, ledger);
            cursor = cursor.max(input["sequence"].as_i64().unwrap_or(cursor));
        }
        state.timer_cursor = Some(cursor);
        if inputs.len() < usize::from(TIMER_PAGE) {
            return Ok(());
        }
    }
}

impl Tracked {
    async fn follow_current_attempt<V: CoreView>(&mut self, view: &V) -> Result<(), ObserverError> {
        if self.state.timer {
            return Ok(());
        }
        let Some(evidence) = view.whatsapp_recovery(&self.state.id).await? else {
            return Ok(());
        };
        let Some(attempt) = evidence.attempts.last() else {
            return Ok(());
        };
        if self.message_id != attempt.message_id {
            self.message_id.clone_from(&attempt.message_id);
            self.event_id.clone_from(&attempt.event_id);
            self.state = InputState {
                id: self.state.id.clone(),
                role: self.state.role.clone(),
                text: Some(attempt.text.clone()),
                arrived_at: self.state.arrived_at,
                admitted_at: Some(attempt.admitted_ms as f64 / 1000.0),
                phase: Some("running".to_owned()),
                cursor: attempt.sequence - 1,
                ..InputState::default()
            };
        }
        Ok(())
    }
}

/// Read everything one observation of `input` needs: its new journal events,
/// the run IDs they prove, the run statuses, the payloads the rules may read
/// and, when no own run is running, the journal head.
async fn prefetch<V: CoreView>(
    view: &V,
    tracked: &Tracked,
) -> Result<(Vec<JournalEvent>, Vec<String>, Prefetched), ObserverError> {
    let mut raw = Vec::new();
    let mut cursor = tracked.state.cursor;
    for _ in 0..OBSERVE_PAGES {
        let page = view.events(cursor, PAGE).await?;
        let full = page.len() == usize::from(PAGE);
        cursor = page
            .iter()
            .filter_map(|event| event["sequence"].as_i64())
            .fold(cursor, i64::max);
        raw.extend(page);
        if !full {
            break;
        }
    }
    let new_runs = matching_run_ids(&raw, &tracked.message_id, &tracked.event_id);
    let events: Vec<JournalEvent> = raw.iter().filter_map(JournalEvent::from_json).collect();
    let mut ids: Vec<String> = tracked.state.matched_runs.clone();
    ids.extend(new_runs.iter().cloned());
    ids.sort();
    ids.dedup();
    let mut reads = Prefetched::default();
    let mut deep = None;
    for run in &ids {
        if let Some(value) = view.execution(run, false).await? {
            let status = RunStatus::from_json(&value);
            if status.run_id.as_deref() == Some(run.as_str()) {
                reads.statuses.insert(run.clone(), status.clone());
                deep.get_or_insert(status);
            }
        }
    }
    let mut payloads: Vec<String> = deep
        .iter()
        .filter_map(|deep| deep.payload_id.clone())
        .collect();
    let deep_run = deep.as_ref().and_then(|deep| deep.run_id.clone());
    payloads.extend(
        events
            .iter()
            .filter(|event| event.run_id.is_some() && event.run_id == deep_run)
            .filter_map(|event| event.observation_payload_id.clone()),
    );
    for id in payloads {
        if reads.payloads.contains_key(&id) {
            continue;
        }
        reads.read_payload(view, &id).await;
    }
    if !deep.as_ref().is_some_and(|deep| deep.phase_is("running")) {
        reads.head = view
            .snapshot(None, 1)
            .await
            .ok()
            .and_then(|snapshot| snapshot["last_sequence"].as_i64());
        reads.busy = view
            .current_execution()
            .await
            .ok()
            .flatten()
            .map(|value| RunStatus::from_json(&value))
            .filter(|run| run.phase_is("starting") || run.phase_is("running"));
    }
    Ok((events, new_runs, reads))
}

/// The route path of a progress line: the relay's `progress` delivery as a
/// reply to the input, with the agent footer marked as an update.
pub fn route_progress(
    kind: &'static kinds::Kind,
    emit: &Emit,
    relay_settings: &RelaySettings,
    footer: &DebugFooter,
) -> Result<Option<Output>, SourceError> {
    let text = relay::trim_js(&emit.text);
    if text.is_empty() {
        return Ok(None);
    }
    let agent = ObservedAgent {
        provider: emit.identity.provider.as_deref(),
        model: emit.identity.model.as_deref(),
        effort: emit.identity.observed_reasoning_effort.as_deref(),
        coordinator: false,
        observed_on_post: false,
        post_label: None,
    };
    let footer = (relay_settings.append_debug_footer && !relay_settings.footer_suppressed)
        .then(|| footer.block(Some((agent, FooterDelivery::Update))));
    let entries = relay::chunks(&ChunkInput {
        text,
        delivery: Delivery::Progress,
        reply_prefix: &relay_settings.reply_prefix,
        limit: relay_settings.limit,
        strip_footer: true,
        footer: footer.as_deref(),
        message_id: None,
    })
    .map_err(|_| SourceError::Unsupported("group_footer_too_large"))?;
    let mut parts = Vec::with_capacity(entries.len());
    for entry in entries {
        match entry {
            Entry::Text(text) => parts.push(text),
            Entry::Document { .. } => return Err(SourceError::Unsupported("reply_long_document")),
        }
    }
    if parts.is_empty() {
        return Ok(None);
    }
    Ok(Some(Output {
        kind,
        export_id: emit.export_id,
        parts,
        quote: None,
        document: None,
    }))
}

/// The pseudo export of a line on its own parent, for the relay's timer path.
pub fn pseudo_export(emit: &Emit) -> Option<PseudoExport> {
    let parent = emit.parent.as_ref()?;
    Some(PseudoExport {
        id: emit.export_id,
        parent: Parent {
            remote_id: uuid::Uuid::parse_str(&emit.input).ok()?,
            label: parent.label.clone(),
            timer_source_id: parent.timer_source_id.to_owned(),
            post_author: parent.post_author.map(str::to_owned),
        },
        text: emit.text.clone(),
        notice: false,
        source: emit.source,
        identity: ExportIdentity {
            provider: emit.identity.provider.clone(),
            model: emit.identity.model.clone(),
            observed_reasoning_effort: emit.identity.observed_reasoning_effort.clone(),
            layer: emit.identity.layer.clone(),
            identity_source: emit.identity.identity_source.clone(),
        },
    })
}

/// What a pass decided, before the relay stage.
#[derive(Clone, Debug, PartialEq)]
pub enum Planned {
    Emit(Box<Emit>),
    /// Withdraw the unsent output with this effect ID.
    Withdraw(String),
    /// An operator alert or a stopped observation, about `subject`.
    Note {
        subject: String,
        reason: String,
    },
}

fn effect(emit: &Emit) -> String {
    format!("whatsapp-egress:{}:{}", emit.kind.kind_id(), emit.export_id)
}

/// The in-run decisions of one pass for the binding (no writes).
pub async fn plan<V: CoreView>(
    view: &V,
    ledger: &EgressLedger,
    binding: &BindingPolicy,
    state: &mut State,
    now_ms: i64,
) -> Result<Vec<Planned>, ObserverError> {
    let policy = policy(binding);
    let now = now_ms as f64 / 1000.0;
    if !state.rebuilt {
        state.rebuild(ledger);
    }
    state.refresh(ledger);
    read_inputs(view, ledger, binding.switched_sequence, state).await?;
    read_timers(view, ledger, binding.switched_sequence, state).await?;
    state.note_finals(ledger, now);
    if let Some(head) = state.inputs.iter_mut().find(|t| !t.state.completed()) {
        head.follow_current_attempt(view).await?;
    }
    let mut inputs: Vec<InputState> = state.inputs.iter().map(|t| t.state.clone()).collect();
    activity::waiting(policy, &mut inputs, &mut state.chat, now);
    for (tracked, input) in state.inputs.iter_mut().zip(inputs) {
        tracked.state = input;
    }
    let mut failure = None;
    if let Some(index) = state.inputs.iter().position(|t| !t.state.completed()) {
        let (events, new_runs, reads) = prefetch(view, &state.inputs[index]).await?;
        let tracked = &mut state.inputs[index];
        if tracked.state.phase.as_deref() != Some("running") {
            // The serial head is admitted when its turn comes; the first head
            // after a start may have run since it arrived.
            tracked.state.phase = Some("running".to_owned());
            let admitted = if state.headed {
                now
            } else {
                tracked.state.arrived_at.unwrap_or(now).min(now)
            };
            tracked.state.admitted_at.get_or_insert(admitted);
        }
        state.headed = true;
        if let Err(error) = inrun_pass::observe_input(
            policy,
            &mut tracked.state,
            &events,
            &new_runs,
            &reads,
            &mut state.chat,
            now,
        ) {
            failure = Some((tracked.message_id.clone(), error));
        }
    }
    let mut planned = Vec::new();
    for action in std::mem::take(&mut state.chat.actions) {
        match action {
            inrun::Action::Emit(emit) => {
                state.effects.insert(emit.source_key.clone(), effect(&emit));
                planned.push(Planned::Emit(emit));
            }
            inrun::Action::Withdraw(key) => {
                planned.extend(state.effects.get(&key).cloned().map(Planned::Withdraw));
            }
            inrun::Action::Alert(name) => planned.push(Planned::Note {
                subject: String::new(),
                reason: name.to_owned(),
            }),
        }
    }
    if let Some((subject, error)) = failure {
        planned.push(Planned::Note {
            subject,
            reason: match error {
                inrun::PassError::Refused(code) => code.to_owned(),
                inrun::PassError::Read => "read_failed".to_owned(),
            },
        });
    }
    Ok(planned)
}

/// One pass of the in-run slice: [`plan`], then the relay stage.
pub async fn step<V: CoreView>(
    pass: &Pass<'_, V>,
    state: &mut State,
) -> Result<Vec<Action>, ObserverError> {
    let planned = plan(
        pass.view,
        pass.ledger,
        &pass.binding.policy,
        state,
        pass.now_ms,
    )
    .await?;
    let mut actions = Vec::with_capacity(planned.len());
    for item in planned {
        match item {
            Planned::Emit(emit) => {
                let kind = kinds::kind(emit.kind.kind_id()).expect("registered in-run kind");
                let output = match pseudo_export(&emit) {
                    Some(export) => pass.binding.pseudo_timer_output(kind, &export)?,
                    None => route_progress(kind, &emit, &pass.binding.relay, &pass.binding.footer)?,
                };
                actions.push(match output {
                    Some(output) => Action::queue(output),
                    None => Action::decide(kind, emit.source_key, "silent"),
                });
            }
            Planned::Withdraw(effect) => actions.push(Action::Withdraw {
                effects: vec![effect],
                reason: "overtaken_by_final",
            }),
            Planned::Note { subject, reason } => actions.push(Action::Decide(Decision {
                kind: "inrun",
                subject,
                reason,
            })),
        }
    }
    Ok(actions)
}

#[cfg(test)]
mod tests {
    use super::super::super::inrun::InRunKind;
    use super::super::view::{GoalFooter, ViewError, ViewResult};
    use super::*;
    use orkestr_v2_store_sqlite::whatsapp_egress::EgressRecord;
    use serde_json::json;
    use std::sync::Mutex;

    const MESSAGE: &str = "6d1e0000-0000-4000-8000-000000000001";
    const EVENT: &str = "6d1e0000-0000-4000-8000-000000000002";
    const RUN: &str = "6d1e0000-0000-4000-8000-000000000003";
    const PAYLOAD: &str = "6d1e0000-0000-4000-8000-000000000004";
    const RETRY: &str = "6d1e0000-0000-4000-8000-000000000005";
    const RETRY_EVENT: &str = "6d1e0000-0000-4000-8000-000000000006";
    const RETRY_RUN: &str = "6d1e0000-0000-4000-8000-000000000007";
    const T0_MS: i64 = 1_800_000_000_000;

    /// Core as one owner input with one running Deep run.
    struct TestView {
        runs: Mutex<BTreeMap<String, Value>>,
        retry: std::sync::atomic::AtomicBool,
        /// Another task's run; the input then has none of its own.
        busy: Option<Value>,
    }

    impl TestView {
        fn new() -> Self {
            let status = json!({"run_id": RUN, "phase": "running", "progress": {"payload_id": PAYLOAD},
                "models": {"provider": "codex", "actual_model": "gpt-6.1-sol"}});
            Self {
                runs: Mutex::new(BTreeMap::from([(RUN.to_owned(), status)])),
                retry: false.into(),
                busy: None,
            }
        }
    }

    fn unused<T>() -> ViewResult<T> {
        Err(ViewError::unavailable("unused"))
    }

    impl CoreView for TestView {
        async fn execution(&self, run_id: &str, _fast: bool) -> ViewResult<Option<Value>> {
            Ok(self.runs.lock().unwrap().get(run_id).cloned())
        }
        async fn accepted_results(&self, _after: i64, _limit: u16) -> ViewResult<Value> {
            unused()
        }
        async fn payload(&self, payload_id: &str) -> ViewResult<Value> {
            if payload_id == PAYLOAD {
                Ok(json!({"run_id": RUN, "payload_id": PAYLOAD, "text": "Looking at the logs."}))
            } else {
                Err(ViewError::not_found())
            }
        }
        async fn current_execution(&self) -> ViewResult<Option<Value>> {
            Ok(self.busy.clone())
        }
        async fn events(&self, after: i64, _limit: u16) -> ViewResult<Vec<Value>> {
            if self.busy.is_some() {
                return Ok(Vec::new());
            }
            let event = json!({"sequence": 6, "schema_version": 8, "source_message_id": MESSAGE,
                "source_event_id": EVENT, "occurred_at": "2027-01-15T08:00:00Z",
                "payload_ref_or_safe_payload": {"kind": "provider_observed", "run_id": RUN}});
            let mut rows = if after < 6 { vec![event] } else { Vec::new() };
            if after < 9 && self.retry.load(std::sync::atomic::Ordering::Relaxed) {
                rows.push(json!({"sequence": 9, "schema_version": 8, "source_message_id": RETRY,
                    "source_event_id": RETRY_EVENT, "occurred_at": "2027-01-15T08:01:00Z",
                    "payload_ref_or_safe_payload": {"kind": "provider_observed", "run_id": RETRY_RUN}}));
            }
            Ok(rows)
        }
        async fn whatsapp_recovery(
            &self,
            input: &str,
        ) -> ViewResult<Option<orkestr_v2_store_sqlite::whatsapp_egress::RecoveryEvidence>>
        {
            use orkestr_v2_store_sqlite::whatsapp_egress::{RecoveryAttempt, RecoveryEvidence};
            assert_eq!(input, MESSAGE);
            if !self.retry.load(std::sync::atomic::Ordering::Relaxed) {
                return Ok(None);
            }
            Ok(Some(RecoveryEvidence {
                attempts: vec![RecoveryAttempt {
                    message_id: RETRY.into(),
                    event_id: RETRY_EVENT.into(),
                    sequence: 8,
                    request_key: "fixture-retry".into(),
                    text: "Retry the check".into(),
                    admitted_ms: T0_MS + 60_000,
                    inbox_state: "claimed".into(),
                    retirement: None,
                    retired_ms: None,
                    queue_state: None,
                    queued_ms: None,
                    hold_ms: None,
                    window_id: None,
                    window_state: None,
                    window_reconciled: false,
                    window_deadline_ms: None,
                    window_ended_ms: None,
                    retry_of: Some(MESSAGE.into()),
                    source_run_id: None,
                    source_provider: None,
                    provider_generation: None,
                }],
                runs: Vec::new(),
                waiting_behind: false,
                waited_until_ms: None,
            }))
        }
        async fn window(&self) -> ViewResult<Option<Value>> {
            unused()
        }
        async fn timer_inputs(&self, _after: i64, _limit: u16, _ledger: bool) -> ViewResult<Value> {
            Ok(json!({"inputs": []}))
        }
        async fn timer_outcome(&self, _claim: &str, _text: &str) -> ViewResult<Value> {
            unused()
        }
        async fn thread_ask_inputs(&self, _after: i64, _limit: u16) -> ViewResult<Value> {
            unused()
        }
        async fn snapshot(&self, after: Option<i64>, _limit: u16) -> ViewResult<Value> {
            let messages = if after == Some(4) {
                json!([{"message_id": MESSAGE, "sequence": 5, "text": "Please check the deploy."}])
            } else {
                json!([])
            };
            Ok(json!({"messages": messages, "last_sequence": 6}))
        }
        async fn render_reply(&self, _text: &str) -> ViewResult<Value> {
            unused()
        }
        async fn whatsapp_footer(&self, _text: &str) -> ViewResult<Value> {
            unused()
        }
        async fn goal_footer(&self) -> ViewResult<GoalFooter> {
            unused()
        }
        async fn whatsapp_inputs(&self, after: i64, _limit: u16) -> ViewResult<Value> {
            let input = json!({"message_id": MESSAGE, "event_id": EVENT, "sequence": 5,
                "author_role": "owner", "observed_at_ms": T0_MS});
            Ok(json!({"inputs": if after < 5 { vec![input] } else { Vec::new() }}))
        }
    }

    fn binding() -> BindingPolicy {
        let mut policy = BindingPolicy::new(
            RelaySettings {
                reply_prefix: "fixture:".into(),
                limit: 40_000,
                append_debug_footer: false,
                footer_suppressed: false,
            },
            0,
        );
        policy.progress_updates = true;
        policy.owner_only_verified = true;
        policy
    }

    fn record(effect: &str, sequence: i64, created_ms: i64, state: &str) -> EgressRecord {
        let (kind, identity) = orkestr_v2_store_sqlite::whatsapp_egress::parse_effect(effect)
            .map(|(k, i)| (Some(k.to_owned()), Some(i.to_owned())))
            .unwrap();
        EgressRecord {
            send_id: format!("send-{sequence}"),
            sequence,
            effect: effect.into(),
            kind,
            identity,
            source_namespace: "ns".into(),
            source_identity: "id".into(),
            part_index: 0,
            output_parts: None,
            state: state.into(),
            created_ms,
            updated_ms: created_ms,
            attempted: state != "queued",
            accepted_ms: (state == "sent").then_some(created_ms + 1000),
            delivered_ms: None,
        }
    }

    fn emitted(planned: &[Planned]) -> Vec<(InRunKind, String)> {
        planned
            .iter()
            .filter_map(|item| match item {
                Planned::Emit(emit) => Some((emit.kind, emit.text.clone())),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn a_running_input_gets_its_note_and_heartbeat_and_a_final_withdraws_it() {
        let view = TestView::new();
        let policy = binding();
        let mut state = State::default();
        let mut ledger = EgressLedger::default();
        let mut seen = Vec::new();
        let mut heartbeat = None;
        for second in (0..=200).step_by(15) {
            let planned = plan(&view, &ledger, &policy, &mut state, T0_MS + second * 1000)
                .await
                .unwrap();
            for item in &planned {
                if let Planned::Emit(emit) = item {
                    if emit.kind == InRunKind::Heartbeat {
                        heartbeat = Some(effect(emit));
                        // The note was delivered a second after it was queued.
                    }
                }
            }
            seen.extend(emitted(&planned).into_iter().map(|e| (second, e)));
        }
        assert_eq!(
            seen,
            vec![
                (
                    75,
                    (InRunKind::ProgressNote, "Looking at the logs.".to_owned())
                ),
                (
                    180,
                    (
                        InRunKind::Heartbeat,
                        "\u{1f9e0} Still working\u{2026} 3 min so far, the full answer follows."
                            .to_owned()
                    )
                ),
            ]
        );
        let heartbeat = heartbeat.unwrap();
        // The answer slice queues the final: the unsent heartbeat is withdrawn.
        let final_effect = format!(
            "whatsapp-egress:reply_final:{}",
            uuid5(identity::CORE_FINAL, MESSAGE)
        );
        ledger = EgressLedger::from_records([record(&final_effect, 1, T0_MS + 205_000, "queued")]);
        let planned = plan(&view, &ledger, &policy, &mut state, T0_MS + 210_000)
            .await
            .unwrap();
        assert_eq!(planned, vec![Planned::Withdraw(heartbeat)]);
        let planned = plan(&view, &ledger, &policy, &mut state, T0_MS + 600_000)
            .await
            .unwrap();
        assert!(planned.is_empty(), "{planned:?}");
    }

    #[tokio::test]
    async fn readmission_replaces_inrun_matching_in_a_live_and_restarted_pass() {
        let view = TestView::new();
        let ledger = EgressLedger::default();
        let policy = binding();
        let mut live = State::default();
        plan(&view, &ledger, &policy, &mut live, T0_MS)
            .await
            .unwrap();
        assert_eq!(live.inputs[0].state.matched_runs, [RUN]);
        view.runs.lock().unwrap().insert(
            RETRY_RUN.to_owned(),
            json!({
                "run_id": RETRY_RUN, "phase": "running", "models": {"provider": "codex"},
            }),
        );
        view.retry.store(true, std::sync::atomic::Ordering::Relaxed);
        for mut state in [live, State::default()] {
            plan(&view, &ledger, &policy, &mut state, T0_MS + 65_000)
                .await
                .unwrap();
            let input = &state.inputs[0];
            assert_eq!(input.state.id, MESSAGE);
            assert_eq!(input.message_id, RETRY);
            assert_eq!(input.event_id, RETRY_EVENT);
            assert_eq!(input.state.matched_runs, [RETRY_RUN]);
        }
    }

    /// The chat works on a task no input of this binding started.
    #[tokio::test]
    async fn a_message_behind_an_unlisted_run_gets_one_plain_line_and_no_alert() {
        let mut view = TestView::new();
        view.busy =
            Some(json!({"run_id": RETRY_RUN, "phase": "running", "progress": {}, "models": {}}));
        let (ledger, mut state) = (EgressLedger::default(), State::default());
        let mut lines = Vec::new();
        for step in 0..240 {
            let planned = plan(
                &view,
                &ledger,
                &binding(),
                &mut state,
                T0_MS + step * 30_000,
            )
            .await
            .unwrap();
            lines.extend(emitted(&planned));
            assert!(!format!("{planned:?}").contains("no_running_task"));
        }
        assert_eq!(
            lines,
            vec![(
                InRunKind::HeartbeatWaiting,
                "\u{1f9e0} Still working on the previous task. Your message comes right after it."
                    .to_owned()
            )]
        );
    }

    #[tokio::test]
    async fn a_rebuilt_slice_keeps_the_chat_spacing_of_stored_lines() {
        let view = TestView::new();
        let policy = binding();
        let mut state = State::default();
        // A heartbeat sent 100 s ago, before a restart.
        let stored = format!(
            "whatsapp-egress:heartbeat:{}",
            uuid5(identity::NOTICE, "reply:stored")
        );
        let ledger = EgressLedger::from_records([record(&stored, 1, T0_MS + 100_000, "sent")]);
        let mut kinds = Vec::new();
        for second in (180..=600).step_by(15) {
            let planned = plan(&view, &ledger, &policy, &mut state, T0_MS + second * 1000)
                .await
                .unwrap();
            kinds.extend(
                emitted(&planned)
                    .into_iter()
                    .map(|(kind, _)| (second, kind)),
            );
        }
        // The stored line counts as this input's first heartbeat: the next is
        // due five minutes after it, and only after the chat spacing.
        assert_eq!(
            kinds,
            vec![(195, InRunKind::ProgressNote), (405, InRunKind::Heartbeat)]
        );
    }

    #[test]
    fn route_progress_is_a_prefixed_update() {
        let emit = Emit {
            kind: InRunKind::ProgressNote,
            export_id: uuid::Uuid::nil(),
            source_key: "progress:x:y".into(),
            input: MESSAGE.into(),
            reports_on: None,
            parent: None,
            progress: true,
            phase: "commentary",
            source: "rust-v2-adapter",
            text: "  Looking at the logs.  ".into(),
            identity: Default::default(),
            created_at: 0.0,
        };
        let kind = kinds::kind("progress_note").unwrap();
        let output = route_progress(kind, &emit, &binding().relay, &DebugFooter::default())
            .unwrap()
            .unwrap();
        assert_eq!(output.parts.len(), 1);
        assert!(
            output.parts[0].ends_with("Looking at the logs."),
            "{:?}",
            output.parts
        );
        assert!(output.parts[0].starts_with("fixture"), "{:?}", output.parts);
        assert!(pseudo_export(&emit).is_none());
    }
}
