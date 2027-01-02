//! Accepted answers decide like the pinned adapter, and a Core-owned
//! binding queues them once while an adapter-served binding queues nothing.
use super::fixture::Case;
use orkestr_v2_application::IntakeStore;
use orkestr_v2_contracts::{AttachmentReference, MessageInput};
use orkestr_v2_server::whatsapp_egress::{
    adapter_exports::{scrub, ExportIdentity},
    identity,
    observer::{
        self,
        answers::{self, Emit},
        replay::{canonical, key, ReplayView},
        store_view::StoreView,
        Action, BindingPolicy, CoreAction, EgressLedger, ObserverError, ObserverState, Pass,
    },
    producer::Output,
    reply_files,
    sources::{self, RelaySettings},
};
use orkestr_v2_server::whatsapp_rendering::DebugFooter;
use orkestr_v2_store_sqlite::whatsapp_egress::{EgressRecord, SendScope};
use serde_json::{json, Value};
use sqlx::{sqlite::SqliteConnectOptions, Connection, SqliteConnection};

const FIXTURE: &str =
    include_str!("../../../../../checks/tests/contracts/whatsapp/v1/egress/answers.json");

pub(super) fn relay() -> RelaySettings {
    RelaySettings {
        reply_prefix: "fixture:".into(),
        limit: 40_000,
        append_debug_footer: false,
        footer_suppressed: false,
    }
}

pub(super) fn send_scope(scope: &orkestr_v2_contracts::whatsapp_transport::Scope) -> SendScope {
    SendScope {
        binding_id: scope.binding_id.as_str().into(),
        account_id: scope.account_id.as_str().into(),
        chat_id: scope.chat_id.as_str().into(),
        chat_kind: "group".into(),
    }
}

pub(super) fn binding<'a>(
    c: &'a Case,
    scope: SendScope,
    policy: BindingPolicy,
    goals: Option<&str>,
) -> observer::Binding<'a> {
    let audience = policy.audience();
    observer::Binding {
        sources: sources::Binding {
            store: &c.store,
            producer_store: &c.bound,
            credential: &c.token,
            producer: &c.producer,
            scope,
            owner: c.owner.clone(),
            conversation: c.conversation.clone(),
            audience,
            routine: goals.is_some(),
            goals: sources::GoalsLine::Fixed(goals.map(|line| scrub(line, audience))),
            relay: policy.relay.clone(),
            footer: DebugFooter::default(),
            attachment_export: None,
            work_notices: false,
        },
        policy,
        export_root: None,
    }
}

fn identity_json(identity: &ExportIdentity) -> Value {
    let mut map = serde_json::Map::new();
    for (key, value) in [
        ("provider", &identity.provider),
        ("model", &identity.model),
        (
            "observedReasoningEffort",
            &identity.observed_reasoning_effort,
        ),
        ("layer", &identity.layer),
        ("identitySource", &identity.identity_source),
    ] {
        if let Some(value) = value {
            map.insert(key.into(), value.clone().into());
        }
    }
    Value::Object(map)
}

/// The fixture's export record of one emit.
fn export_json(emit: &Emit) -> Option<Value> {
    match emit {
        Emit::Pseudo { export, files, .. } => Some(json!({
            "attachments": files.iter().map(|f| f.reference_id.to_string()).collect::<Vec<_>>(),
            "id": export.id.to_string(),
            "identity": identity_json(&export.identity),
            "kind": if export.notice { json!("notice") } else { Value::Null },
            "parent": {
                "label": export.parent.label,
                "post_author": export.parent.post_author,
                "remote_id": export.parent.remote_id.to_string(),
                "timer": true,
                "timer_source_id": export.parent.timer_source_id,
            },
            "source": export.source,
            "text": export.text,
        })),
        Emit::Route {
            text,
            identity,
            files,
            ..
        } => Some(json!({
            "attachments": files.iter().map(|f| f.reference_id.to_string()).collect::<Vec<_>>(),
            "identity": identity_json(identity),
            "kind": Value::Null,
            "parent": {"label": null, "post_author": null, "remote_id": null, "timer": false,
                       "timer_source_id": null},
            "source": "rust-v2-pilot",
            "text": text,
        })),
        _ => None,
    }
}

fn sorted(mut values: Vec<Value>) -> Vec<Value> {
    values.sort_by_key(|value| value.to_string());
    values
}

async fn run_op<V: observer::CoreView>(
    op: &str,
    pass: &Pass<'_, V>,
    state: &mut answers::State,
) -> Result<Vec<Emit>, ObserverError> {
    match op {
        "inputs" => answers::inputs::drive_inputs(pass, state).await,
        "timers" => answers::timers::discover(pass, state).await,
        "web" => answers::web::discover(pass, state).await,
        "drive_web" => answers::web::drive(pass, state).await,
        "drive_timers" => answers::timers::drive(pass, state).await,
        other => panic!("unknown op {other}"),
    }
}

/// The script with the file markers taken off its reply-settings texts: the
/// adapter sends them along to be rendered, Core sets them aside first.
fn without_markers(script: &Value) -> Value {
    const RENDER: &str = "POST /settings/render ";
    let clean = |text: &Value| json!(reply_files::set_aside(text.as_str().unwrap()).0);
    let mut out = serde_json::Map::new();
    for (key, entry) in script.as_object().unwrap() {
        let (mut key, mut entry) = (key.clone(), entry.clone());
        if entry["body"]["text"].is_string() {
            if let Some(Ok(mut body)) = key.strip_prefix(RENDER).map(serde_json::from_str::<Value>)
            {
                body["text"] = clean(&body["text"]);
                entry["body"]["text"] = clean(&entry["body"]["text"]);
                key = format!("{RENDER}{}", canonical(&body));
            }
        }
        out.insert(key, entry);
    }
    Value::Object(out)
}

#[tokio::test]
async fn answers_match_the_pinned_adapter() {
    let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
    let c = Case::new(true).await;
    let scope = send_scope(&c.provision_whatsapp().await);
    c.export_attachment_with_ids(
        "0b0b0b0b-0000-4000-8000-000000000001".parse().unwrap(),
        "0b0b0b0b-0000-4000-8000-000000000002".parse().unwrap(),
    )
    .await;
    let goals = fixture["goals_line"].as_str().unwrap();
    let mut checked = 0;
    for case in fixture["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let policy_doc = &case["policy"];
        let mut policy =
            BindingPolicy::new(relay(), policy_doc["switched_sequence"].as_i64().unwrap());
        policy.attachments = policy_doc["attachments"].as_bool().unwrap();
        policy.progress_updates = policy_doc["progress_updates"] == true;
        policy.owner_only_verified = !policy_doc["scrub_paths"].as_bool().unwrap();
        let routine = policy_doc["routine"].as_bool().unwrap();
        let mut binding = binding(&c, scope.clone(), policy, routine.then_some(goals));
        binding.export_root = Some(&c.root);
        let ledger = EgressLedger::default();
        let mut state = answers::State::default();
        for (index, step) in case["steps"].as_array().unwrap().iter().enumerate() {
            let view = ReplayView::from_script(&without_markers(&step["script"]));
            let now_ms = step["now_ms"].as_i64().unwrap();
            let pass = Pass {
                binding: &binding,
                view: &view,
                ledger: &ledger,
                now_ms,
                monotonic_ms: now_ms,
            };
            let mut emits = Vec::new();
            let mut decisions = Vec::new();
            for op in step["ops"].as_array().unwrap() {
                let op = op.as_str().unwrap();
                match run_op(op, &pass, &mut state).await {
                    Ok(out) => emits.extend(out),
                    Err(ObserverError::Refused(_)) => {
                        decisions.push(json!({"op": op, "error": "Refused"}))
                    }
                    Err(_) => decisions.push(json!({"op": op, "error": "ClientError"})),
                }
            }
            let mut accepts = Vec::new();
            for emit in &emits {
                match emit {
                    Emit::Decide {
                        subject, reason, ..
                    } => decisions.push(json!({"subject": subject, "reason": reason})),
                    Emit::Core(CoreAction::Accept {
                        run_id,
                        completion_event_id,
                        expected_revision,
                    }) => accepts.push(json!({"run_id": run_id,
                        "completion_event_id": completion_event_id,
                        "expected_revision": expected_revision})),
                    _ => {}
                }
            }
            let exports: Vec<Value> = emits.iter().filter_map(export_json).collect();
            let expected: Vec<Value> = step["exports"]
                .as_array()
                .unwrap()
                .iter()
                .map(|export| {
                    let mut export = export.clone();
                    if export["parent"]["timer"] == false {
                        // Core keys a person's answer by the Core message.
                        export.as_object_mut().unwrap().remove("id");
                    }
                    export
                })
                .collect();
            let context = format!("{name} step {index}");
            assert_eq!(sorted(exports), sorted(expected), "{context}: exports");
            assert_eq!(
                sorted(decisions),
                sorted(step["decisions"].as_array().unwrap().clone()),
                "{context}: decisions"
            );
            assert_eq!(
                accepts,
                step["accepts"].as_array().unwrap().clone(),
                "{context}: accepts"
            );
            checked += 1;
        }
    }
    assert!(checked > 60, "{checked} steps replayed");
    c.cleanup().await;
}

/// More messages than one pass reads: the next pass goes on at once, so an
/// answer behind them does not wait for the next change in the chat.
#[tokio::test]
async fn a_long_history_is_read_without_waiting_for_a_change() {
    let c = Case::new(true).await;
    let scope = send_scope(&c.provision_whatsapp().await);
    let binding = binding(&c, scope, BindingPolicy::new(relay(), 10), None);
    let mut script = json!({});
    for page in 0..5_i64 {
        let after = 10 + 50 * page;
        let messages: Vec<Value> = (after + 1..=after + 50)
            .map(|n| json!({"message_id": n.to_string(), "sequence": n, "origin": "timer", "text": "x"}))
            .collect();
        script[format!("GET ?after={after}&limit=50")] = json!({"body": {"last_sequence": 260,
            "next_cursor": (page < 4).then_some(after + 50), "messages": messages}});
    }
    let view = ReplayView::from_script(&script);
    let ledger = EgressLedger::from_records(Vec::new());
    let mut state = answers::State::default();
    for (cursor, behind) in [(210, true), (260, false)] {
        let pass = Pass {
            binding: &binding,
            view: &view,
            ledger: &ledger,
            now_ms: 1_800_000_000_000,
            monotonic_ms: 0,
        };
        answers::web::discover(&pass, &mut state).await.unwrap();
        assert_eq!(state.web_cursor, Some(cursor));
        assert_eq!(std::mem::take(&mut state.behind), behind);
    }
    c.cleanup().await;
}

/// 150 messages that joined other turns cost a pass no read each once they are
/// known, and only a pass that got further is followed by the next at once.
#[tokio::test]
async fn many_awaited_messages_stay_cheap_and_never_spin() {
    let c = Case::new(true).await;
    let scope = send_scope(&c.provision_whatsapp().await);
    let mut policy = BindingPolicy::new(relay(), 10);
    policy.owner_only_verified = true;
    let binding = binding(&c, scope, policy, None);
    let id = |n: i64| format!("7a0e0c1a-0000-4000-8000-{n:012}");
    let journal: Vec<Value> = (11..=3010)
        .map(|n| {
            json!({"sequence": n, "event_id": id(n), "schema_version": 8,
                "payload_ref_or_safe_payload": {"kind": "message_accepted", "message_id": id(n)}})
        })
        .collect();
    let messages: Vec<Value> = (11..=160)
        .map(|n| {
            json!({"message_id": id(n), "sequence": n, "actor_kind": "owner", "origin": "api",
                "text": "Joined another turn."})
        })
        .collect();
    let mut script = json!({
        "GET /whatsapp-inputs?after_sequence=10&limit=500": {"body": {"inputs": []}},
        "GET /window": {"body": {"state": "active"}},
        // The first read of the oldest message fails, twice.
        "GET /events?after=10&limit=1": [{"status": 503}, {"status": 503}, {"body": [journal[0]]}],
        "__journal__": journal,
    });
    for (n, page) in messages.chunks(50).enumerate() {
        let after = 10 + 50 * n as i64;
        let next = (n < 2).then_some(after + 50);
        script[format!("GET ?after={after}&limit=50")] =
            json!({"body": {"last_sequence": 3010, "next_cursor": next, "messages": page}});
    }
    script["GET ?after=160&limit=50"] =
        json!({"body": {"last_sequence": 3010, "next_cursor": null, "messages": []}});
    let view = ReplayView::from_script(&script);
    let ledger = EgressLedger::from_records(Vec::new());
    let mut state = answers::State::default();
    let mut reads = Vec::new();
    for pass_no in 0..6_i64 {
        let now_ms = 1_800_000_000_000 + pass_no * 130_000;
        let pass = Pass {
            binding: &binding,
            view: &view,
            ledger: &ledger,
            now_ms,
            monotonic_ms: now_ms,
        };
        answers::web::discover(&pass, &mut state).await.unwrap();
        let before = view.log().len();
        state.errors.clear();
        answers::web::drive(&pass, &mut state).await.unwrap();
        reads.push((
            view.log().len() - before,
            std::mem::take(&mut state.behind),
            state.errors.len(),
        ));
    }
    println!("reads, at once again, failed: {reads:?}");
    assert_eq!(state.watches.len(), 150);
    // Every message is looked up once; a page of the journal is one read.
    assert_eq!(reads[0], (150 + 20, false, 1), "{reads:?}");
    assert_eq!(reads[1], (1 + 20, false, 1), "{reads:?}");
    // The oldest message is read at last: on to the end of the journal.
    assert_eq!(reads[2], (1 + 20, true, 0), "{reads:?}");
    // Then one look at the journal and one at the window for all of them.
    assert!(reads[3].0 <= 12 && !reads[3].1, "{reads:?}");
    assert_eq!(reads[4..], [(2, false, 0); 2], "{reads:?}");
    c.cleanup().await;
}

/// 2026-12-23: a task continued after an update wrote 32
/// updates and the chat got three; its answer was awaited for five hours.
#[tokio::test]
async fn a_long_continuation_keeps_reporting_and_its_late_answer_arrives() {
    let c = Case::new(true).await;
    let scope = send_scope(&c.provision_whatsapp().await);
    let mut policy = BindingPolicy::new(relay(), 10);
    policy.owner_only_verified = true;
    policy.progress_updates = true;
    let binding = binding(&c, scope, policy, None);
    let mut records: Vec<EgressRecord> = Vec::new();
    let mut replaced = 0;
    let message = "7a0e0c1a-0000-4000-8000-000000000031";
    let event = "e0e0e0e0-0000-4000-8000-000000000011";
    let run = "a6a6a6a6-0000-4000-8000-000000000001";
    let mut state = answers::State::default();
    let (mut notes, mut answer) = (Vec::new(), Vec::new());
    // Six hours in passes 10 seconds apart; the run writes something new
    // every minute. Core restarts in hour three, right after a note, and the
    // sender is gone from hour four on.
    let mut restarted = false;
    for pass_no in 0..=2160_i64 {
        let done = pass_no == 2160;
        let step = pass_no / 6;
        let payload = format!("b6b6b6b6-0000-4000-8000-{step:012}");
        let text = format!("Step {step} is finished.");
        if step > 180 && !restarted && notes.last() == Some(&step) {
            state = answers::State::default();
            restarted = true;
        }
        let ledger = EgressLedger::from_records(records.clone());
        let mut journal = vec![
            json!({"sequence": 11, "event_id": event, "schema_version": 8,
             "payload_ref_or_safe_payload": {"kind": "message_accepted", "message_id": message}}),
            json!({"sequence": 12, "source_message_id": message, "source_event_id": event, "schema_version": 8,
             "payload_ref_or_safe_payload": {"kind": "provider_observed", "run_id": run}}),
        ];
        journal.extend((0..=step).map(|n| {
            json!({"sequence": 13 + n, "source_message_id": message, "source_event_id": event,
                "schema_version": 8, "payload_ref_or_safe_payload": {"kind": "provider_observed",
                    "run_id": run, "observation": {"kind": "progress",
                        "payload_id": format!("b6b6b6b6-0000-4000-8000-{n:012}")}}})
        }));
        let view = ReplayView::from_script(&json!({
            "GET ?after=10&limit=50": {"body": {"last_sequence": 12, "next_cursor": null, "messages": [
                {"message_id": message, "sequence": 11, "actor_kind": "owner", "origin": "api",
                 "text": "Orkestr update is finished. Continue your task."}]}},
            "GET ?after=11&limit=50": {"body": {"last_sequence": 12, "next_cursor": null, "messages": []}},
            "GET /whatsapp-inputs?after_sequence=10&limit=500": {"body": {"inputs": []}},
            (format!("GET /execution?run_id={run}")): {"body": {"run_id": run, "revision": pass_no + 1,
                "phase": if done { "completed" } else { "running" },
                "progress": {"payload_id": payload}, "models": {"provider": "codex"}}},
            (format!("GET /payloads/{payload}")): {"body": {"run_id": run, "payload_id": payload, "text": text}},
            "GET /accepted-results?after_sequence=11&limit=50": {"body": {"next_after_sequence": null, "results": [
                {"run_id": run, "payload_id": payload, "payload_removed": false, "acceptance_sequence": 13,
                 "acceptance_event_id": "acce0000-0000-4000-8000-000000000001",
                 "completion_event_id": "c0de0000-0000-4000-8000-000000000001"}]}},
            "POST /settings/render *": {"body": {"outcome": "deliver", "settings_revision": 1, "text": text}},
            "POST /ledger/whatsapp-footer *": {"body": {"footer": null}},
            "__journal__": journal,
        }));
        let now_ms = 1_800_000_000_000 + pass_no * 10_000;
        let pass = Pass {
            binding: &binding,
            view: &view,
            ledger: &ledger,
            now_ms,
            monotonic_ms: now_ms,
        };
        answers::web::discover(&pass, &mut state).await.unwrap();
        for emit in answers::web::drive(&pass, &mut state).await.unwrap() {
            let (kind, export) = match emit {
                Emit::Pseudo { kind, export, .. } => (kind, export),
                Emit::Replace(effects) => {
                    for record in &mut records {
                        if effects.contains(&record.effect) {
                            assert_eq!(record.state, "queued");
                            record.state = "refused".into();
                            replaced += 1;
                        }
                    }
                    continue;
                }
                other => panic!("{other:?}"),
            };
            let online = step < 240;
            records.push(EgressRecord {
                send_id: format!("send-{}", records.len()),
                sequence: records.len() as i64 + 1,
                effect: format!("whatsapp-egress:{}:{}", kind.id, export.id),
                kind: Some(kind.id.to_owned()),
                identity: Some(export.id.to_string()),
                source_namespace: "ns".into(),
                source_identity: "id".into(),
                part_index: 0,
                output_parts: None,
                state: if online { "sent" } else { "queued" }.into(),
                created_ms: now_ms,
                updated_ms: now_ms,
                attempted: online,
                accepted_ms: online.then_some(now_ms),
                delivered_ms: None,
            });
            match kind.id {
                "web_progress" => {
                    // The newest or the one before it: never a backlog.
                    let newest = [step, step - 1].map(|n| format!("Step {n} is finished."));
                    assert!(newest.contains(&export.text), "{step}: {}", export.text);
                    notes.push(step);
                }
                "web_answer" => answer.push(export.text),
                other => panic!("{other}"),
            }
        }
    }
    assert_eq!(answer, ["Step 360 is finished."]);
    assert!(restarted && state.watches.is_empty());
    // Of the notes of the last two hours only the newest one still waits.
    assert!(replaced >= 9, "{replaced}");
    let queued = records.iter().filter(|record| record.state == "queued");
    assert_eq!(queued.count(), 2, "the newest note and the answer");
    // Three early notes, then the newest about every ten minutes.
    assert!((30..=38).contains(&notes.len()), "{notes:?}");
    assert!(notes[2] < 10, "{notes:?}");
    assert!(
        notes[2..]
            .windows(2)
            .all(|pair| (10..=11).contains(&(pair[1] - pair[0]))),
        "{notes:?}"
    );
    c.cleanup().await;
}

pub(super) async fn sends(c: &Case) -> Vec<(String, String)> {
    let mut db = SqliteConnection::connect_with(
        &SqliteConnectOptions::new().filename(c.root.join("core.sqlite3")),
    )
    .await
    .unwrap();
    let rows = sqlx::query_as(
        "SELECT source_effect_id,json_extract(action_json,'$.text') FROM whatsapp_sends ORDER BY sequence",
    )
    .fetch_all(&mut db)
    .await
    .unwrap();
    db.close().await.unwrap();
    rows
}

/// Core's reads for one person's WhatsApp input whose Deep run was accepted:
/// its `answer`, and what the reply settings make of it.
pub(super) fn accepted_input(view: &ReplayView, message: &str, answer: &str, rendered: &str) {
    let event = "e0e0e0e0-0000-4000-8000-000000000011";
    let run = "a4a4a4a4-0000-4000-8000-000000000001";
    let payload = "b4b4b4b4-0000-4000-8000-000000000001";
    for limit in [50, 100] {
        for after in [0, 11] {
            let inputs = if after == 0 {
                json!([{"message_id": message, "event_id": event, "sequence": 11,
                    "author_role": "owner", "observed_at_ms": 1_800_000_000_000_i64}])
            } else {
                json!([])
            };
            view.push(
                key(
                    "GET",
                    "/whatsapp-inputs",
                    &[
                        ("after_sequence", after.to_string()),
                        ("limit", limit.to_string()),
                    ],
                    None,
                ),
                200,
                json!({"inputs": inputs}),
            );
        }
    }
    view.push(
        key(
            "GET",
            "/timer-inputs",
            &[("after_sequence", "0".into()), ("limit", "50".into())],
            None,
        ),
        200,
        json!({"inputs": []}),
    );
    view.push(
        key("GET", "", &[("after", "10".into()), ("limit", "1".into())], None),
        200,
        json!({"messages": [{"message_id": message, "sequence": 11, "text": "Question from WhatsApp"}],
               "last_sequence": 12}),
    );
    view.push(key("GET", "/window", &[], None), 204, Value::Null);
    let journal = [
        json!({"sequence": 12, "source_message_id": message, "source_event_id": event,
        "schema_version": 8, "payload_ref_or_safe_payload": {"kind": "provider_observed", "run_id": run}}),
    ];
    for after in [10, 12] {
        let events: Vec<Value> = journal
            .iter()
            .filter(|e| e["sequence"].as_i64() > Some(after))
            .cloned()
            .collect();
        view.push(
            key(
                "GET",
                "/events",
                &[("after", after.to_string()), ("limit", "100".into())],
                None,
            ),
            200,
            Value::Array(events),
        );
    }
    view.push(
        key("GET", "/execution", &[("run_id", run.into())], None),
        200,
        json!({"run_id": run, "phase": "completed",
               "models": {"provider": "codex", "actual_model": "gpt-6.1-sol"}}),
    );
    view.push(
        key(
            "GET",
            "/accepted-results",
            &[("after_sequence", "11".into()), ("limit", "50".into())],
            None,
        ),
        200,
        json!({"results": [{"run_id": run, "payload_id": payload, "payload_removed": false,
            "acceptance_event_id": "acce0000-0000-4000-8000-000000000001",
            "completion_event_id": "c0de0000-0000-4000-8000-000000000001"}],
            "next_after_sequence": null}),
    );
    view.push(
        key("GET", &format!("/payloads/{payload}"), &[], None),
        200,
        json!({"run_id": run, "payload_id": payload, "text": answer}),
    );
    view.push(
        "POST /settings/render *".into(),
        200,
        json!({"outcome": "deliver", "text": rendered, "settings_revision": 1}),
    );
    view.push(
        "POST /ledger/whatsapp-footer *".into(),
        200,
        json!({"footer": null}),
    );
    for after in [0, 11] {
        view.push(
            key(
                "GET",
                "/timer-inputs",
                &[
                    ("after_sequence", after.to_string()),
                    ("include", "ledger".into()),
                    ("limit", "50".into()),
                ],
                None,
            ),
            200,
            json!({"inputs": []}),
        );
    }
    view.push(
        key(
            "GET",
            "",
            &[("after", "0".into()), ("limit", "50".into())],
            None,
        ),
        200,
        json!({"messages": [], "last_sequence": 0, "next_cursor": null}),
    );
}

#[tokio::test]
async fn multipart_final_resumes_after_every_part_boundary() {
    use orkestr_v2_server::whatsapp_egress::{kinds, replies};

    let message = "6a0e0c1a-0000-4000-8000-000000000001";
    let export = identity::uuid5(identity::CORE_FINAL, message);
    let kind = kinds::kind("reply_final").unwrap();
    let relay = RelaySettings {
        limit: 60_000,
        ..relay()
    };
    let answer = "0123456789".repeat(5_000);
    let output = replies::route_output(kind, export, &answer, None, &relay)
        .unwrap()
        .unwrap();
    assert_eq!(output.parts.len(), 3);
    for boundary in 0..=output.parts.len() {
        let c = Case::new(true).await;
        let scope = send_scope(&c.provision_whatsapp().await);
        let driver = binding(
            &c,
            scope.clone(),
            BindingPolicy::new(relay.clone(), 0),
            None,
        );
        let view = ReplayView::default();
        accepted_input(&view, message, &answer, &answer);
        let now = 1_800_000_010_000;
        let mut db = SqliteConnection::connect_with(
            &SqliteConnectOptions::new().filename(c.root.join("core.sqlite3")),
        )
        .await
        .unwrap();
        if boundary < output.parts.len() {
            sqlx::query(&format!(
                "CREATE TRIGGER fixture_abort_send BEFORE INSERT ON whatsapp_sends
                 WHEN NEW.sequence={} BEGIN SELECT RAISE(ABORT,'fixture restart'); END",
                boundary + 1,
            ))
            .execute(&mut db)
            .await
            .unwrap();
        }
        let first =
            observer::drive_binding(&driver, &view, &mut ObserverState::default(), now, now).await;
        if boundary < output.parts.len() {
            assert!(first.is_err(), "boundary {boundary}: {first:?}");
            assert!(sends(&c).await.is_empty(), "boundary {boundary}");
            sqlx::query("DROP TRIGGER fixture_abort_send")
                .execute(&mut db)
                .await
                .unwrap();
        } else {
            assert_eq!(first.unwrap().queued, vec![(kind.id, export)]);
        }
        let report = observer::drive_binding(
            &driver,
            &view,
            &mut ObserverState::default(),
            now + 1,
            now + 1,
        )
        .await
        .unwrap();
        assert_eq!(
            report.queued.len(),
            usize::from(boundary < output.parts.len()),
            "{boundary}: {report:?}"
        );
        let queued = sends(&c).await;
        assert_eq!(
            queued.into_iter().map(|(_, text)| text).collect::<Vec<_>>(),
            output.parts
        );
        db.close().await.unwrap();
        c.cleanup().await;
    }
}

/// A first group of nine parts without a recorded part count, from an earlier
/// release, gets its tail once.
#[tokio::test]
async fn a_first_group_of_an_earlier_release_gets_its_tail() {
    use orkestr_v2_server::whatsapp_egress::{kinds, observer::action, relay as texts, replies};
    use orkestr_v2_store_sqlite::whatsapp_egress::ReplyPart;

    let kind = kinds::kind("reply_final").unwrap();
    let export = identity::uuid5(identity::CORE_FINAL, "6a0e0c1a-0000-4000-8000-000000000001");
    let mut output = replies::route_output(kind, export, "The answer.", None, &relay())
        .unwrap()
        .unwrap();
    output.parts = texts::parts(&"0123456789".repeat(3_750), 4_000, "fixture:").unwrap();
    assert_eq!(output.parts.len(), 10);
    let c = Case::new(true).await;
    let scope = send_scope(&c.provision_whatsapp().await);
    let driver = binding(&c, scope.clone(), BindingPolicy::new(relay(), 0), None);
    let input = c
        .bound
        .register_automatic_reply_input(&c.token, &c.producer, kind.namespace, &export.to_string())
        .await
        .unwrap();
    let parts: Vec<_> = output.parts[..9]
        .iter()
        .map(|text| ReplyPart {
            action_json: serde_json::to_string(
                &orkestr_v2_contracts::whatsapp_transport::SendAction::Message {
                    text: text.clone(),
                    attachment: None,
                    quoted_provider_message_id: None,
                },
            )
            .unwrap(),
            file: None,
        })
        .collect();
    c.bound
        .queue_whatsapp_reply(
            &c.token,
            &c.producer,
            input.input_id,
            &scope,
            &output.effect(&export.to_string()),
            &parts,
        )
        .await
        .unwrap();
    for _ in 0..2 {
        action::enqueue_with_files(&driver, None, &output, &[])
            .await
            .unwrap();
        let queued: Vec<_> = sends(&c).await.into_iter().map(|(_, text)| text).collect();
        assert_eq!(queued, output.parts);
    }
    c.cleanup().await;
}

#[tokio::test]
async fn core_owned_binding_queues_an_accepted_answer_once() {
    let c = Case::new(true).await;
    let scope = send_scope(&c.provision_whatsapp().await);
    let driver = binding(&c, scope, BindingPolicy::new(relay(), 0), None);
    let message = "6a0e0c1a-0000-4000-8000-000000000001";
    let view = ReplayView::default();
    accepted_input(&view, message, "The answer is 42.", "The answer is 42.");
    let mut state = ObserverState::default();
    let now = 1_800_000_010_000;
    let report = observer::drive_binding(&driver, &view, &mut state, now, now)
        .await
        .unwrap();
    assert!(!report.fenced, "{report:?}");
    let export = identity::uuid5(identity::CORE_FINAL, message);
    assert_eq!(report.queued, vec![("reply_final", export)]);
    assert_eq!(
        sends(&c).await,
        vec![(
            format!("whatsapp-egress:reply_final:{export}"),
            "fixture: The answer is 42.".to_owned()
        )]
    );
    // A restarted observer rebuilds from the egress ledger and queues nothing twice.
    let mut fresh = ObserverState::default();
    let report = observer::drive_binding(&driver, &view, &mut fresh, now + 1_000, now + 1_000)
        .await
        .unwrap();
    assert!(report.queued.is_empty(), "{report:?}");
    assert_eq!(sends(&c).await.len(), 1);
    c.cleanup().await;
}

#[tokio::test]
async fn adapter_served_binding_queues_nothing() {
    let c = Case::new(true).await;
    let scope = send_scope(&c.provision_whatsapp().await);
    let mut db = SqliteConnection::connect_with(
        &SqliteConnectOptions::new().filename(c.root.join("core.sqlite3")),
    )
    .await
    .unwrap();
    sqlx::query("UPDATE whatsapp_sender_accounts SET owner_kind='legacy'")
        .execute(&mut db)
        .await
        .unwrap();
    db.close().await.unwrap();
    let driver = binding(&c, scope, BindingPolicy::new(relay(), 0), None);
    let view = ReplayView::default();
    accepted_input(
        &view,
        "6a0e0c1a-0000-4000-8000-000000000002",
        "Kept.",
        "Kept.",
    );
    let mut state = ObserverState::default();
    let report = observer::drive_binding(&driver, &view, &mut state, 1, 1)
        .await
        .unwrap();
    assert!(report.fenced && report.queued.is_empty());
    assert!(view.log().is_empty(), "a fenced binding reads nothing");
    assert!(sends(&c).await.is_empty());
    c.cleanup().await;
}

#[tokio::test]
async fn store_view_mirrors_a_real_web_message_once_and_skips_a_readmission() {
    let c = Case::new(true).await;
    let scope = send_scope(&c.provision_whatsapp().await);
    let message_id = uuid::Uuid::new_v4().to_string();
    let admitted = IntakeStore::admit(
        &c.store,
        &c.owner,
        &c.conversation,
        &MessageInput {
            client_message_id: message_id,
            text: "Please check the deploy.".into(),
        },
    )
    .await
    .unwrap();
    let retry_key = format!(
        "{}{}:{}",
        orkestr_v2_store_sqlite::whatsapp_ingress::READMIT_REQUEST_PREFIX,
        admitted.receipt.message_id,
        uuid::Uuid::new_v4(),
    );
    IntakeStore::admit(
        &c.store,
        &c.owner,
        &c.conversation,
        &MessageInput {
            client_message_id: retry_key,
            text: "Continue the WhatsApp input.".into(),
        },
    )
    .await
    .unwrap();
    let view = StoreView {
        store: &c.store,
        credential: &c.token,
        owner: c.owner.clone(),
        conversation: c.conversation.clone(),
        binding_id: Some(scope.binding_id.clone()),
        apps: None,
        runs: Default::default(),
    };
    let driver = binding(&c, scope, BindingPolicy::new(relay(), 0), None);
    let mut state = ObserverState::default();
    // The egress store stamps sends with the wall clock; a rebuilt watch
    // takes its age from the queued mirror.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    observer::drive_binding(&driver, &view, &mut state, now, now)
        .await
        .unwrap();
    let mirror = identity::uuid5(
        identity::WEB,
        &format!("mirror-reply:{}", admitted.receipt.message_id),
    );
    let queued = sends(&c).await;
    assert_eq!(
        queued,
        vec![(
            format!("whatsapp-egress:web_mirror:{mirror}"),
            "fixture: Please check the deploy.".to_owned()
        )],
        "{:?}",
        state.answers.errors
    );
    assert_eq!(state.answers.watches.len(), 1);
    // Later passes and a fresh observer queue the mirror only once.
    observer::drive_binding(&driver, &view, &mut state, now + 3_000, now + 3_000)
        .await
        .unwrap();
    let mut fresh = ObserverState::default();
    observer::drive_binding(&driver, &view, &mut fresh, now + 6_000, now + 6_000)
        .await
        .unwrap();
    assert_eq!(sends(&c).await.len(), 1);
    assert_eq!(fresh.answers.watches.len(), 1);
    c.cleanup().await;
}

#[tokio::test]
async fn reply_files_follow_the_text_in_the_same_output() {
    let c = Case::new(true).await;
    let scope = send_scope(&c.provision_whatsapp().await);
    let marker = c.export_attachment().await;
    let mut policy = BindingPolicy::new(relay(), 0);
    policy.attachments = true;
    let mut driver = binding(&c, scope, policy, None);
    driver.export_root = Some(&c.root);
    let message = "6a0e0c1a-0000-4000-8000-000000000003";
    let view = ReplayView::default();
    accepted_input(
        &view,
        message,
        &format!("Here is the file.\n{marker}"),
        &format!("Here is the file.\n{marker}"),
    );
    let mut state = ObserverState::default();
    let now = 1_800_000_010_000;
    let report = observer::drive_binding(&driver, &view, &mut state, now, now)
        .await
        .unwrap();
    assert!(report.errors.is_empty(), "{report:?}");
    let export = identity::uuid5(identity::CORE_FINAL, message);
    let effect = format!("whatsapp-egress:reply_final:{export}");
    assert_eq!(
        sends(&c).await,
        vec![
            (effect.clone(), "fixture: Here is the file.".to_owned()),
            (effect, String::new()),
        ]
    );
    let mut db = SqliteConnection::connect_with(
        &SqliteConnectOptions::new().filename(c.root.join("core.sqlite3")),
    )
    .await
    .unwrap();
    let files: i64 = sqlx::query_scalar("SELECT count(*) FROM whatsapp_send_files")
        .fetch_one(&mut db)
        .await
        .unwrap();
    db.close().await.unwrap();
    assert_eq!(files, 1);
    c.cleanup().await;
}

/// The observer prepares an SVG's archive while it queues the reply; a file
/// of any other type keeps its name, type and digest.
#[tokio::test]
async fn an_svg_reply_file_is_queued_as_a_zip_document() {
    let c = Case::new(true).await;
    let scope = send_scope(&c.provision_whatsapp().await);
    let svg = c
        .export_file(
            uuid::Uuid::new_v4(),
            uuid::Uuid::new_v4(),
            ("chart.svg", "image/svg+xml"),
            b"<svg/>",
        )
        .await;
    let ordinary = c.export_attachment().await;
    let mut policy = BindingPolicy::new(relay(), 0);
    policy.attachments = true;
    let mut driver = binding(&c, scope, policy, None);
    driver.export_root = Some(&c.root);
    let view = ReplayView::default();
    accepted_input(
        &view,
        "6a0e0c1a-0000-4000-8000-000000000004",
        &format!("Two files.\n{svg}\n{ordinary}"),
        &format!("Two files.\n{svg}\n{ordinary}"),
    );
    let now = 1_800_000_010_000;
    // The second pass replays the first with a fresh observer.
    for _ in 0..2 {
        let mut state = ObserverState::default();
        let report = observer::drive_binding(&driver, &view, &mut state, now, now)
            .await
            .unwrap();
        assert!(report.errors.is_empty(), "{report:?}");
    }
    let mut db = SqliteConnection::connect_with(
        &SqliteConnectOptions::new().filename(c.root.join("core.sqlite3")),
    )
    .await
    .unwrap();
    let files: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT json_extract(action_json,'$.attachment.filename'),
                json_extract(action_json,'$.attachment.media_type'),byte_length
         FROM whatsapp_sends JOIN whatsapp_send_files USING(send_id) ORDER BY sequence",
    )
    .fetch_all(&mut db)
    .await
    .unwrap();
    db.close().await.unwrap();
    let zipped = 6 + 98 + 2 * "chart.svg".len() as i64;
    assert_eq!(
        files,
        vec![
            ("chart.svg.zip".into(), "application/zip".into(), zipped),
            (
                "fixture.txt".into(),
                "text/plain".into(),
                super::MEDIA.len() as i64
            ),
        ]
    );
    c.cleanup().await;
}

/// The outputs of the replayed adapter case `name` when its `answer` is `text`.
pub(super) async fn answered(
    driver: &observer::Binding<'_>,
    name: &str,
    answer: &str,
    text: &str,
) -> Vec<(Output, Vec<AttachmentReference>)> {
    let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
    let cases = fixture["cases"].as_array().unwrap();
    let case = cases.iter().find(|case| case["name"] == name).unwrap();
    // A string's JSON without its quotes; the settings request holds it twice encoded.
    let inner = |text: &str| {
        let json = json!(text).to_string();
        json[1..json.len() - 1].to_owned()
    };
    let (answer, text) = (inner(answer), inner(text));
    let request = |text: &str| inner(&format!("\"text\":\"{text}"));
    // What a restarted observer reads about earlier sends.
    let mut ledger = EgressLedger::default();
    ledger.refresh(driver).await.unwrap();
    let mut state = answers::State::default();
    let mut queued = Vec::new();
    for step in case["steps"].as_array().unwrap() {
        let script = step["script"].to_string();
        let script = script
            .replace(&request(&answer), &request(&text))
            .replace(&answer, &text);
        let view = ReplayView::from_script(&serde_json::from_str(&script).unwrap());
        let now_ms = step["now_ms"].as_i64().unwrap();
        let pass = Pass {
            binding: driver,
            view: &view,
            ledger: &ledger,
            now_ms,
            monotonic_ms: now_ms,
        };
        for op in step["ops"].as_array().unwrap() {
            for emit in run_op(op.as_str().unwrap(), &pass, &mut state)
                .await
                .unwrap()
            {
                if let Some(Action::Queue { output, files }) = answers::action(&pass, emit).unwrap()
                {
                    queued.push((output, files));
                }
            }
        }
    }
    queued
}

/// An answer of one file and no text, for every kind of turn the replayed
/// adapter cases know: the file is named in the text and queued after it.
#[tokio::test]
async fn every_kind_of_answer_queues_its_file() {
    let (manifest, reference) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let marker = format!("[orkestr-attachment manifest={manifest} reference={reference}]");
    let expected = [
        (
            "reply final",
            "reply_final",
            "Here is the answer about /home/orkestr/notes.md.",
        ),
        ("timer delivers", "timer_final", "Daily check done."),
        (
            "ledger continuation",
            "ledger_continuation_final",
            "Continued the task. See /srv/out.txt",
        ),
    ];
    for (name, kind, answer) in expected {
        // The fixture's cases share their event IDs.
        let c = Case::new(true).await;
        let scope = send_scope(&c.provision_whatsapp().await);
        c.export_attachment_with_ids(manifest, reference).await;
        let mut driver = binding(&c, scope, BindingPolicy::new(relay(), 10), None);
        driver.export_root = Some(&c.root);
        let queued = answered(&driver, name, answer, &marker).await;
        let [(output, files)] = queued.as_slice() else {
            panic!("{name}: {queued:?}");
        };
        assert_eq!(output.kind.id, kind);
        assert!(
            output.parts[0].contains("\u{1f4ce} fixture.txt"),
            "{name}: {output:?}"
        );
        observer::action::enqueue_with_files(&driver, driver.export_root, output, files)
            .await
            .unwrap();
        let rows = sends(&c).await;
        assert_eq!(rows.len(), 2, "{name}");
        assert_eq!(rows[1].1, "", "{name}: the file part");
        c.cleanup().await;
    }
}

/// The reply settings see the answer without its marker lines: a prefix never
/// joins a marker, and `NO_REPLY` with a file stays silent.
#[tokio::test]
async fn reply_settings_never_see_a_marker() {
    use orkestr_v2_server::whatsapp_egress::observer::answers::accepted::render_final;
    let marker = "[orkestr-attachment manifest=6a0e0c1a-0000-4000-8000-000000000001 reference=6a0e0c1a-0000-4000-8000-000000000002 name=\"a b.pdf\"]";
    let rendered = |outcome: Value| {
        let view = ReplayView::default();
        view.push("POST /settings/render *".into(), 200, outcome);
        view
    };
    let deliver =
        json!({"outcome": "deliver", "text": "Bot: Done.\n\nFooter", "settings_revision": 1});
    let silent = json!({"outcome": "suppressed", "reason": "no_reply", "settings_revision": 1});
    for (outcome, answer, expected) in [
        (
            &deliver,
            format!("Done.\n{marker}"),
            Some(format!("Bot: Done.\n\nFooter\n{marker}")),
        ),
        (&deliver, marker.to_owned(), Some(marker.to_owned())),
        (&silent, format!("NO_REPLY\n{marker}"), None),
    ] {
        let view = rendered(outcome.clone());
        assert_eq!(render_final(&view, &answer).await.unwrap(), expected);
    }
}

/// Whether a message is a note or a host result is read after the page that
/// shows it, so one admitted while an earlier page was read is not passed by.
#[tokio::test]
async fn a_note_admitted_between_two_pages_is_awaited() {
    let c = Case::new(true).await;
    let scope = send_scope(&c.provision_whatsapp().await);
    let id = |n: u8| format!("00000000-0000-4000-8000-0000000000{n:02}");
    let row = |n: u8| {
        json!({"message_id": id(n), "sequence": n, "actor_kind": "v1_agent",
               "origin": "api", "text": "Synthetic input."})
    };
    let page = |after: u8| {
        let after = ("after", after.to_string());
        key("GET", "", &[after, ("limit", "50".into())], None)
    };
    let view = ReplayView::from_script(&json!({
        page(10): {"body": {"messages": [row(11)], "next_cursor": 11}},
        page(11): {"body": {"messages": [row(12)], "next_cursor": null}},
        "GET /host-results": [
            {"body": []},
            {"status": 503},
            {"body": [{"message_id": id(12), "admitted_ms": 1}]},
        ],
    }));
    let driver = binding(&c, scope, BindingPolicy::new(relay(), 10), None);
    let ledger = EgressLedger::default();
    let pass = Pass {
        binding: &driver,
        view: &view,
        ledger: &ledger,
        now_ms: 1,
        monotonic_ms: 1,
    };
    let mut state = answers::State::default();
    // A failed read leaves the cursor before the unknown message.
    assert!(run_op("web", &pass, &mut state).await.is_err());
    assert_eq!(state.web_cursor, Some(11));
    run_op("web", &pass, &mut state).await.unwrap();
    assert_eq!(state.web_cursor, Some(12));
    let awaited: Vec<_> = state.watches.iter().map(|w| &w.message_id).collect();
    assert_eq!(awaited, [&id(12)]);
    c.cleanup().await;
}
