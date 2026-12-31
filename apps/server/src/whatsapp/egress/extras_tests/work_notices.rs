use super::*;
use serde_json::json;

const FIXTURE: &str =
    include_str!("../../../../../../checks/tests/contracts/whatsapp/v1/egress/work_notices.json");

fn page(conversation: &str, rows: &Value) -> Value {
    json!({"conversation_id": conversation, "rows": rows})
}

fn notice_json(notice: &Notice) -> Value {
    json!({
        "export_id": notice.export_id.to_string(),
        "parent": notice.parent,
        "text": notice.text,
        "deadline_ms": notice.deadline_ms(),
        "issued": notice.issued,
        "until": notice.until,
        "running": notice.running,
        "observed": notice.observed,
        "states": notice.states,
        "source_timer_id": "work-status",
    })
}

/// Numbers compare by value: Python writes `1800000000.0` for a float.
fn same(actual: &Value, expected: &Value) -> bool {
    match (actual, expected) {
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len() && a.iter().all(|(k, v)| b.get(k).is_some_and(|w| same(v, w)))
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(v, w)| same(v, w))
        }
        _ => actual == expected,
    }
}

fn replay(scenario: &Value, conversation: &str, t0: f64) -> Vec<Value> {
    let mut model = WorkNotices::default();
    let mut notices: Vec<Uuid> = Vec::new();
    let mut posts: Vec<(String, i64)> = Vec::new();
    let mut results = Vec::new();
    for (step, expected) in scenario["steps"]
        .as_array()
        .unwrap()
        .iter()
        .zip(scenario["expect"].as_array().unwrap())
    {
        let now = t0 + step["at"].as_f64().unwrap();
        let result = match step["op"].as_str().unwrap() {
            "observe" => match validate(&page(conversation, &step["rows"]), conversation, now) {
                Err(InvalidPage) => {
                    json!({"error": expected["error"].clone(), "notice": null, "withdrawn": []})
                }
                Ok(rows) => {
                    let slot = Slot {
                        free: step["free"] == true,
                        answer_in_transit: step["transit"] == true,
                    };
                    let pass = model.observe(now, rows.as_deref(), slot);
                    if let Some(notice) = &pass.notice {
                        notices.push(notice.export_id);
                        assert_eq!(notice.output().parts, vec![notice.text.clone()]);
                    }
                    json!({
                        "error": null,
                        "notice": pass.notice.as_ref().map(notice_json),
                        "withdrawn": pass.withdrawn.iter().map(Uuid::to_string).collect::<Vec<_>>(),
                    })
                }
            },
            "post" => {
                let key = step["key"].as_str().unwrap();
                posts.push((key.to_owned(), background_deadline_ms(key)));
                json!({"deadline_ms": background_deadline_ms(key), "source_timer_id": "work-status"})
            }
            "admit" => {
                let index = step["notice"].as_u64().unwrap() as usize;
                let live = &expected["live"];
                let rows = validate(&page(conversation, live), conversation, now).unwrap();
                let shift = step["deadline_shift"].as_i64().unwrap();
                let enabled = step["enabled"] == true;
                let admitted = if scenario["background"] == true {
                    let (key, deadline) = &posts[index];
                    admit_background_post(now, key, deadline + shift, rows.is_some(), enabled)
                } else {
                    let export = notices[index];
                    let deadline = model.notice(export).unwrap().deadline_ms() + shift;
                    model.admit(now, export, deadline, rows.as_deref(), enabled)
                };
                json!({"admitted": admitted, "live": live})
            }
            "ack" => {
                let export = notices[step["notice"].as_u64().unwrap() as usize];
                let ids = step["ids"] == true;
                let receipt = match step["outcome"].as_str().unwrap() {
                    "delivered" => Receipt::Delivered {
                        at: step["stamp"]
                            .as_f64()
                            .filter(|_| ids)
                            .map(|stamp| t0 + stamp),
                    },
                    "uncertain" => Receipt::Uncertain,
                    _ => Receipt::NotSent,
                };
                model.receipt(export, receipt, ids);
                json!({"ack": "ok"})
            }
            other => panic!("unknown step {other}"),
        };
        results.push(result);
    }
    results
}

#[test]
fn matches_the_pinned_adapter_work_notices() {
    let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
    let conversation = fixture["conversation"].as_str().unwrap();
    let t0 = fixture["t0"].as_f64().unwrap();
    let scenarios = fixture["scenarios"].as_array().unwrap();
    assert!(scenarios.len() >= 19);
    for scenario in scenarios {
        let actual = Value::Array(replay(scenario, conversation, t0));
        assert!(
            same(&actual, &scenario["expect"]),
            "{}\n  expected {}\n  actual   {}",
            scenario["name"],
            scenario["expect"],
            actual
        );
    }
}

#[test]
fn signature_matches_python_json_dumps() {
    let row = Row {
        task: "7a5c0000-0000-4000-8000-000000000001".into(),
        state: "verified".into(),
        title: "\u{dc}n\u{ef} \"q\" \\ \u{1f680}".into(),
        actor: None,
        detail: Some("x".into()),
        result: None,
        progress_ms: Some(5),
        expires_ms: Some(9),
    };
    // python3 -c 'import json,hashlib;print(hashlib.sha256(json.dumps(["verified","Ünï \"q\" \\ 🚀",None,"x",5]).encode()).hexdigest())'
    let mut json = String::new();
    py_json_string(&row.title, &mut json);
    assert_eq!(json, "\"\\u00dcn\\u00ef \\\"q\\\" \\\\ \\ud83d\\ude80\"");
    assert_eq!(
        signature(&row),
        "f66523ac84158c22b8342cab103776613726be23e9d468767e79ee654070f8d9"
    );
    assert_eq!(
        background_issued(
            "codex-coordinator-background-1800000000-0123456789abcdef0123456789abcdef"
        ),
        1_800_000_000
    );
    assert_eq!(
        background_issued(
            "codex-coordinator-background-1800000000-0123456789ABCDEF0123456789abcdef"
        ),
        0
    );
}
