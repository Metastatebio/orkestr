use super::*;
use serde_json::{json, Value};

const FIXTURE: &str = include_str!(
    "../../../../../../checks/tests/contracts/whatsapp/v1/egress/acknowledgement.json"
);

fn fixture() -> Value {
    serde_json::from_str(FIXTURE).unwrap()
}

fn policy(value: &Value) -> Policy {
    Policy {
        since_ms: value["sinceMs"].as_i64().unwrap_or(0),
        text: value["text"].as_str().unwrap().to_owned(),
        queued_text: value["queuedText"].as_str().map(str::to_owned),
        language: value["language"].as_str().map(str::to_owned),
        forward_progress_updates: true,
    }
}

#[test]
fn texts_language_and_wording_match_the_pinned_relay() {
    let fixture = fixture();
    assert_eq!(fixture["fallbackMs"], FALLBACK_MS);
    for (lang, active, queued) in TEXTS {
        assert_eq!(fixture["texts"][lang]["text"], active);
        assert_eq!(fixture["texts"][lang]["queuedText"], queued);
    }
    for case in fixture["language"].as_array().unwrap() {
        let text = case["text"].as_str().unwrap();
        assert_eq!(json!(detect_language(text)), case["detected"], "{text:?}");
    }
    let policies: Vec<Policy> = fixture["policies"]
        .as_array()
        .unwrap()
        .iter()
        .map(policy)
        .collect();
    for case in fixture["wording"].as_array().unwrap() {
        let policy = &policies[case["policy"].as_u64().unwrap() as usize];
        let group = Group {
            language: case["groupLanguage"].as_str().map(str::to_owned),
            ..Group::default()
        };
        let lang = language(case["body"].as_str().unwrap(), &group, policy);
        assert_eq!(lang, case["lang"], "{case}");
        assert_eq!(
            text(policy, lang, Activity::Active),
            case["active"],
            "{case}"
        );
        assert_eq!(
            text(policy, lang, Activity::Queued),
            case["queued"],
            "{case}"
        );
    }
}

#[test]
fn configuration_refusals_match_the_pinned_relay() {
    for case in fixture()["config"].as_array().unwrap() {
        let mut value = case["policy"].clone();
        value["sinceMs"] = json!(0);
        assert_eq!(
            json!(validate(&policy(&value)).err()),
            case["error"],
            "{}",
            case["name"]
        );
    }
}

/// The input state the relay's activity read reports for one scripted case.
fn input_state(case: &Value, now: i64) -> InputState {
    let answer = &case["answer"];
    let own = case["own"].as_str().unwrap();
    let mut state = InputState {
        no_reply: own == "no_reply",
        delivered: own == "delivered",
        ..InputState::default()
    };
    let scoped = answer["ok"] == true
        && answer["publicThreadId"].as_str().unwrap_or("thread-1") == "thread-1"
        && answer["publicMessageId"].as_str().unwrap_or("msg-1") == "msg-1";
    if !scoped {
        return state;
    }
    state.answer_ready = answer["fastReady"] == true || answer["finalReady"] == true;
    state.queued = answer["supported"] == true && answer["phase"] == "queued";
    let age = answer["observedAtMs"].as_i64().map(|at| now - at);
    state.running = answer["active"] == true && age.is_some_and(|age| (0..=5000).contains(&age));
    state
}

#[test]
fn activity_follows_the_relay_order() {
    const NOW: i64 = 1_800_000_000_000;
    for case in fixture()["activity"].as_array().unwrap() {
        let expected = &case["result"];
        let expected = if expected["covered"] == true {
            Activity::Covered
        } else if expected["queued"] == true {
            Activity::Queued
        } else if expected["active"] == true {
            Activity::Active
        } else {
            Activity::Idle
        };
        assert_eq!(activity(input_state(case, NOW)), expected, "{case}");
    }
}

/// Scripted Core evidence of one timeline.
struct Timeline<'a> {
    scenario: &'a Value,
    start: i64,
    clock: i64,
    sent: HashSet<String>,
    events: Vec<Value>,
}

impl Evidence for Timeline<'_> {
    fn covered(&mut self, _: &Input) -> bool {
        false
    }

    fn acknowledged(&mut self, input: &Input) -> bool {
        self.sent.contains(&input.id)
    }

    fn activity(&mut self, input: &Input) -> Activity {
        let mut value = Activity::Idle;
        let mut label = "idle";
        for step in self.scenario["activity"][&input.id]
            .as_array()
            .into_iter()
            .flatten()
        {
            if self.clock - self.start >= step["from"].as_i64().unwrap() {
                (value, label) = match step["value"].as_str() {
                    Some("covered") => (Activity::Covered, "covered"),
                    Some("queued") => (Activity::Queued, "queued"),
                    Some("active") => (Activity::Active, "active"),
                    _ => (Activity::Idle, "idle"),
                };
            }
        }
        self.events
            .push(json!({"at": self.clock - self.start, "check": input.id, "value": label}));
        value
    }
}

fn replay(scenario: &Value) -> Vec<Value> {
    let start = scenario["start"].as_i64().unwrap();
    let mut policy = policy(&{
        let mut value = scenario["policy"].clone();
        value["sinceMs"] = scenario["sinceMs"].clone();
        value
    });
    policy.forward_progress_updates = scenario["forwardProgressUpdates"] != false;
    let groups: Vec<(String, Group)> = scenario["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|group| {
            (
                group["chatId"].as_str().unwrap().to_owned(),
                Group {
                    deterministic: group["deterministicAcknowledgement"] == true,
                    forward_progress_updates: group["forwardProgressUpdates"].as_bool(),
                    language: group["language"].as_str().map(str::to_owned),
                },
            )
        })
        .collect();
    let inputs: Vec<(Input, Group)> = scenario["inputs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|input| {
            let group = groups
                .iter()
                .find(|(chat, _)| chat == input["chat"].as_str().unwrap())
                .map(|(_, group)| group.clone())
                .unwrap_or_default();
            (
                Input {
                    id: input["id"].as_str().unwrap().to_owned(),
                    created_ms: start + input["at"].as_i64().unwrap(),
                    body: input["body"].as_str().unwrap().to_owned(),
                    owner_authored: input["owner"] == true,
                },
                group,
            )
        })
        .collect();
    let mut marks: Vec<(i64, String)> = scenario["marks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|mark| {
            (
                mark["at"].as_i64().unwrap(),
                mark["id"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    marks.reverse();
    let mut failures = scenario["sendFailures"].as_u64().unwrap_or(0);
    let mut acks = Acknowledgements::default();
    let mut evidence = Timeline {
        scenario,
        start,
        clock: start,
        sent: HashSet::new(),
        events: Vec::new(),
    };
    let until = start + scenario["until"].as_i64().unwrap();
    let mut last_armed: Option<Vec<i64>> = None;
    let mut tick = start;
    while tick <= until {
        while let Some((id, at)) = acks.next_due(tick) {
            evidence.clock = at;
            let (input, group) = inputs.iter().find(|(input, _)| input.id == id).unwrap();
            if let Some(ack) = acks.fire(at, input, group, &policy, &mut evidence) {
                assert_eq!(ack.output().export_id, identity(&input.id));
                assert_eq!(ack.output().parts, vec![ack.text.clone()]);
                evidence.events.push(json!({
                    "at": at - start, "send": ack.input, "text": ack.text, "requestIsKey": true,
                }));
                if failures > 0 {
                    failures -= 1;
                } else {
                    evidence.sent.insert(ack.input);
                }
            }
        }
        evidence.clock = tick;
        while marks.last().is_some_and(|(at, _)| *at <= tick - start) {
            let (_, id) = marks.pop().unwrap();
            evidence
                .events
                .push(json!({"at": tick - start, "mark": id}));
            acks.mark(&id);
        }
        acks.schedule(tick, &inputs, &policy, &mut evidence);
        let armed: Vec<i64> = acks.timers().iter().map(|at| at - start).collect();
        if last_armed.as_ref() != Some(&armed) {
            evidence
                .events
                .push(json!({"at": tick - start, "armed": armed}));
            last_armed = Some(armed);
        }
        tick += 3000;
    }
    evidence.events
}

#[test]
fn timing_matches_the_pinned_relay_scheduler() {
    let fixture = fixture();
    let cases = fixture["timing"].as_array().unwrap();
    assert!(cases.len() >= 18);
    for case in cases {
        assert_eq!(
            Value::Array(replay(case)),
            case["events"],
            "{}",
            case["name"]
        );
    }
}
