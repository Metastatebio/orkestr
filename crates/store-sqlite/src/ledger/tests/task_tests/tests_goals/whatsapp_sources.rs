//! Adapter goal sources: one retired owner message per goal command, never
//! a provider input or a request answer, and a proof of exactly its command.
use super::*;
use crate::ledger::{
    tests_binding::{link, pass},
    whatsapp_goals::source_text,
};
use orkestr_v2_contracts::{ledger::whatsapp_goals::*, InputAuthor, MessageId};
use serde_json::json;

fn source(value: serde_json::Value) -> WhatsappGoalSource {
    serde_json::from_value(value).unwrap()
}

fn envelope(
    command_id: Uuid,
    message: &MessageId,
    from: &WhatsappGoalSource,
) -> WhatsappGoalCommandEnvelope {
    WhatsappGoalCommandEnvelope {
        command_id: command_id.to_string(),
        source_message_id: message.0,
        command: from.command.clone(),
    }
}

async fn second_adapter(lab: &Lab) -> String {
    let store = lab.store();
    let service = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let adapter = format!("browser:{}", Uuid::new_v4().simple());
    store
        .create_service_credential(
            lab.case.browser(),
            "synthetic-hash",
            "second adapter",
            &service,
        )
        .await
        .unwrap()
        .unwrap();
    store
        .exchange_service_session(&service, &adapter)
        .await
        .unwrap()
        .unwrap();
    adapter
}

#[tokio::test]
async fn whatsapp_goal_source_is_idempotent_retired_and_never_binds_a_request() {
    let lab = Lab::new().await;
    let store = lab.store();
    let owner = lab.case.owner();
    let adapter = lab.case.adapter();
    let request = lab.open("ask-1", ask("address", None)).await;
    let key = Uuid::new_v4();
    // A quoted title naming R-1 must not answer R-1.
    let add = source(json!({"command_id": key, "kind": "add", "goal_n": null,
        "fields": {"title": "R-1: Main street 1", "done_when": "Address confirmed"}}));
    let register = |credential| store.ledger_whatsapp_goal_source(credential, owner, &lab.c, &add);
    let (first, replay) = tokio::join!(register(adapter), register(adapter));
    let (message, first_duplicate) = first.unwrap();
    let (same, replay_duplicate) = replay.unwrap();
    assert_eq!(message, same);
    assert_ne!(first_duplicate, replay_duplicate);
    let row: (String, String, String, String, Option<String>) = sqlx::query_as(
        "SELECT m.request_key,m.text,i.state,s.owner_input_source,i.admitted_run_id FROM messages m
         JOIN message_request_sources s ON s.message_id=m.id JOIN reasoning_inbox i ON i.message_id=m.id
         WHERE m.id=?",
    )
    .bind(message.to_string())
    .fetch_one(&store.pool)
    .await
    .unwrap();
    assert_eq!(
        row,
        (
            format!("whatsapp_goal_source:{key}"),
            r#"goal add title "R-1: Main street 1" done when "Address confirmed""#.into(),
            "retired".into(),
            "whatsapp_adapter".into(),
            None
        )
    );
    assert_eq!(pass(store).await, 0, "the binder skips goal sources");
    assert_eq!(link(store, message.0).await, None);
    let open = format!(
        "SELECT count(*) FROM ledger_requests WHERE id='{}' AND state='open'",
        request.id
    );
    assert_eq!(lab.count(&open).await, 1);

    // Same key, other words; or the same registration from another adapter.
    let changed = source(json!({"command_id": key, "kind": "add",
        "fields": {"title": "Another title", "done_when": "Address confirmed"}}));
    assert_eq!(
        store
            .ledger_whatsapp_goal_source(adapter, owner, &lab.c, &changed)
            .await,
        Err(ResourceError::Conflict("ledger_source_key_conflict"))
    );
    let other = second_adapter(&lab).await;
    assert_eq!(
        store
            .ledger_whatsapp_goal_source(&other, owner, &lab.c, &add)
            .await,
        Err(ResourceError::Unauthorized)
    );
    assert_eq!(
        store
            .ledger_whatsapp_goal_command(&other, owner, &lab.c, &envelope(key, &message, &add))
            .await,
        Err(ResourceError::Unauthorized)
    );
    // The owner's web session is not an adapter.
    assert_eq!(
        store
            .ledger_whatsapp_goal_source(lab.case.browser(), owner, &lab.c, &add)
            .await,
        Err(ResourceError::Unauthorized)
    );

    let receipt = store
        .ledger_whatsapp_goal_command(adapter, owner, &lab.c, &envelope(key, &message, &add))
        .await
        .unwrap();
    assert_eq!(
        (receipt.kind.as_str(), receipt.applied, receipt.n),
        ("goal.set", true, Some(1))
    );
    let replay = store
        .ledger_whatsapp_goal_command(adapter, owner, &lab.c, &envelope(key, &message, &add))
        .await
        .unwrap();
    assert!(replay.duplicate);
    assert_eq!(replay.goal, receipt.goal);
    assert_eq!(pass(store).await, 0);
    assert_eq!(lab.count(&open).await, 1);
    lab.finish().await;
}

#[tokio::test]
async fn a_registered_goal_source_proves_only_its_own_command() {
    let lab = Lab::new().await;
    let store = lab.store();
    let owner = lab.case.owner();
    let adapter = lab.case.adapter();
    let goal = |key: Uuid, kind: &str| {
        source(json!({"command_id": key, "kind": kind, "goal_n": 1, "fields": {}}))
    };
    let add_key = Uuid::new_v4();
    let add = source(json!({"command_id": add_key, "kind": "add",
        "fields": {"title": "Sample", "done_when": "Public sample"}}));
    let (added, _) = store
        .ledger_whatsapp_goal_source(adapter, owner, &lab.c, &add)
        .await
        .unwrap();
    store
        .ledger_whatsapp_goal_command(adapter, owner, &lab.c, &envelope(add_key, &added, &add))
        .await
        .unwrap();

    let key = Uuid::new_v4();
    let done = goal(key, "done");
    let (message, duplicate) = store
        .ledger_whatsapp_goal_source(adapter, owner, &lab.c, &done)
        .await
        .unwrap();
    assert!(!duplicate);
    let not_goal = Err(ResourceError::Conflict("ledger_source_not_goal_command"));
    // Another action, or the same action under another key.
    assert_eq!(
        store
            .ledger_whatsapp_goal_command(
                adapter,
                owner,
                &lab.c,
                &envelope(key, &message, &goal(key, "pause"))
            )
            .await,
        not_goal
    );
    assert_eq!(
        store
            .ledger_whatsapp_goal_command(
                adapter,
                owner,
                &lab.c,
                &envelope(Uuid::new_v4(), &message, &done)
            )
            .await,
        not_goal
    );
    // A task source never authorizes a goal change.
    let (task_source, _) = store
        .ledger_whatsapp_task_source(
            adapter,
            owner,
            &lab.c,
            &WhatsappTaskSource {
                command_id: key,
                kind: WhatsappTaskCommandKind::Done,
                task_n: 1,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .ledger_whatsapp_goal_command(
                adapter,
                owner,
                &lab.c,
                &envelope(key, &task_source, &done)
            )
            .await,
        not_goal
    );
    let receipt = store
        .ledger_whatsapp_goal_command(adapter, owner, &lab.c, &envelope(key, &message, &done))
        .await
        .unwrap();
    assert_eq!((receipt.applied, receipt.n), (true, Some(1)));
    // An ordinary admitted owner message stays a valid general source.
    let typed = lab
        .message("wa-goal", "/goal 1 edit Renamed", Some(InputAuthor::Owner))
        .await;
    let rename = source(
        json!({"command_id": Uuid::new_v4(), "kind": "edit", "goal_n": 1,
        "fields": {"title": "Renamed"}}),
    );
    let general = WhatsappGoalCommandEnvelope {
        command_id: "typed-edit".into(),
        source_message_id: typed,
        command: rename.command,
    };
    assert!(
        store
            .ledger_whatsapp_goal_command(adapter, owner, &lab.c, &general)
            .await
            .unwrap()
            .applied
    );
    lab.finish().await;
}

#[tokio::test]
async fn goal_sources_need_enrollment_and_a_valid_command() {
    let lab = Lab::new().await;
    let store = lab.store();
    let owner = lab.case.owner();
    let adapter = lab.case.adapter();
    let invalid = source(json!({"command_id": Uuid::new_v4(), "kind": "done"}));
    assert_eq!(
        store
            .ledger_whatsapp_goal_source(adapter, owner, &lab.c, &invalid)
            .await,
        Err(ResourceError::Invalid)
    );
    let other = lab.case.conversation("unenrolled").await;
    let done = source(json!({"command_id": Uuid::new_v4(), "kind": "done", "goal_n": 1}));
    assert_eq!(
        store
            .ledger_whatsapp_goal_source(adapter, owner, &other, &done)
            .await,
        Err(ResourceError::Conflict("ledger_not_enrolled"))
    );
    lab.finish().await;
}

#[test]
fn goal_source_words_are_canonical_and_unambiguous() {
    let key = Uuid::new_v4();
    let id = Uuid::new_v4();
    for (body, text) in [
        (
            json!({"kind": "add", "goal_n": null,
                   "fields": {"title": "Sample", "done_when": "Public sample"}}),
            r#"goal add title "Sample" done when "Public sample""#.to_owned(),
        ),
        (
            json!({"kind": "edit", "goal_n": 2, "fields": {"title": "New"}}),
            r#"goal 2 edit title "New""#.to_owned(),
        ),
        (
            json!({"kind": "pause", "goal_n": 2, "fields": {}}),
            "goal 2 pause".to_owned(),
        ),
        (
            json!({"kind": "done", "goal_n": 3, "fields": {}}),
            "goal 3 done".to_owned(),
        ),
        (
            json!({"kind": "make_main", "goal_n": 4, "fields": {}}),
            "goal 4 first".to_owned(),
        ),
        (
            json!({"kind": "pause", "goal_id": id}),
            format!("goal {id} pause"),
        ),
        (
            json!({"kind": "reorder", "order": [2, id]}),
            format!("goal order 2 {id}"),
        ),
    ] {
        let mut body = body;
        body["command_id"] = json!(key);
        assert_eq!(source_text(&source(body).command), text);
    }
    let add = |title: &str, done_when: &str| {
        source_text(
            &source(json!({"command_id": key, "kind": "add",
                           "fields": {"title": title, "done_when": done_when}}))
            .command,
        )
    };
    assert_ne!(add("A\" done when \"B", "C"), add("A", "B\" done when \"C"));
    assert_ne!(add("A done when B", "C"), add("A", "B done when C"));
}

#[tokio::test]
async fn whatsapp_sets_and_clears_the_target_and_date_of_a_goal() {
    let lab = Lab::new().await;
    let (store, owner, adapter) = (lab.store(), lab.case.owner(), lab.case.adapter());
    let steps = [
        (
            json!({"kind": "add", "fields": {"title": "Sample", "done_when": "Public",
                "target": "50 per week", "due": "2020-01-31"}}),
            (
                Some("50 per week"),
                Some("2020-01-31"),
                Some(GoalPace::Late),
            ),
        ),
        (
            json!({"kind": "edit", "goal_n": 1, "fields": {"due": "2999-01-31"}}),
            (
                Some("50 per week"),
                Some("2999-01-31"),
                Some(GoalPace::OnTime),
            ),
        ),
        (
            json!({"kind": "edit", "goal_n": 1, "fields": {"target": "", "due": ""}}),
            (None, None, Some(GoalPace::NoDate)),
        ),
        (json!({"kind": "pause", "goal_n": 1}), (None, None, None)),
        (
            json!({"kind": "resume", "goal_n": 1}),
            (None, None, Some(GoalPace::NoDate)),
        ),
        (
            json!({"kind": "done", "goal_n": 1}),
            (None, None, Some(GoalPace::Done)),
        ),
    ];
    for (mut body, want) in steps {
        let key = Uuid::new_v4();
        body["command_id"] = json!(key);
        let change = source(body);
        let (message, _) = store
            .ledger_whatsapp_goal_source(adapter, owner, &lab.c, &change)
            .await
            .unwrap();
        store
            .ledger_whatsapp_goal_command(adapter, owner, &lab.c, &envelope(key, &message, &change))
            .await
            .unwrap();
        let page = store
            .ledger_whatsapp_goals(adapter, owner, &lab.c)
            .await
            .unwrap();
        let goal = &page.goals[0];
        assert_eq!(
            (goal.target.as_deref(), goal.due.as_deref(), goal.pace),
            want
        );
    }
    let bad = json!({"command_id": Uuid::new_v4(), "kind": "edit", "goal_n": 1,
        "fields": {"due": "2027-02-30"}});
    assert!(!source(bad).is_valid());
    lab.finish().await;
}
