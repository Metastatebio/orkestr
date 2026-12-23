//! Replays the pinned adapter's timelines (`egress/inrun.json`) step by step
//! and compares every output, retirement and alert.

use super::ledger::{Ack, Outcome, Record, RecordKind};
use super::run::{JournalEvent, Payload, PayloadRead, RunIdentity, RunStatus};
use super::state::{InputState, WebWatchState};
use super::*;
use crate::whatsapp::egress::adapter_exports::{web_excerpt, Watch};
use crate::whatsapp::egress::identity::uuid5;
use crate::whatsapp::egress::notices;
use serde_json::{json, Map, Value};
use std::collections::HashMap;

fn fixture() -> Value {
    serde_json::from_str(include_str!(
        "../../../../../../tests/contracts/whatsapp/v1/egress/inrun.json"
    ))
    .expect("inrun fixture")
}

fn s(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

fn status(value: &Value) -> RunStatus {
    RunStatus::from_json(value)
}

fn event(value: &Value) -> JournalEvent {
    JournalEvent::from_json(value).expect("event sequence")
}

fn identity_json(identity: &RunIdentity) -> Value {
    Value::Object(
        identity
            .fields()
            .into_iter()
            .map(|(key, value)| (key.to_owned(), Value::String(value.to_owned())))
            .collect::<Map<_, _>>(),
    )
}

/// Scripted Core, as the generator's stub serves it.
#[derive(Default)]
struct Stub {
    runs: HashMap<String, Value>,
    payloads: HashMap<String, Value>,
    events: Vec<(Value, String)>,
    head: Option<i64>,
    busy: Option<Value>,
}

impl RunReads for Stub {
    fn status(&self, run: &str) -> Option<RunStatus> {
        self.runs.get(run).map(status)
    }

    fn payload(&self, id: &str) -> PayloadRead {
        match self.payloads.get(id) {
            Some(value) => PayloadRead::Found(Payload::from_json(value)),
            None => PayloadRead::Removed,
        }
    }

    fn journal_head(&self) -> Option<i64> {
        Some(self.head.unwrap_or_else(|| {
            self.events
                .iter()
                .map(|(event, _)| event["sequence"].as_i64().unwrap())
                .max()
                .unwrap_or(0)
        }))
    }

    fn busy_run(&self) -> Option<RunStatus> {
        self.busy
            .as_ref()
            .map(status)
            .filter(|run| run.phase_is("starting") || run.phase_is("running"))
    }
}

struct Sim {
    t0: f64,
    namespace: uuid::Uuid,
    timeline: String,
    policy: Policy,
    chat: Chat,
    inputs: Vec<InputState>,
    names: HashMap<String, usize>,
    stub: Stub,
    watches: HashMap<String, WebWatchState>,
}

fn policy(config: &Value) -> Policy {
    let participants = config["participants"]
        .as_array()
        .is_some_and(|list| !list.is_empty());
    Policy {
        progress_updates: config["progress_updates"] == true,
        deep_heartbeat: config["deep_heartbeat"] != false,
        deep_updates: Policy::deep_updates_default(config["deep_updates"].as_bool(), participants),
        scrub_paths: Policy::scrubs_paths(config["owner_only_verified"] == true, participants),
    }
}

/// Time, explicit-or-periodic rank, op index, repetition, sub-op index.
type OrderKey = (f64, u8, usize, usize, usize);

/// The generator's op order: explicit ops before periodic ones at the same
/// time, periodic ones in declaration order.
fn expand(ops: &[Value]) -> Vec<Value> {
    let mut keyed: Vec<(OrderKey, Value)> = Vec::new();
    for (index, op) in ops.iter().enumerate() {
        if op["op"] != "every" {
            keyed.push(((op["t"].as_f64().unwrap(), 0, index, 0, 0), op.clone()));
            continue;
        }
        let (from, step, to) = (
            op["from"].as_f64().unwrap(),
            op["step"].as_f64().unwrap(),
            op["to"].as_f64().unwrap(),
        );
        let mut k = 0usize;
        while from + k as f64 * step <= to {
            let t = from + k as f64 * step;
            for (sub, body) in op["ops"].as_array().unwrap().iter().enumerate() {
                let mut body = body.clone();
                body["t"] = json!(t);
                keyed.push(((t, 1, index, k, sub), body));
            }
            k += 1;
        }
    }
    keyed.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
    keyed.into_iter().map(|(_, op)| op).collect()
}

impl Sim {
    fn input(&mut self, name: &str) -> &mut InputState {
        let index = self.names[name];
        &mut self.inputs[index]
    }

    fn apply(&mut self, op: &Value) -> Result<(), PassError> {
        let now = self.t0 + op["t"].as_f64().unwrap();
        match op["op"].as_str().unwrap() {
            "input" => {
                let origin = s(&op["origin"]);
                let role = s(&op["role"]);
                let text = s(&op["text"]);
                if origin.is_none() && notices::chat_role(role.as_deref()) {
                    if let Some(text) = &text {
                        notices::remember(&mut self.chat.recent, text);
                    }
                }
                self.names
                    .insert(s(&op["name"]).unwrap(), self.inputs.len());
                self.inputs.push(InputState {
                    id: s(&op["id"]).unwrap(),
                    timer: origin.as_deref() == Some("timer") && !op["timer_label"].is_null(),
                    origin,
                    role,
                    group_mirror: op["group_mirror"] == true,
                    text,
                    arrived_at: Some(now),
                    phase: Some("queued".to_owned()),
                    ..InputState::default()
                });
            }
            "admit" => {
                let input = self.input(op["input"].as_str().unwrap());
                input.phase = Some("running".to_owned());
                input.admitted_at.get_or_insert(now);
            }
            "set" => {
                let value = op["value"].clone();
                let input = self.input(op["input"].as_str().unwrap());
                match op["key"].as_str().unwrap() {
                    "phase" => input.phase = s(&value),
                    "steer" => input.steered = !value.is_null(),
                    other => panic!("unsupported set {other}"),
                }
            }
            "run" => {
                let run = s(&op["status"]["run_id"]).unwrap();
                self.stub.runs.insert(run, op["status"].clone());
            }
            "payload" => {
                if let Some(removed) = op["removed"].as_str() {
                    self.stub.payloads.remove(removed);
                } else {
                    let id = s(&op["payload"]["payload_id"]).unwrap();
                    self.stub.payloads.insert(id, op["payload"].clone());
                }
            }
            "event" => self
                .stub
                .events
                .push((op["event"].clone(), s(&op["for"]).unwrap())),
            "head" => self.stub.head = op["last_sequence"].as_i64(),
            "busy" => {
                self.stub.busy = Some(op["status"].clone()).filter(|status| !status.is_null())
            }
            "work_delivered" => self.chat.work_delivered = op["at"].as_f64(),
            "observe" => {
                let name = op["input"].as_str().unwrap().to_owned();
                let index = self.names[&name];
                let cursor = self.inputs[index].cursor;
                let mut events = Vec::new();
                let mut new_runs = Vec::new();
                for (value, owner) in &self.stub.events {
                    let parsed = event(value);
                    if parsed.sequence <= cursor {
                        continue;
                    }
                    if *owner == name {
                        new_runs.extend(parsed.run_id.clone());
                    }
                    events.push(parsed);
                }
                pass::observe_input(
                    self.policy,
                    &mut self.inputs[index],
                    &events,
                    &new_runs,
                    &self.stub,
                    &mut self.chat,
                    now,
                )?;
            }
            "waiting" => activity::waiting(self.policy, &mut self.inputs, &mut self.chat, now),
            "final" => {
                let name = op["input"].as_str().unwrap().to_owned();
                let index = self.names[&name];
                let input = &self.inputs[index];
                self.chat.records.push(Record {
                    export_id: uuid5(self.namespace, &format!("final:{name}")).to_string(),
                    source_key: format!("final:{}", input.id),
                    input: input.id.clone(),
                    reports_on: None,
                    kind: if input.origin.is_none() {
                        RecordKind::ChatFinal
                    } else {
                        RecordKind::OtherFinal
                    },
                    text: s(&op["text"]),
                    created_at: now,
                    outcome: None,
                    ack: None,
                    settled: false,
                });
                pass::final_exported(&self.inputs[index], &mut self.chat);
                self.inputs[index].phase = Some("completed".to_owned());
            }
            "ack" => {
                let key = op["source_key"].as_str().unwrap();
                let outcome = Outcome::parse(op["outcome"].as_str().unwrap()).unwrap();
                let delivered_at = op["delivered_at"].as_f64().map(|at| self.t0 + at);
                let record = self
                    .chat
                    .records
                    .iter_mut()
                    .find(|record| record.source_key == key)
                    .unwrap_or_else(|| panic!("{}: no record {key}", self.timeline));
                // `Ledger.acknowledge`.
                let current = record.outcome;
                if current == Some(outcome) {
                    return Ok(());
                }
                assert!(
                    matches!(
                        current,
                        None | Some(Outcome::Uncertain | Outcome::Superseded)
                    ),
                    "ack conflict"
                );
                let ack = Ack {
                    delivered_at: (outcome == Outcome::Delivered)
                        .then_some(delivered_at)
                        .flatten(),
                };
                record.ack = Some(ack);
                if current == Some(Outcome::Superseded) {
                    return Ok(());
                }
                record.outcome = Some(outcome);
                let settles = !record.kind.progress() && outcome.terminal() && !record.settled;
                let input = record.input.clone();
                if settles {
                    pass::final_settled(&input, &mut self.chat);
                }
            }
            "web_watch" => {
                let text = op["text"].as_str().unwrap();
                let internal = op["internal"] == true;
                let watch = Watch {
                    message_id: s(&op["message_id"]).unwrap(),
                    excerpt: if internal {
                        text.to_owned()
                    } else {
                        web_excerpt(text)
                    },
                    thread_name: None,
                    thread_ask: false,
                    internal_context: internal,
                };
                self.watches.insert(
                    s(&op["name"]).unwrap(),
                    WebWatchState {
                        watch,
                        since: now,
                        seen: Vec::new(),
                        progress_at: None,
                        hold: None,
                    },
                );
            }
            "web_progress" => {
                let run = status(&self.stub.runs[op["run"].as_str().unwrap()]);
                let watch = self.watches.get_mut(op["watch"].as_str().unwrap()).unwrap();
                progress::web_progress(self.policy, watch, &run, &self.stub, &mut self.chat, now)?;
            }
            other => panic!("unsupported op {other}"),
        }
        Ok(())
    }
}

fn emitted_json(emit: &Emit) -> Value {
    json!({
        "kind": emit.kind.label(),
        "export_id": emit.export_id.to_string(),
        "source_key": emit.source_key,
        "input_id": emit.input,
        "export_kind": if emit.progress { "progress" } else { "final" },
        "text": emit.text,
        "phase": emit.phase,
        "source": emit.source,
        "identity": identity_json(&emit.identity),
        "parent": emit.parent.as_ref().map(|parent| json!({
            "label": parent.label,
            "timer_source_id": parent.timer_source_id,
            "due_ms": parent.due_ms,
            "post_author": parent.post_author,
        })),
        "reports_on": emit.reports_on,
    })
}

fn compare_emitted(name: &str, step: usize, actual: &Emit, expected: &Value) {
    let mut actual = emitted_json(actual);
    let mut expected = expected.clone();
    if expected["kind"] == "progress_note" {
        // The adapter names a progress note with a random UUID.
        actual["export_id"] = Value::Null;
        expected["export_id"] = Value::Null;
    }
    if expected["kind"] == "run_question" {
        // The pseudo post carries no reported input.
        actual["reports_on"] = Value::Null;
    }
    for key in [
        "kind",
        "export_id",
        "source_key",
        "input_id",
        "export_kind",
        "phase",
        "source",
        "identity",
        "parent",
        "reports_on",
    ] {
        assert_eq!(actual[key], expected[key], "{name} step {step}: {key}");
    }
    assert_eq!(
        actual["text"].as_str().map(str::as_bytes),
        expected["text"].as_str().map(str::as_bytes),
        "{name} step {step}: text"
    );
}

#[test]
fn timelines_match_the_pinned_adapter_step_by_step() {
    let fixture = fixture();
    let t0 = fixture["t0"].as_f64().unwrap();
    let namespace = uuid::Uuid::parse_str(fixture["fixture_namespace"].as_str().unwrap()).unwrap();
    let mut steps = 0;
    let mut emitted = 0;
    for timeline in fixture["timelines"].as_array().unwrap() {
        let name = timeline["name"].as_str().unwrap();
        let mut sim = Sim {
            t0,
            namespace,
            timeline: name.to_owned(),
            policy: policy(&timeline["config"]),
            chat: Chat::default(),
            inputs: Vec::new(),
            names: HashMap::new(),
            stub: Stub::default(),
            watches: HashMap::new(),
        };
        let results: HashMap<u64, &Value> = timeline["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|result| (result["step"].as_u64().unwrap(), result))
            .collect();
        let ops = expand(timeline["ops"].as_array().unwrap());
        for (step, op) in ops.iter().enumerate() {
            steps += 1;
            let error = sim.apply(op).err();
            let actions = std::mem::take(&mut sim.chat.actions);
            let expected = results.get(&(step as u64));
            let none = Value::Null;
            let expected = expected.copied().unwrap_or(&none);
            assert_eq!(
                error.map(|error| match error {
                    PassError::Refused(code) => code.to_owned(),
                    PassError::Read => "read".to_owned(),
                }),
                s(&expected["error"]),
                "{name} step {step} ({}): error",
                op["op"]
            );
            let emits: Vec<&Emit> = actions
                .iter()
                .filter_map(|action| match action {
                    Action::Emit(emit) => Some(&**emit),
                    _ => None,
                })
                .collect();
            let expected_emits = expected["emitted"].as_array().cloned().unwrap_or_default();
            assert_eq!(
                emits.len(),
                expected_emits.len(),
                "{name} step {step} t={} ({}): emitted {:?} expected {}",
                op["t"],
                op["op"],
                emits
                    .iter()
                    .map(|emit| (emit.kind, &emit.text))
                    .collect::<Vec<_>>(),
                Value::Array(expected_emits.clone())
            );
            for (actual, expected) in emits.iter().zip(&expected_emits) {
                compare_emitted(name, step, actual, expected);
                emitted += 1;
            }
            let mut withdrawn: Vec<&str> = actions
                .iter()
                .filter_map(|action| match action {
                    Action::Withdraw(key) => Some(key.as_str()),
                    _ => None,
                })
                .collect();
            withdrawn.sort_unstable();
            let expected_withdrawn: Vec<&str> = expected["withdrawn"]
                .as_array()
                .map(|list| list.iter().map(|key| key.as_str().unwrap()).collect())
                .unwrap_or_default();
            assert_eq!(
                withdrawn, expected_withdrawn,
                "{name} step {step}: withdrawn"
            );
            let alerts: Vec<&str> = actions
                .iter()
                .filter_map(|action| match action {
                    Action::Alert(name) => Some(*name),
                    _ => None,
                })
                .collect();
            let expected_alerts: Vec<&str> = expected["alerts"]
                .as_array()
                .map(|list| list.iter().map(|key| key.as_str().unwrap()).collect())
                .unwrap_or_default();
            assert_eq!(alerts, expected_alerts, "{name} step {step}: alerts");
        }
    }
    assert!(
        steps > 5000 && emitted > 60,
        "{steps} steps, {emitted} outputs"
    );
}

#[test]
fn text_rules_match_python() {
    let fixture = fixture();
    let pure = &fixture["pure"];
    let table: Vec<Value> = pytext::fold_table()
        .iter()
        .map(|(c, folded)| json!([*c as u32, folded]))
        .collect();
    assert_eq!(Value::Array(table), pure["casefold"]);
    for case in pure["body"].as_array().unwrap() {
        assert_eq!(
            updates::body(case["text"].as_str()),
            s(&case["line"]),
            "{case}"
        );
    }
    for case in pure["digest"].as_array().unwrap() {
        assert_eq!(
            updates::digest(case["line"].as_str().unwrap()),
            case["digest"]
        );
    }
    for case in pure["complete"].as_array().unwrap() {
        assert_eq!(
            progress::complete_progress(case["text"].as_str()),
            case["complete"],
            "{case}"
        );
    }
    for case in pure["repeats"].as_array().unwrap() {
        let texts: Vec<String> = case["questions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|q| q.as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            questions::repeats_question(&texts, case["text"].as_str().unwrap()),
            case["repeats"],
            "{case}"
        );
    }
    for case in pure["normal"].as_array().unwrap() {
        assert_eq!(
            questions::normal(case["text"].as_str().unwrap()),
            case["normal"]
        );
    }
    for case in pure["event_time"].as_array().unwrap() {
        assert_eq!(
            run::event_time(case["value"].as_str()),
            case["at"].as_f64(),
            "{case}"
        );
    }
    let gaps: Vec<Option<f64>> = (0..8).map(activity::heartbeat_gap).collect();
    let expected: Vec<Option<f64>> = pure["heartbeat_gap"]
        .as_array()
        .unwrap()
        .iter()
        .map(Value::as_f64)
        .collect();
    assert_eq!(gaps, expected);
    for case in pure["identity"].as_array().unwrap() {
        let parsed = status(&case["status"]);
        assert_eq!(
            identity_json(&run::run_identity(Some(&parsed))),
            case["run_identity"],
            "{case}"
        );
        assert_eq!(
            identity_json(&run::observed_identity(
                parsed.run_id.as_deref(),
                Some(&parsed)
            )),
            case["observed"],
            "{case}"
        );
    }
    for case in pure["policy"].as_array().unwrap() {
        let config = &case["config"];
        let participants = config["participants"]
            .as_array()
            .is_some_and(|list| !list.is_empty());
        assert_eq!(
            Policy::deep_updates_default(config["deep_updates"].as_bool(), participants),
            case["deep_updates"],
            "{case}"
        );
        assert_eq!(
            Policy::scrubs_paths(config["owner_only_verified"] == true, participants),
            case["scrub_paths"],
            "{case}"
        );
    }
    for case in pure["route"].as_array().unwrap() {
        let data = &case["data"];
        let input = InputState {
            origin: s(&data["origin"]),
            role: s(&data["author"]["role"]),
            group_mirror: data["author"]["group_mirror"] == true,
            timer: data["timer"]
                .as_object()
                .is_some_and(|timer| !timer.is_empty()),
            ..InputState::default()
        };
        let route = input.update_route().map(|route| match route {
            state::Route::Input => "input",
            state::Route::Copy => "copy",
        });
        assert_eq!(route.map(str::to_owned), s(&case["route"]), "{case}");
    }
}

/// A Python int constant as JSON.
fn n(value: f64) -> Value {
    json!(value as i64)
}

#[test]
fn constants_match_the_pinned_modules() {
    let fixture = fixture();
    let constants = &fixture["pure"]["constants"];
    assert_eq!(
        constants["activity"],
        json!([
            n(activity::INTERVAL_S),
            n(activity::MISSING_RUN_INTERVAL_S),
            n(activity::SECOND_HEALTHY_AFTER_S),
            n(activity::POLL_GAP_S),
            activity::HEARTBEAT_GAPS_S.map(n),
            n(activity::HEARTBEAT_LATER_S),
            activity::HEARTBEAT_MAX,
            n(activity::HEARTBEAT_CHAT_SPACING_S),
            n(activity::LAG_ALERT_S),
            ledger::CHAT_FINAL_ROWS,
            n(activity::WAITING_CHECK_S),
            activity::WAITING_ROWS,
        ])
    );
    assert_eq!(
        constants["deep_updates"],
        json!([
            n(updates::FIRST_AFTER_S),
            n(updates::INTERVAL_S),
            updates::MAX_CHARS,
            updates::WORD_SLACK_CHARS,
            updates::PREFIX,
            n(updates::AFTER_STATUS_S),
            updates::DIGEST_LIMIT,
            updates::RUN_LIMIT,
            crate::whatsapp::egress::identity::DEEP_UPDATE.to_string(),
            updates::COPY_SOURCE_ID,
            updates::COPY_LABEL,
        ])
    );
    assert_eq!(
        constants["progress"],
        json!([
            n(progress::PROGRESS_INTERVAL_S),
            progress::PROGRESS_MAX_CHARS,
            progress::PROGRESS_LIMIT,
            n(progress::PROGRESS_HOLD_S),
            n(progress::PROGRESS_SETTLE_S),
        ])
    );
    assert_eq!(
        constants["questions"],
        json!([
            questions::QUESTION_PREFIX,
            questions::QUESTION_LABEL,
            questions::QUESTION_SCAN_LIMIT,
            questions::QUESTION_TEXT_LIMIT,
            questions::QUESTION_TEXT_CHARS,
            questions::REPEAT_SLACK_CHARS,
        ])
    );
}
