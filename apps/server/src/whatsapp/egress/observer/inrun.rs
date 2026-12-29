//! The in-run slice of a Core-owned binding: progress notes, `Update:`
//! lines, run questions, heartbeats and activity notices for the binding's
//! WhatsApp inputs.
//!
//! Each pass adopts the person inputs Core admitted after the switch point,
//! notes which of them already have a final (queued by the answer or notice
//! slices), passes over those nothing works on any more, tells a queued person
//! once that another task is in work and observes the head input: its journal
//! events, its own run status and progress payloads, through the rules in
//! [`crate::whatsapp::egress::inrun`]. The outputs'
//! sender outcomes come from the [`EgressLedger`] on every pass; the rest of
//! the state is an in-memory cache. After a restart the cache is rebuilt
//! from Core's journal and the egress store, erring towards fewer lines (see
//! [`State::rebuild`]).

use super::super::adapter_exports::{ExportIdentity, Parent, PseudoExport};
use super::super::identity::{self, uuid5};
use super::super::inrun::ledger::{Ack, Outcome, Record, RecordKind};
use super::super::inrun::run::{JournalEvent, Payload, PayloadRead, RunStatus};
use super::super::inrun::state::InputState;
use super::super::inrun::{
    self, activity, pass as inrun_pass, Chat, Emit, InRunKind, Policy, PseudoParent, RunReads,
};
use super::super::kinds;
use super::super::notices;
use super::super::producer::Output;
use super::super::recovery::DEEP_TERMINAL_PHASES;
use super::super::relay::{self, ChunkInput, Delivery, Entry};
use super::super::sources::{RelaySettings, SourceError};
use super::ledger::recall_progress;
use super::view::{matching_run_ids, CoreView};
use super::{Action, BindingPolicy, Decision, EgressLedger, ObserverError, Pass};
use crate::whatsapp::rendering::{DebugFooter, FooterDelivery, ObservedAgent};
use orkestr_v2_store_sqlite::whatsapp_egress::RunLeases;
use serde_json::Value;
use std::collections::BTreeMap;

/// Inputs read per page (`whatsapp_inputs`) and journal events per pass.
const PAGE: u16 = 100;
/// Timer occurrences read per page (`worker.TIMER_PAGE`).
const TIMER_PAGE: u16 = 50;
/// Journal pages one pass reads for the head input (`worker.OBSERVE_PAGES`).
const OBSERVE_PAGES: usize = 20;
/// Stored chat messages the chat's language is read from.
const LANGUAGE_MESSAGES: u16 = 16;
/// The age at which a person's dead input is forgotten: recovery's own limit.
/// It ends earlier with its final or refusal notice; until then a recovery,
/// which works on one input at a time, may take it on again.
const OVER_KEPT_S: f64 = super::super::recovery::MAX_AGE_S;
/// Decisions of this slice that the operator must see.
pub const OPERATOR_ALERTS: [&str; 2] = ["no_running_task", "run_match_lagging"];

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
    /// It was there when the slice started and Core has not called it open
    /// since.
    old: bool,
    /// How many messages its turn had taken in at the last look.
    joining: Option<usize>,
    /// The turn of another message or task that took it in while it worked.
    joined_run: Option<String>,
    /// That turn ended, and all it wrote was read.
    told_run: Option<String>,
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
    /// The chat's language was read from its stored messages.
    seeded: bool,
    /// The inputs from before the start were adopted.
    started: bool,
}

impl State {
    /// A person's or timer's input still waits for its answer.
    pub fn open(&self) -> bool {
        self.inputs.iter().any(|input| !input.state.completed())
    }
}

/// The binding settings the in-run rules read.
pub fn policy(binding: &BindingPolicy) -> Policy {
    Policy {
        progress_updates: binding.progress_updates,
        deep_heartbeat: binding.deep_heartbeat,
        deep_updates: binding.deep_updates_enabled(),
        scrub_paths: binding.scrubs_paths(),
        long_task_notes: true,
    }
}

/// The Core reads one observation needs, read before the pure pass runs.
#[derive(Debug, Default)]
pub(super) struct Prefetched {
    statuses: BTreeMap<String, RunStatus>,
    payloads: BTreeMap<String, PayloadRead>,
    head: Option<i64>,
    runs: RunLeases,
    /// The journal has events behind the pages read.
    behind: bool,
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

    fn chat_works(&self) -> bool {
        self.runs.alive
    }

    fn caught_up(&self) -> bool {
        !self.behind
    }

    fn chat_last_worked(&self) -> Option<f64> {
        self.runs.last_deadline_ms.map(|ms| ms as f64 / 1000.0)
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
        // The waiting line has its own rule ([`tell_waiting`]): it never holds
        // back the missing-run warning.
        for kind in ["heartbeat", "activity_running", "activity_missing"] {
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
        let earlier: Vec<f64> = ledger
            .outputs_of("heartbeat")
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
                old: !self.started,
                joining: None,
                joined_run: None,
                told_run: None,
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

    /// A turn of an input behind `index` works.
    async fn works_behind<V: CoreView>(
        &self,
        index: usize,
        view: &V,
    ) -> Result<bool, ObserverError> {
        if !view.runs().alive {
            return Ok(false);
        }
        for tracked in &self.inputs[index + 1..] {
            if !tracked.state.completed()
                && view
                    .answer_state(&tracked.message_id)
                    .await?
                    .is_some_and(|answer| answer.live)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Nothing is left to tell about the input at `index`. A person's final
    /// retires its lines when it is queued ([`Self::note_finals`]).
    fn finish(&mut self, index: usize) {
        let input = &mut self.inputs[index].state;
        input.phase = Some("completed".to_owned());
        if input.timer {
            inrun_pass::final_exported(input, &mut self.chat);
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

/// What Core says about an unfinished input, before its journal is read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Standing {
    /// A turn of it works, Core takes a cut one on again, or Core cannot say.
    Open,
    /// It waits for its turn.
    Waiting,
    /// Its answer was accepted; what its journal still holds is told once.
    Answered,
    /// Nothing works on it. It may be taken on again.
    Over,
    /// Nothing is left to tell about it.
    Finished,
}

impl Tracked {
    /// A turn that was cancelled, or never started, gets no final this slice
    /// would see. Without Core's word the inputs behind it would never report.
    async fn standing<V: CoreView>(
        &mut self,
        view: &V,
        now: f64,
    ) -> Result<Standing, ObserverError> {
        self.follow_current_attempt(view).await?;
        let Some(answer) = view.answer_state(&self.message_id).await? else {
            return Ok(Standing::Open);
        };
        if answer.waiting || answer.live || answer.cut {
            self.old = false;
            return Ok(if answer.live || answer.cut {
                Standing::Open
            } else {
                Standing::Waiting
            });
        }
        if answer.accepted {
            // After a restart every earlier input is adopted again: their
            // journals tell nothing new and take a pass each.
            return Ok(if self.old {
                Standing::Finished
            } else {
                Standing::Answered
            });
        }
        // Core takes a timer's turn on again under `cut` only.
        let arrived = self.state.arrived_at.unwrap_or(f64::NEG_INFINITY);
        Ok(if self.state.timer || now - arrived >= OVER_KEPT_S {
            Standing::Finished
        } else {
            Standing::Over
        })
    }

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
        self.joined_run.clone_from(&evidence.joined_run);
        let joining = evidence.joining.len();
        if self.joining.is_some_and(|known| known < joining)
            && self.message_id == attempt.message_id
            && !self.state.matched_runs.is_empty()
        {
            self.state.added = Some(inrun::state::Added::Noticed);
        }
        self.joining = Some(joining);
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

/// The answer to a message that joined a turn goes out while that turn works,
/// whatever started it: this slice may not know that turn, and its end may be
/// silent. A text the turn's own input reported as well is sent once.
async fn joined_texts<V: CoreView>(
    view: &V,
    policy: Policy,
    tracked: &mut Tracked,
    run: &str,
    chat: &mut inrun::Chat,
    now: f64,
) -> Result<Result<(), inrun::PassError>, ObserverError> {
    // Read first: what the turn wrote before it ended is then in the journal.
    let ended = view.execution(run, false).await?.is_none_or(|status| {
        RunStatus::from_json(&status).phase.is_some_and(|phase| {
            phase == "completed" || DEEP_TERMINAL_PHASES.contains(&phase.as_str())
        })
    });
    let mut reads = Prefetched::default();
    let mut events = Vec::new();
    let mut cursor = tracked.state.cursor;
    let mut behind = true;
    for _ in 0..OBSERVE_PAGES {
        let page = view.events(cursor, PAGE).await?;
        behind = page.len() == usize::from(PAGE);
        events.extend(page.iter().filter_map(JournalEvent::from_json));
        cursor = events.iter().map(|e| e.sequence).fold(cursor, i64::max);
        if !behind {
            break;
        }
    }
    events.retain(|event| event.run_id.as_deref() == Some(run));
    for event in &events {
        if let Some(id) = &event.observation_payload_id {
            reads.read_payload(view, id).await;
        }
    }
    let runs = [run.to_owned()];
    let told = inrun::questions::capture_questions(
        policy,
        &mut tracked.state,
        &reads,
        chat,
        &events,
        &runs,
        now,
    );
    if told.is_ok() {
        tracked.state.cursor = cursor;
        tracked.told_run = (ended && !behind).then(|| run.to_owned());
    }
    Ok(told)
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
    let mut behind = true;
    for _ in 0..OBSERVE_PAGES {
        let page = view.events(cursor, PAGE).await?;
        let full = page.len() == usize::from(PAGE);
        cursor = page
            .iter()
            .filter_map(|event| event["sequence"].as_i64())
            .fold(cursor, i64::max);
        raw.extend(page);
        if !full {
            behind = false;
            break;
        }
    }
    let new_runs = matching_run_ids(&raw, &tracked.message_id, &tracked.event_id);
    let events: Vec<JournalEvent> = raw.iter().filter_map(JournalEvent::from_json).collect();
    let mut ids: Vec<String> = tracked.state.matched_runs.clone();
    ids.extend(new_runs.iter().cloned());
    ids.sort();
    ids.dedup();
    let mut reads = Prefetched {
        runs: view.runs(),
        behind,
        ..Prefetched::default()
    };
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
        deep_run: emit.identity.identity_source.as_deref() == Some("run")
            && emit.identity.layer.as_deref() == Some("deep"),
        ..ObservedAgent::default()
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
    state.started = true;
    state.note_finals(ledger, now);
    if !state.seeded && state.open() {
        seed_language(view, state).await;
    }
    let mut failure = None;
    let mut replaced = Vec::new();
    // Before the head input, which ends the pass while it works.
    for tracked in &mut state.inputs {
        if tracked.state.completed()
            || tracked.state.timer
            || !tracked.state.matched_runs.is_empty()
        {
            continue;
        }
        tracked.follow_current_attempt(view).await?;
        let Some(run) = tracked.joined_run.clone() else {
            continue;
        };
        if tracked.told_run.as_ref() == Some(&run) {
            continue;
        }
        if let Err(error) = joined_texts(view, policy, tracked, &run, &mut state.chat, now).await? {
            failure = Some((tracked.message_id.clone(), error));
        }
    }
    for index in 0..state.inputs.len() {
        if state.inputs[index].state.completed() {
            continue;
        }
        let standing = state.inputs[index].standing(view, now).await?;
        match standing {
            Standing::Over => continue,
            Standing::Finished => {
                state.finish(index);
                continue;
            }
            // A person's message can run before an older timer occurrence.
            Standing::Waiting if state.works_behind(index, view).await? => continue,
            Standing::Open | Standing::Waiting | Standing::Answered => {}
        }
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
        let input = tracked.state.id.clone();
        let own = |run: &str| {
            let mut known = tracked.state.matched_runs.iter().chain(&new_runs);
            known.any(|id| id == run)
        };
        let sent: Vec<String> = events
            .iter()
            .filter(|event| event.run_id.as_deref().is_some_and(own))
            .filter_map(|event| event.observation_payload_id.clone())
            .collect();
        replaced = recall_progress(
            &mut tracked.state.progress_seen,
            &mut tracked.state.progress_at,
            sent,
            |payload| ledger.progress_output(&input, payload),
        );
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
            break;
        }
        // Its run is over and accepted. The final's own row says so as well,
        // unless the answer was silent; this slice has nothing left to tell
        // either way, and the next input's progress must not wait.
        let accepted = reads.statuses.values().any(|run| run.phase_is("completed"));
        let answered = standing == Standing::Answered;
        if reads.behind || !(answered || accepted && !tracked.state.timer) {
            break;
        }
        state.finish(index);
    }
    let mut planned = Vec::new();
    let runs = view.runs();
    let unmatched = |t: &Tracked| !t.state.completed() && t.state.matched_runs.is_empty();
    // The sender's own check: a message that is steered, or whose run this
    // slice has not seen yet, does not wait.
    let queued = if runs.alive && state.inputs.iter().any(unmatched) {
        view.queued_inputs().await?
    } else {
        None
    };
    waiting_lines(
        policy,
        runs,
        queued.as_deref(),
        ledger,
        state,
        now,
        &mut planned,
    );
    for action in std::mem::take(&mut state.chat.actions) {
        match action {
            inrun::Action::Emit(emit) => {
                state.effects.insert(emit.source_key.clone(), effect(&emit));
                let progress = emit.kind == InRunKind::ProgressNote;
                planned.push(Planned::Emit(emit));
                if progress {
                    // Only the newest note goes out after an outage.
                    planned.extend(replaced.drain(..).map(Planned::Withdraw));
                }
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

/// The chat's language from its latest stored messages, ahead of what this
/// state saw: it must hold for the first input after the switch or a restart.
/// A failed read is tried again at the next pass.
async fn seed_language<V: CoreView>(view: &V, state: &mut State) {
    let Ok(texts) = view.recent_chat_texts(LANGUAGE_MESSAGES).await else {
        return;
    };
    let mut recent = Vec::new();
    for text in texts {
        notices::remember(&mut recent, notices::own_words(&text));
    }
    if !recent.is_empty() {
        state.chat.recent = recent;
    }
    state.seeded = true;
}

/// How often the waiting line of one message is written again after it was
/// withdrawn unsent.
const WAITING_LINES: usize = 4;

/// The `attempt`-th waiting line of `input`. Its send row is the memory that
/// the person was told: it is keyed by the original message, so it holds
/// across restarts and re-admissions.
pub fn waiting_line_id(input: &str, attempt: usize) -> uuid::Uuid {
    let again = if attempt == 0 {
        String::new()
    } else {
        format!("#{attempt}")
    };
    uuid5(identity::NOTICE, &format!("waiting:{input}{again}"))
}

/// Whether `line` is a waiting line of `input`.
pub fn waiting_line_of(line: uuid::Uuid, input: &str) -> bool {
    (0..WAITING_LINES).any(|attempt| waiting_line_id(input, attempt) == line)
}

/// Tell a person once that the chat still works on another task and their
/// message comes next, after a first quiet spell. Only a message in `queued`
/// is told so (all, where Core cannot say). Every message has its own
/// line, at least [`activity::HEARTBEAT_CHAT_SPACING_S`] after the chat's last
/// one. A line that was not sent yet is withdrawn when the message got its run
/// or its answer, or when no task works any more; so is a missing-run warning
/// once one works.
fn waiting_lines(
    policy: Policy,
    runs: RunLeases,
    queued: Option<&[String]>,
    ledger: &EgressLedger,
    state: &State,
    now: f64,
    planned: &mut Vec<Planned>,
) {
    let State { inputs, chat, .. } = state;
    if runs.alive {
        let missing = ledger.outputs_of(InRunKind::ActivityMissing.kind_id());
        let unsent = missing.filter(|line| line.unsent());
        planned.extend(unsent.map(|line| Planned::Withdraw(line.effect)));
    }
    let lines = |input: &str| {
        let input = input.to_owned();
        (0..WAITING_LINES).map(move |attempt| {
            let id = waiting_line_id(&input, attempt);
            let kind = InRunKind::HeartbeatWaiting.kind_id();
            (id, ledger.output(&format!("whatsapp-egress:{kind}:{id}")))
        })
    };
    for tracked in inputs.iter() {
        let input = &tracked.state;
        if runs.alive && !input.completed() && input.matched_runs.is_empty() {
            continue;
        }
        let unsent = lines(&input.id).filter_map(|(_, line)| line.filter(|line| line.unsent()));
        planned.extend(unsent.map(|line| Planned::Withdraw(line.effect)));
    }
    if !runs.alive {
        return;
    }
    // One at a time: a second one would only repeat the unsent one.
    if ledger
        .outputs_of(InRunKind::HeartbeatWaiting.kind_id())
        .any(|line| line.unsent())
    {
        return;
    }
    let told = ledger
        .outputs_of(InRunKind::HeartbeatWaiting.kind_id())
        .filter(|line| !line.withdrawn)
        .map(|line| line.shown_at())
        .fold(f64::NEG_INFINITY, f64::max);
    if now - told < activity::HEARTBEAT_CHAT_SPACING_S {
        return;
    }
    for tracked in inputs.iter() {
        let input = &tracked.state;
        let Some(arrived) = input.arrived_at else {
            continue;
        };
        if input.completed()
            || !input.matched_runs.is_empty()
            || queued.is_some_and(|queued| !queued.contains(&input.id))
            || !activity::heartbeat_applies(policy, input)
            || input.absorbed
            || input.refused
            || input.blocked
            || input.steered
            || activity::has_final(input, chat)
        {
            continue;
        }
        // The first line that does not exist yet, unless one was sent.
        let mut next = None;
        for (id, line) in lines(&input.id) {
            match line {
                Some(line) if line.withdrawn => {}
                Some(_) => break,
                None => {
                    next = Some(id);
                    break;
                }
            }
        }
        let Some(line) = next else {
            continue;
        };
        let (answers, in_transit) = inrun::ledger::chat_answers(&chat.records, arrived, now);
        if in_transit {
            return;
        }
        let quiet = answers.into_iter().fold(arrived, f64::max);
        if now - quiet < activity::HEARTBEAT_GAPS_S[0]
            || !inrun::ledger::status_slot_free(
                &chat.records,
                chat.work_delivered,
                now,
                activity::HEARTBEAT_CHAT_SPACING_S,
            )
        {
            continue;
        }
        let parent = uuid5(identity::NOTICE, &format!("waiting-parent:{line}")).to_string();
        planned.push(Planned::Emit(Box::new(Emit {
            kind: InRunKind::HeartbeatWaiting,
            export_id: line,
            source_key: format!("final:{parent}"),
            input: parent,
            reports_on: Some(input.id.clone()),
            parent: Some(PseudoParent {
                label: "Status".to_owned(),
                timer_source_id: "status",
                due_ms: (now * 1000.0) as i64,
                post_author: None,
            }),
            progress: false,
            phase: "final_answer",
            source: "rust-v2-pilot",
            text: notices::queued_behind(activity::language(input, chat)).to_owned(),
            identity: Default::default(),
            created_at: now,
        })));
        return;
    }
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
                    Some(export) if emit.kind == InRunKind::HeartbeatWaiting => {
                        pass.binding.plain_timer_output(kind, &export)?
                    }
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
                reason: "overtaken",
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
    use super::super::view::{GoalFooter, ViewError, ViewResult};
    use super::*;
    use orkestr_v2_store_sqlite::whatsapp_egress::{AnswerState, EgressRecord};
    use serde_json::json;
    use std::sync::Mutex;

    const MESSAGE: &str = "6d1e0000-0000-4000-8000-000000000001";
    const EVENT: &str = "6d1e0000-0000-4000-8000-000000000002";
    const RUN: &str = "6d1e0000-0000-4000-8000-000000000003";
    const PAYLOAD: &str = "6d1e0000-0000-4000-8000-000000000004";
    const RETRY: &str = "6d1e0000-0000-4000-8000-000000000005";
    const RETRY_EVENT: &str = "6d1e0000-0000-4000-8000-000000000006";
    const RETRY_RUN: &str = "6d1e0000-0000-4000-8000-000000000007";
    const QUESTION: &str = "6d1e0000-0000-4000-8000-000000000008";
    const T0_MS: i64 = 1_800_000_000_000;

    /// Core as one owner input with one running Deep run.
    struct TestView {
        runs: Mutex<BTreeMap<String, Value>>,
        retry: std::sync::atomic::AtomicBool,
        /// The input has no run of its own.
        unlisted: bool,
        leases: Mutex<RunLeases>,
        texts: Vec<String>,
        /// The person inputs, `(message, sequence, seconds after T0)`.
        inputs: Vec<(&'static str, i64, i64)>,
        /// The progress payloads the run's journal holds.
        journal: Mutex<Vec<String>>,
        /// Timer occurrences, `(message, sequence)`, due at T0.
        timers: Vec<(String, i64)>,
        /// What Core says about a message; nothing for one not listed.
        states: Mutex<BTreeMap<String, AnswerState>>,
        /// The messages in the queue, where Core can say.
        queued: Mutex<Option<Vec<String>>>,
        /// The messages the running turn took in.
        joining: Mutex<Vec<String>>,
        /// The turn of another task that took the input in.
        joined_run: Mutex<Option<String>>,
    }

    impl TestView {
        fn new() -> Self {
            let status = json!({"run_id": RUN, "phase": "running", "progress": {"payload_id": PAYLOAD},
                "models": {"provider": "codex", "actual_model": "gpt-6.1-sol"}});
            Self {
                runs: Mutex::new(BTreeMap::from([(RUN.to_owned(), status)])),
                retry: false.into(),
                unlisted: false,
                leases: Mutex::default(),
                texts: Vec::new(),
                inputs: vec![(MESSAGE, 5, 0)],
                journal: Mutex::default(),
                timers: Vec::new(),
                states: Mutex::default(),
                queued: Mutex::default(),
                joining: Mutex::default(),
                joined_run: Mutex::default(),
            }
        }

        /// Another task works, from T0 until [`Self::stop`].
        fn behind_another_task() -> Self {
            let view = Self {
                unlisted: true,
                ..Self::new()
            };
            view.lease(true, 3600);
            view
        }

        /// The running task has written no note yet.
        fn without_note(self) -> Self {
            self.runs.lock().unwrap().get_mut(RUN).unwrap()["progress"] = Value::Null;
            self
        }

        fn says(&self, message: &str, what: &str) {
            let state = AnswerState {
                waiting: what == "waiting",
                live: what == "live",
                accepted: what == "accepted",
                cut: what == "cut",
                ..AnswerState::default()
            };
            self.states.lock().unwrap().insert(message.into(), state);
        }

        fn lease(&self, alive: bool, until_s: i64) {
            *self.leases.lock().unwrap() = RunLeases {
                alive,
                last_deadline_ms: Some(T0_MS + until_s * 1000),
            };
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
            } else if payload_id == QUESTION {
                let text = format!("{}Which one?", inrun::questions::QUESTION_PREFIX);
                Ok(json!({"run_id": RUN, "payload_id": QUESTION, "text": text}))
            } else if let Some(minute) = payload_id
                .strip_prefix("6d1e0000-0000-4000-8000-")
                .and_then(|n| n.parse::<i64>().ok())
                .filter(|n| *n >= 1000)
            {
                let text = format!("Minute {}.", minute - 1000);
                Ok(json!({"run_id": RUN, "payload_id": payload_id, "text": text}))
            } else {
                Err(ViewError::not_found())
            }
        }
        fn runs(&self) -> RunLeases {
            *self.leases.lock().unwrap()
        }
        async fn answer_state(&self, message: &str) -> ViewResult<Option<AnswerState>> {
            Ok(self.states.lock().unwrap().get(message).cloned())
        }
        async fn queued_inputs(&self) -> ViewResult<Option<Vec<String>>> {
            Ok(self.queued.lock().unwrap().clone())
        }
        async fn recent_chat_texts(&self, _limit: u16) -> ViewResult<Vec<String>> {
            Ok(self.texts.clone())
        }
        async fn events(&self, after: i64, _limit: u16) -> ViewResult<Vec<Value>> {
            if self.unlisted {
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
            for (at, payload) in self.journal.lock().unwrap().iter().enumerate() {
                let sequence = 20 + at as i64;
                let kind = if payload == QUESTION {
                    "progress_ref"
                } else {
                    "progress"
                };
                if after < sequence {
                    rows.push(json!({"sequence": sequence, "schema_version": 8,
                        "source_message_id": MESSAGE, "source_event_id": EVENT,
                        "occurred_at": "2027-01-15T08:01:00Z", "payload_ref_or_safe_payload": {
                            "kind": "provider_observed", "run_id": RUN,
                            "observation": {"kind": kind, "payload_id": payload}}}));
                }
            }
            Ok(rows)
        }
        async fn whatsapp_recovery(
            &self,
            input: &str,
        ) -> ViewResult<Option<orkestr_v2_store_sqlite::whatsapp_egress::RecoveryEvidence>>
        {
            use orkestr_v2_store_sqlite::whatsapp_egress::{RecoveryAttempt, RecoveryEvidence};
            if input != MESSAGE {
                return Ok(None);
            }
            let retry = self.retry.load(std::sync::atomic::Ordering::Relaxed);
            let joining = self.joining.lock().unwrap().clone();
            let joined_run = self.joined_run.lock().unwrap().clone();
            if !retry && joining.is_empty() && joined_run.is_none() {
                return Ok(None);
            }
            Ok(Some(RecoveryEvidence {
                attempts: vec![RecoveryAttempt {
                    message_id: if retry { RETRY } else { MESSAGE }.into(),
                    event_id: if retry { RETRY_EVENT } else { EVENT }.into(),
                    sequence: if retry { 8 } else { 5 },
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
                    retry_of: retry.then(|| MESSAGE.into()),
                    source_run_id: None,
                    source_provider: None,
                    provider_generation: None,
                }],
                runs: Vec::new(),
                joined: joined_run.is_some(),
                joined_live: joined_run.is_some(),
                joined_run,
                unconfirmed: false,
                settling: false,
                joining,
                waiting_behind: false,
                waited_until_ms: None,
            }))
        }
        async fn window(&self) -> ViewResult<Option<Value>> {
            unused()
        }
        async fn timer_inputs(&self, after: i64, limit: u16, _ledger: bool) -> ViewResult<Value> {
            let inputs: Vec<Value> = self
                .timers
                .iter()
                .filter(|(_, sequence)| *sequence > after)
                .take(limit.into())
                .map(|(message, sequence)| {
                    json!({"message_id": message, "event_id": message, "sequence": sequence,
                        "due_ms": T0_MS})
                })
                .collect();
            Ok(json!({"inputs": inputs}))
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
            // Without a run of its own the journal ends at the input.
            let head = if self.unlisted { 5 } else { 6 };
            Ok(json!({"messages": messages, "last_sequence": head}))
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
            let inputs: Vec<Value> = self
                .inputs
                .iter()
                .filter(|(_, sequence, _)| *sequence > after)
                .map(|(message, sequence, at)| {
                    json!({"message_id": message, "event_id": EVENT, "sequence": sequence,
                        "author_role": "owner", "observed_at_ms": T0_MS + at * 1000})
                })
                .collect();
            Ok(json!({"inputs": inputs}))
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

    const LINE: &str =
        "\u{1f9e0} Still working on the previous task. Your message comes right after it.";

    /// Drive every 30 seconds; returns `(second, what)` of each line, alert
    /// and withdrawal. Planned lines enter the egress store, as in production.
    async fn drive(
        view: &TestView,
        state: &mut State,
        records: &mut Vec<EgressRecord>,
        seconds: std::ops::Range<i64>,
    ) -> Vec<(i64, String)> {
        let mut seen = Vec::new();
        for at in seconds.step_by(30) {
            let ledger = EgressLedger::from_records(records.clone());
            let now_ms = T0_MS + at * 1000;
            for item in plan(view, &ledger, &binding(), state, now_ms)
                .await
                .unwrap()
            {
                match item {
                    Planned::Emit(emit) => {
                        let sequence = records.len() as i64 + 1;
                        records.push(record(&effect(&emit), sequence, now_ms, "sent"));
                        seen.push((at, emit.text.clone()));
                    }
                    Planned::Note { reason, .. } => seen.push((at, reason)),
                    Planned::Withdraw(effect) => seen.push((at, effect)),
                }
            }
        }
        seen
    }

    /// 2026-12-23: an update continuation ran for 90
    /// minutes while "Switched to AWS?" waited.
    #[tokio::test]
    async fn a_waiting_message_is_told_once_and_warned_only_when_nothing_works() {
        let view = TestView::behind_another_task();
        let (mut state, mut records) = (State::default(), Vec::new());
        let seen = drive(&view, &mut state, &mut records, 0..1800).await;
        assert_eq!(seen, vec![(180, LINE.to_owned())]);
        // A restart, and a re-admission of the same message, repeat nothing.
        state = State::default();
        view.retry.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(drive(&view, &mut state, &mut records, 1800..3600)
            .await
            .is_empty());
        // The task's last lease ends at 3600 s; ten minutes later, also after
        // a restart in between, the operator and the chat are warned.
        view.lease(false, 3600);
        assert!(drive(&view, &mut state, &mut records, 3600..3900)
            .await
            .is_empty());
        state = State::default();
        let seen = drive(&view, &mut state, &mut records, 3900..4500).await;
        assert_eq!(seen[0], (4200, "no_running_task".to_owned()));
        assert_eq!(seen[1].0, 4200);
        assert!(seen[1].1.starts_with("I cannot confirm"), "{seen:?}");
        assert_eq!(seen.len(), 2);
    }

    #[tokio::test]
    async fn the_waiting_line_never_delays_the_warning() {
        let view = TestView::behind_another_task();
        let (mut state, mut records) = (State::default(), Vec::new());
        drive(&view, &mut state, &mut records, 0..210).await;
        view.lease(false, 210);
        let seen = drive(&view, &mut state, &mut records, 210..900).await;
        assert_eq!(
            seen.iter().map(|(at, _)| *at).collect::<Vec<_>>(),
            [810, 810]
        );
    }

    #[tokio::test]
    async fn an_own_run_that_still_starts_is_no_missing_task() {
        let view = TestView::new();
        view.runs.lock().unwrap().get_mut(RUN).unwrap()["phase"] = json!("starting");
        view.lease(true, 7200);
        let (mut state, mut records) = (State::default(), Vec::new());
        assert!(drive(&view, &mut state, &mut records, 0..7200)
            .await
            .is_empty());
    }

    /// A task a WhatsApp message started: three notes, then the newest one at
    /// most every ten minutes, and no `Update:` lines beside them.
    #[tokio::test]
    async fn a_long_task_keeps_sending_its_newest_note() {
        let view = TestView::new();
        view.lease(true, 7200);
        let (mut state, mut records) = (State::default(), Vec::new());
        let mut notes = Vec::new();
        for at in (0..7200).step_by(30) {
            // A new payload every minute; its text names the minute.
            let payload = format!("6d1e0000-0000-4000-8000-{:012}", 1000 + at / 60);
            view.runs.lock().unwrap().get_mut(RUN).unwrap()["progress"]["payload_id"] =
                json!(payload);
            for (at, text) in drive(&view, &mut state, &mut records, at..at + 30).await {
                if let Some(minute) = text.strip_prefix("Minute ") {
                    let minute: i64 = minute.trim_end_matches('.').parse().unwrap();
                    assert!((0..=1).contains(&(at / 60 - minute)), "{at}: {text}");
                    notes.push(at / 60);
                } else {
                    assert!(!text.starts_with("Update:"), "{text}");
                }
            }
        }
        assert!((13..=15).contains(&notes.len()), "{notes:?}");
        assert!(notes[2] <= 10, "{notes:?}");
        assert!(
            notes[2..]
                .windows(2)
                .all(|pair| (10..=11).contains(&(pair[1] - pair[0]))),
            "{notes:?}"
        );
    }

    /// The owner adds to a long task: the next text goes out at once, a text
    /// the turn was still writing does not count, and the pace stays after it.
    #[tokio::test]
    async fn the_first_text_after_an_added_message_does_not_wait() {
        let view = TestView::new();
        view.lease(true, 7200);
        let (mut state, mut records) = (State::default(), Vec::new());
        write_on(&view, &mut state, &mut records, 0..900).await;
        // The turn took nothing in so far; the first look only counts.
        view.joining.lock().unwrap().push("earlier".into());
        write_on(&view, &mut state, &mut records, 900..930).await;
        view.joining.lock().unwrap().push("added".into());
        let after = write_on(&view, &mut state, &mut records, 930..1500).await;
        let minutes: Vec<i64> = after
            .iter()
            .filter_map(|(_, text)| text.strip_prefix("Minute "))
            .map(|text| text.trim_end_matches('.').parse().unwrap())
            .collect();
        assert_eq!(minutes, [16], "{after:?}");
        let (at, _) = after
            .iter()
            .find(|(_, text)| text.starts_with("Minute 16"))
            .unwrap();
        // One pass sees a new text, the next one sends it.
        assert_eq!(*at, 990);
    }

    /// The minute-by-minute payloads of a long task, from `from` on.
    async fn write_on(
        view: &TestView,
        state: &mut State,
        records: &mut Vec<EgressRecord>,
        seconds: std::ops::Range<i64>,
    ) -> Vec<(i64, String)> {
        let mut seen = Vec::new();
        for at in seconds.step_by(30) {
            let payload = format!("6d1e0000-0000-4000-8000-{:012}", 1000 + at / 60);
            view.runs.lock().unwrap().get_mut(RUN).unwrap()["progress"]["payload_id"] =
                json!(payload);
            if !view.journal.lock().unwrap().contains(&payload) {
                view.journal.lock().unwrap().push(payload);
            }
            seen.extend(drive(view, state, records, at..at + 30).await);
        }
        seen
    }

    #[tokio::test]
    async fn a_restart_keeps_the_rhythm_of_the_sent_notes() {
        let view = TestView::new();
        view.lease(true, 7200);
        let (mut state, mut records) = (State::default(), Vec::new());
        let before = write_on(&view, &mut state, &mut records, 0..600).await;
        let minute = |seen: &[(i64, String)]| -> Vec<i64> {
            let notes = seen.iter().filter(|(_, text)| text.starts_with("Minute "));
            notes.map(|(at, _)| at / 60).collect()
        };
        let before = minute(&before);
        assert_eq!(before.len(), 3, "{before:?}");
        // Every pass starts from the send rows alone.
        let mut after = Vec::new();
        for at in (600..3000).step_by(60) {
            state = State::default();
            // The first sight of a payload holds it, the next pass sends it.
            after.extend(write_on(&view, &mut state, &mut records, at..at + 60).await);
        }
        let after = minute(&after);
        assert!((3..=4).contains(&after.len()), "{before:?} {after:?}");
        assert!(after[0] - before[2] >= 10, "{before:?} {after:?}");
        assert!(after.windows(2).all(|pair| pair[1] - pair[0] >= 10));
    }

    #[tokio::test]
    async fn a_newer_note_replaces_the_unsent_one() {
        let view = TestView::new();
        view.lease(true, 7200);
        let (mut state, mut records) = (State::default(), Vec::new());
        write_on(&view, &mut state, &mut records, 0..600).await;
        let sent = records.len();
        // The sender is gone: the next notes stay queued.
        let mut withdrawn = Vec::new();
        for at in (600..3000).step_by(60) {
            let seen = write_on(&view, &mut state, &mut records, at..at + 60).await;
            withdrawn.extend(seen.into_iter().map(|(_, what)| what));
            for record in &mut records[sent..] {
                if record.state == "sent" {
                    record.state = "queued".into();
                    (record.attempted, record.accepted_ms) = (false, None);
                }
                if withdrawn.contains(&record.effect) {
                    record.state = "refused".into();
                }
            }
        }
        let notes: Vec<&EgressRecord> = records[sent..]
            .iter()
            .filter(|record| record.effect.contains(":progress_note:"))
            .collect();
        assert!(notes.len() >= 3, "{notes:?}");
        let left = notes.iter().filter(|record| record.state == "queued");
        assert_eq!(left.count(), 1, "{notes:?}");
        assert_eq!(notes.last().unwrap().state, "queued");
    }

    /// An accepted `NO_REPLY` leaves no send row.
    #[tokio::test]
    async fn a_silent_answer_ends_its_input_and_the_next_one_reports() {
        let mut view = TestView::new();
        let (mut state, mut records) = (State::default(), Vec::new());
        view.runs.lock().unwrap().get_mut(RUN).unwrap()["phase"] = json!("completed");
        assert!(drive(&view, &mut state, &mut records, 0..60)
            .await
            .is_empty());
        assert!(!state.open(), "nothing is left to watch");
        view.inputs.push((RETRY, 8, 60));
        drive(&view, &mut state, &mut records, 60..90).await;
        assert!(state.open());
        assert_eq!(state.inputs[1].state.phase.as_deref(), Some("running"));
        // The same after a restart, in the first pass.
        let mut state = State::default();
        drive(&view, &mut state, &mut records, 90..120).await;
        assert_eq!(state.inputs[1].state.phase.as_deref(), Some("running"));
    }

    #[tokio::test]
    async fn a_line_that_was_not_queued_or_not_sent_is_written_again() {
        let view = TestView::behind_another_task();
        let (mut state, mut records) = (State::default(), Vec::new());
        // The enqueue fails: no send row appears.
        let ledger = EgressLedger::default();
        for at in [180, 210] {
            let planned = plan(&view, &ledger, &binding(), &mut state, T0_MS + at * 1000)
                .await
                .unwrap();
            assert_eq!(emitted(&planned).len(), 1, "{at}: {planned:?}");
        }
        // It is queued, then the task ends before it left: withdrawn.
        drive(&view, &mut state, &mut records, 240..270).await;
        records[0].state = "queued".into();
        (records[0].attempted, records[0].accepted_ms) = (false, None);
        view.lease(false, 270);
        let seen = drive(&view, &mut state, &mut records, 270..300).await;
        assert_eq!(seen, [(270, records[0].effect.clone())]);
        records[0].state = "refused".into();
        // Another task works and the message still waits: it is told.
        view.lease(true, 3600);
        let seen = drive(&view, &mut state, &mut records, 300..1200).await;
        assert_eq!(seen, [(300, LINE.to_owned())]);
    }

    #[tokio::test]
    async fn every_waiting_message_gets_its_own_line() {
        let mut view = TestView::behind_another_task();
        view.inputs = vec![(MESSAGE, 5, 0), (RETRY, 6, 60), (PAYLOAD, 7, 1000)];
        let (mut state, mut records) = (State::default(), Vec::new());
        let seen = drive(&view, &mut state, &mut records, 0..3600).await;
        let times: Vec<i64> = seen.iter().map(|(at, _)| *at).collect();
        // Five minutes after the previous line reached the chat.
        assert_eq!(times, [180, 510, 1200]);
        let effects: std::collections::BTreeSet<_> = records.iter().map(|r| &r.effect).collect();
        assert_eq!(effects.len(), 3);
    }

    const HEARTBEAT: &str =
        "\u{1f9e0} Still working\u{2026} 3 min so far, the full answer follows.";

    /// 2026-12-25 to 28: a cancelled timer turn silenced its chat for days.
    #[tokio::test]
    async fn a_cancelled_timer_turn_does_not_silence_the_next_task() {
        let mut view = TestView::new().without_note();
        view.timers = vec![(PAYLOAD.to_owned(), 3)];
        view.lease(true, 3600);
        // Core takes the cut turn on again: it stays the head.
        view.says(PAYLOAD, "cut");
        view.says(MESSAGE, "live");
        let (mut state, mut records) = (State::default(), Vec::new());
        drive(&view, &mut state, &mut records, 0..30).await;
        assert!(state.inputs[1].state.matched_runs.is_empty());
        view.says(PAYLOAD, "over");
        let seen = drive(&view, &mut state, &mut records, 30..240).await;
        assert!(state.inputs[0].state.completed());
        assert_eq!(state.inputs[1].state.matched_runs, [RUN]);
        assert_eq!(seen, [(210, HEARTBEAT.to_owned())]);
    }

    #[tokio::test]
    async fn a_restart_passes_over_the_finished_turns_at_once() {
        let mut view = TestView::new();
        view.lease(true, 3600);
        view.inputs = vec![(MESSAGE, 500, 0)];
        view.says(MESSAGE, "live");
        for sequence in 1..=120 {
            let message = format!("6d1e0000-0000-4000-9000-{sequence:012}");
            view.says(&message, "accepted");
            view.timers.push((message, sequence));
        }
        let (mut state, ledger) = (State::default(), EgressLedger::default());
        plan(&view, &ledger, &binding(), &mut state, T0_MS)
            .await
            .unwrap();
        assert_eq!(state.inputs.len(), 121);
        let head = state.inputs.iter().position(|t| !t.state.completed());
        assert_eq!(head, Some(120), "the running turn is reached in one pass");
    }

    /// A timer's turn whose continuation ran under another message.
    #[tokio::test]
    async fn an_answered_timer_turn_ends_in_the_pass_that_reads_it() {
        let view = TestView::new();
        let (mut state, mut records) = (State::default(), Vec::new());
        view.says(MESSAGE, "live");
        drive(&view, &mut state, &mut records, 0..30).await;
        let input = json!({"message_id": RETRY, "event_id": RETRY_EVENT, "sequence": 2,
            "due_ms": T0_MS});
        state.adopt(&input, true, None, &EgressLedger::default());
        view.says(RETRY, "accepted");
        drive(&view, &mut state, &mut records, 30..60).await;
        assert!(state.inputs[0].state.completed());
        assert!(
            state.inputs[0].state.cursor > 2,
            "its journal was read once"
        );
        assert!(!state.inputs[1].state.completed());
    }

    #[tokio::test]
    async fn a_dead_message_is_passed_over_until_it_is_taken_on_again() {
        let mut view = TestView::new().without_note();
        view.lease(true, 7200);
        view.inputs = vec![(PAYLOAD, 3, 0), (MESSAGE, 5, 0)];
        view.says(PAYLOAD, "over");
        view.says(MESSAGE, "live");
        let (mut state, mut records) = (State::default(), Vec::new());
        let seen = drive(&view, &mut state, &mut records, 0..210).await;
        assert!(seen.contains(&(180, HEARTBEAT.to_owned())), "{seen:?}");
        assert!(!state.inputs[0].state.completed());
        // The running turn takes long, and only then a recovery takes the
        // dead message on again: it is the head once more.
        drive(&view, &mut state, &mut records, 210..2400).await;
        assert!(!state.inputs[0].state.completed());
        view.says(PAYLOAD, "live");
        drive(&view, &mut state, &mut records, 2400..2430).await;
        assert_eq!(state.inputs[0].state.phase.as_deref(), Some("running"));
        // Nothing takes it on for a day, the age recovery stops at.
        view.says(PAYLOAD, "over");
        drive(&view, &mut state, &mut records, 2430..2460).await;
        assert!(!state.inputs[0].state.completed());
        let day = 24 * 3600;
        drive(&view, &mut state, &mut records, day - 30..day).await;
        assert!(!state.inputs[0].state.completed());
        drive(&view, &mut state, &mut records, day..day + 30).await;
        assert!(state.inputs[0].state.completed());
        // A restart does not count the day again.
        let mut state = State::default();
        drive(&view, &mut state, &mut records, day..day + 30).await;
        assert!(state.inputs[0].state.completed());
        assert_eq!(state.inputs[1].state.matched_runs, [RUN]);
    }

    /// The owner's message passed a queued timer occurrence and runs.
    #[tokio::test]
    async fn a_waiting_timer_does_not_silence_the_message_that_passed_it() {
        let mut view = TestView::new();
        view.timers = vec![(PAYLOAD.to_owned(), 3)];
        view.lease(true, 3600);
        view.says(PAYLOAD, "waiting");
        view.says(MESSAGE, "live");
        *view.queued.lock().unwrap() = Some(vec![PAYLOAD.to_owned()]);
        view.journal.lock().unwrap().push(QUESTION.to_owned());
        let (mut state, mut records) = (State::default(), Vec::new());
        let seen = drive(&view, &mut state, &mut records, 0..240).await;
        let said = |line: &str| seen.iter().any(|(_, text)| text == line);
        assert!(said("Which one?"), "{seen:?}");
        assert!(said("Looking at the logs."), "{seen:?}");
        assert!(!said(LINE), "{seen:?}");
        assert_eq!(state.inputs[1].state.matched_runs, [RUN]);
        // The timer's turn comes next and is the head again.
        assert!(!state.inputs[0].state.completed());
        view.says(MESSAGE, "accepted");
        view.says(PAYLOAD, "live");
        drive(&view, &mut state, &mut records, 240..270).await;
        assert_eq!(state.inputs[0].state.phase.as_deref(), Some("running"));
    }

    /// Core restarts while a turn works; the turn asks and is accepted between
    /// two later passes.
    #[tokio::test]
    async fn the_last_question_of_a_turn_that_was_open_at_the_start_goes_out() {
        let view = TestView::new().without_note();
        view.lease(true, 3600);
        view.says(MESSAGE, "live");
        let (mut state, mut records) = (State::default(), Vec::new());
        assert!(drive(&view, &mut state, &mut records, 0..60)
            .await
            .is_empty());
        view.journal.lock().unwrap().push(QUESTION.to_owned());
        view.runs.lock().unwrap().get_mut(RUN).unwrap()["phase"] = json!("completed");
        view.says(MESSAGE, "accepted");
        let seen = drive(&view, &mut state, &mut records, 60..90).await;
        assert_eq!(seen, [(60, "Which one?".to_owned())]);
        assert!(state.inputs[0].state.completed());
    }

    /// A timer, a result or a note started the turn: its answer to the message
    /// goes out while it works, and nothing else of it does.
    #[tokio::test]
    async fn the_answer_to_a_message_in_another_task_goes_out_at_once() {
        let view = TestView::new();
        view.lease(true, 3600);
        view.says(MESSAGE, "none");
        *view.queued.lock().unwrap() = Some(Vec::new());
        *view.joined_run.lock().unwrap() = Some(RUN.to_owned());
        let (mut state, mut records) = (State::default(), Vec::new());
        assert!(drive(&view, &mut state, &mut records, 0..60)
            .await
            .is_empty());
        view.journal.lock().unwrap().push(QUESTION.to_owned());
        let seen = drive(&view, &mut state, &mut records, 60..240).await;
        assert_eq!(seen, [(60, "Which one?".to_owned())]);
        // The turn ends: all it wrote was read.
        view.runs.lock().unwrap().get_mut(RUN).unwrap()["phase"] = json!("completed");
        assert!(drive(&view, &mut state, &mut records, 240..300)
            .await
            .is_empty());
        assert_eq!(state.inputs[0].told_run.as_deref(), Some(RUN));
    }

    /// 2026-12-23 to 28: 67 lines about messages that did not wait were made,
    /// and the sender refused each.
    #[tokio::test]
    async fn only_a_queued_message_gets_a_waiting_line() {
        let view = TestView::behind_another_task();
        *view.queued.lock().unwrap() = Some(Vec::new());
        let (mut state, mut records) = (State::default(), Vec::new());
        let seen = drive(&view, &mut state, &mut records, 0..600).await;
        assert!(seen.is_empty(), "{seen:?}");
        *view.queued.lock().unwrap() = Some(vec![MESSAGE.to_owned()]);
        let seen = drive(&view, &mut state, &mut records, 600..1800).await;
        assert_eq!(seen, [(600, LINE.to_owned())]);
    }

    #[tokio::test]
    async fn an_unsent_line_is_withdrawn_once_the_message_has_its_run() {
        let mut view = TestView::behind_another_task();
        let (mut state, mut records) = (State::default(), Vec::new());
        drive(&view, &mut state, &mut records, 0..210).await;
        records[0].state = "queued".into();
        records[0].attempted = false;
        records[0].accepted_ms = None;
        view.unlisted = false;
        let seen = drive(&view, &mut state, &mut records, 210..240).await;
        assert!(seen.contains(&(210, records[0].effect.clone())), "{seen:?}");
    }

    /// The first unclear message after the switch follows the chat's stored
    /// messages, not the English context lines Legacy put in front of them.
    #[tokio::test]
    async fn the_language_comes_from_the_stored_chat() {
        let context = "[Chat rules v1: before answering, read the rules and follow them.]\n\n[WhatsApp: Chat]\n\n";
        for (text, start) in [
            (
                "Bu faturayı da kontrol eder misin? Teşekkürler.",
                "\u{1f9e0} Önceki görev",
            ),
            (
                "Kannst du bitte die Rechnung prüfen? Danke dir.",
                "\u{1f9e0} Ich arbeite",
            ),
            (
                "Could you please check the invoice for me?",
                "\u{1f9e0} Still working",
            ),
        ] {
            let mut view = TestView::behind_another_task();
            view.texts = vec![format!("{context}{text}"); 3];
            let (mut state, mut records) = (State::default(), Vec::new());
            state.input_cursor = Some(5);
            state.adopt(
                &json!({"message_id": MESSAGE, "event_id": EVENT, "sequence": 5,
                    "author_role": "owner", "observed_at_ms": T0_MS}),
                false,
                Some("ok".into()),
                &EgressLedger::default(),
            );
            let seen = drive(&view, &mut state, &mut records, 0..210).await;
            assert!(seen[0].1.starts_with(start), "{seen:?}");
        }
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
