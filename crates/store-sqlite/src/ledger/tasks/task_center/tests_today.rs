use crate::ledger::tests_fixture::*;
use crate::production_runtime::ledger_fixture::Cut;
use orkestr_v2_contracts::{
    ledger::{BlockedOn, LedgerCommand, RequestOpen},
    task_center::{SignalKind, Today},
    ConversationId, InputAuthor, MessageId,
};
use uuid::Uuid;

async fn read(lab: &Lab) -> Today {
    lab.store()
        .today(lab.case.browser(), lab.case.owner(), &[])
        .await
        .unwrap()
}

fn chats(today: &Today) -> [Vec<Uuid>; 3] {
    let needs = today.needs_you.iter().flat_map(|group| &group.requests);
    [
        needs.map(|row| row.item.request.conversation_id).collect(),
        (today.stuck.iter().flatten())
            .map(|row| row.conversation.id.0)
            .collect(),
        (today.running.iter().flatten())
            .map(|row| row.conversation.id.0)
            .collect(),
    ]
}

async fn enrolled(lab: &Lab, name: &str) -> ConversationId {
    let chat = lab.case.conversation(name).await;
    lab.store()
        .ledger_enroll(lab.case.browser(), lab.case.owner(), &chat, true)
        .await
        .unwrap();
    chat
}

#[tokio::test]
async fn a_question_a_failed_job_and_a_running_job_are_each_listed_once() {
    // The asking chat also has a running turn: it is listed as a question only.
    let lab = Lab::named("Asks").await;
    let asks = lab.c.0;
    let failed = enrolled(&lab, "Fails").await;
    lab.case.running_turn(&failed, "fails").await;
    let runs = enrolled(&lab, "Runs").await;
    lab.case.running_turn(&runs, "runs").await;
    let queued = enrolled(&lab, "Waits").await;
    lab.case
        .message(&queued, "waits", "Later", Some(InputAuthor::Owner), true)
        .await;
    sqlx::query(
        "INSERT INTO execution_window_queue(owner_id,conversation_id,request_key,semantic_digest,
           message_id,event_id,input_request_key,state,queued_at_ms)
         SELECT i.owner_id,e.conversation_id,'waits','synthetic',e.message_id,e.id,'waits','queued',?2
         FROM events e JOIN messages i ON i.id=e.message_id
         WHERE e.conversation_id=?1 AND e.kind='message_accepted'",
    )
    .bind(queued.to_string())
    .bind(lab_now())
    .execute(&lab.store().pool)
    .await
    .unwrap();
    assert_eq!(
        chats(&read(&lab).await)[2].len(),
        4,
        "all four chats have work"
    );

    lab.open("ask-1", ask("first", None)).await;
    lab.open("ask-2", ask("second", None)).await;
    lab.case.fail_turn(&failed).await;
    let today = read(&lab).await;
    assert_eq!(
        chats(&today),
        [vec![asks], vec![failed.0], vec![runs.0, queued.0]]
    );
    let stuck = &today.stuck.as_ref().unwrap()[0];
    assert_eq!(stuck.kind, SignalKind::ExecutionFailed);
    assert_eq!(stuck.conversation.title.as_deref(), Some("Fails"));
    let running = today.running.as_ref().unwrap();
    assert_eq!(
        running
            .iter()
            .map(|row| row.waiting_for_room)
            .collect::<Vec<_>>(),
        [false, true]
    );

    // Only the group that cannot be read is unknown.
    sqlx::query("DROP INDEX execution_window_queue_pending")
        .execute(&lab.store().pool)
        .await
        .unwrap();
    let today = read(&lab).await;
    assert!(today.running.is_none());
    assert_eq!(chats(&today), [vec![asks], vec![failed.0], Vec::new()]);
    lab.finish().await;
}

#[tokio::test]
async fn a_broken_timer_turn_is_the_line_of_its_chat_with_its_run() {
    let lab = Lab::named("Home").await;
    let chat = enrolled(&lab, "Breaks").await;
    // Another failed turn before it stays counted.
    lab.case.running_turn(&chat, "turn-0").await;
    lab.case.fail_turn(&chat).await;
    lab.case.timer_input(&chat, "daily").await;
    lab.case.start_turn(&chat, "turn-1").await;
    let run = lab.case.running_run(&chat).await.0;
    let key = "isolated-runtime-shutdown";
    lab.case.stop_turn(&chat, key, Cut::Platform).await;
    sqlx::query("UPDATE events SET occurred_at=strftime('%Y-%m-%dT%H:%M:%fZ','now','-1 hours') WHERE id=(SELECT event_id FROM production_cancellations)")
        .execute(&lab.store().pool)
        .await
        .unwrap();
    let stuck = read(&lab).await.stuck.unwrap();
    assert_eq!(stuck.len(), 1);
    let broken = stuck[0].broken.as_ref().unwrap();
    assert_eq!((broken.run_id.0, broken.can_start), (run, true));
    assert_eq!((stuck[0].conversation.id.0, stuck[0].more), (chat.0, 1));

    // A chat the owner left out of the list has no line here.
    lab.store()
        .ledger_enroll(lab.case.browser(), lab.case.owner(), &chat, false)
        .await
        .unwrap();
    assert!(read(&lab).await.stuck.unwrap().is_empty());
    lab.finish().await;
}

#[tokio::test]
async fn older_optional_and_expired_questions_never_hide_a_required_one() {
    let lab = Lab::named("Asks").await;
    let optional = RequestOpen {
        blocking: false,
        ..ask("optional", None)
    };
    let optional = lab.open("optional", optional).await;
    // 300 older optional questions, then 300 older required ones that expired.
    let columns: String = sqlx::query_scalar(
        "SELECT group_concat(name) FROM pragma_table_info('ledger_requests')
         WHERE name NOT IN ('id','number','request_key','created_ms','blocking','expires_ms')",
    )
    .fetch_one(&lab.store().pool)
    .await
    .unwrap();
    sqlx::query(&format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<600)
         INSERT INTO ledger_requests(id,number,request_key,created_ms,blocking,expires_ms,{columns})
         SELECT printf('90000000-0000-4000-8000-%012d',i),1000+i,'old-'||i,i,i>300,
           CASE WHEN i>300 THEN 1000 END,{columns} FROM ledger_requests CROSS JOIN n WHERE id=?"
    ))
    .bind(optional.id.to_string())
    .execute(&lab.store().pool)
    .await
    .unwrap();
    let required = lab.open("required", ask("required", None)).await;
    lab.open("second", ask("second", None)).await;

    let needs = read(&lab).await.needs_you.unwrap();
    let shown: Vec<_> = (needs.requests.iter())
        .map(|row| (row.item.request.id, row.more))
        .collect();
    assert_eq!((shown, needs.remaining), (vec![(required.id, 1)], 0));
    lab.finish().await;
}

#[tokio::test]
async fn a_message_that_never_started_is_stuck_until_the_owner_starts_or_drops_it() {
    let lab = Lab::named("Home").await;
    let (store, browser) = (lab.store(), lab.case.browser());
    let mut messages = Vec::new();
    for (name, age) in [("Lost", 90_000), ("Dropped", 100_000), ("Recent", 600)] {
        let chat = lab.case.conversation(name).await;
        let message = lab
            .case
            .message(&chat, name, "Do it", Some(InputAuthor::Owner), true)
            .await;
        sqlx::query("UPDATE events SET occurred_at=strftime('%Y-%m-%dT%H:%M:%fZ','now',?) WHERE message_id=?")
            .bind(format!("-{age} seconds"))
            .bind(message.to_string())
            .execute(&store.pool)
            .await
            .unwrap();
        messages.push((chat, MessageId(message)));
    }
    let listed = async || {
        let rows = read(&lab).await.not_started.unwrap().into_iter();
        rows.map(|row| (row.message_id, row.text, row.can_start && row.can_drop))
            .collect::<Vec<_>>()
    };
    let (lost, dropped) = (&messages[0], &messages[1]);
    assert_eq!(
        listed().await,
        [
            (dropped.1.clone(), "Do it".into(), true),
            (lost.1.clone(), "Do it".into(), true)
        ],
        "Core starts the recent one by itself"
    );

    let lost_attempt = read(&lab).await.not_started.unwrap()[1].attempt.clone();
    assert!(store
        .start_input_for_browser(browser, &lost.0, &lost.1)
        .await
        .unwrap());
    let again = store.start_input_for_browser(browser, &lost.0, &lost.1);
    assert!(!again.await.unwrap(), "it has its place already");
    // A Drop of the line from before the Start does nothing.
    let stale = store.drop_input_for_browser(browser, &lost.0, &lost.1, &lost_attempt);
    assert!(!stale.await.unwrap());
    let queued: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM execution_window_queue WHERE message_id=? AND state='queued'",
    )
    .bind(lost.1.to_string())
    .fetch_one(&store.pool)
    .await
    .unwrap();
    assert_eq!(queued, 1);
    let drop = store.drop_input_for_browser(browser, &dropped.0, &dropped.1, "");
    assert!(drop.await.unwrap());
    assert!(!store
        .start_input_for_browser(browser, &dropped.0, &dropped.1)
        .await
        .unwrap());
    assert!(listed().await.is_empty());
    assert_eq!(chats(&read(&lab).await)[2].last(), Some(&lost.0 .0));
    lab.finish().await;
}

#[tokio::test]
async fn a_message_the_owner_stop_holds_is_listed_at_once_and_can_only_be_dropped() {
    let lab = Lab::named("Home").await;
    let chat = lab.case.conversation("Stopped").await;
    lab.case.running_turn(&chat, "first").await;
    let author = Some(InputAuthor::Owner);
    let held = lab.case.message(&chat, "next", "Next", author, true).await;
    assert!(read(&lab).await.not_started.unwrap().is_empty());
    lab.case.owner_stop(&chat).await;

    let rows = read(&lab).await.not_started.unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(
        (row.message_id.0, row.can_start, row.can_drop),
        (held, false, true)
    );
    let (store, browser) = (lab.store(), lab.case.browser());
    let start = store.start_input_for_browser(browser, &chat, &row.message_id);
    assert!(!start.await.unwrap());
    let drop = store.drop_input_for_browser(browser, &chat, &row.message_id, &row.attempt);
    assert!(drop.await.unwrap());
    assert!(read(&lab).await.not_started.unwrap().is_empty());
    lab.finish().await;
}

const GOAL: &str = "90000000-0000-4000-8000-000000000001";

/// The chat records what blocks its goal.
async fn record_blockers(lab: &Lab, key: &str, blockers: serde_json::Value) {
    let command = serde_json::json!({"kind": "goal.update", "goal_id": GOAL,
        "title": "Pay on time", "status": "active", "blockers": blockers});
    let command: LedgerCommand = serde_json::from_value(command).unwrap();
    lab.agent(key, command).await.unwrap();
}

/// Text, who must act, and when it was checked, in the order of the list.
async fn blockers(lab: &Lab) -> Vec<(String, Option<BlockedOn>, Option<i64>)> {
    let rows = read(lab).await.blocked.unwrap().into_iter();
    rows.map(|row| (row.text, row.on, row.checked_ms)).collect()
}

#[tokio::test]
async fn each_blocker_says_who_must_act_and_when_it_was_checked() {
    let lab = Lab::named("Invoices").await;
    lab.store()
        .set_task_center_goals(lab.case.browser(), lab.case.owner(), &lab.c, true)
        .await
        .unwrap();
    let all = serde_json::json!([
        {"text": "a", "owner": "owner", "since_ms": 1}, {"text": "b", "owner": "chat:Grants", "since_ms": 2},
        {"text": "c", "owner": "person:Supplier", "since_ms": 3}, {"text": "d", "owner": "machine:Export", "since_ms": 4},
        "old text", {"text": "new", "owner": "person:Bank"}]);
    record_blockers(&lab, "first", all.clone()).await;
    let listed = blockers(&lab).await;
    let checked = listed[1].2;
    assert!(checked.is_some());
    let named = |text: &str, on| (text.to_owned(), Some(on), checked);
    assert_eq!(
        listed,
        [
            ("old text".to_owned(), None, None),
            named("a", BlockedOn::Owner),
            named("b", BlockedOn::Chat("Grants".into())),
            named("c", BlockedOn::Person("Supplier".into())),
            named("d", BlockedOn::Machine("Export".into())),
            named("new", BlockedOn::Person("Bank".into())),
        ]
    );
    let since = read(&lab).await.blocked.unwrap()[5].since_ms;
    assert!(since.is_some(), "Core dates a new blocker");

    // A question says nothing about a blocker: neither it nor its answer hides one.
    let request = lab.open("ask-1", ask("first", None)).await;
    assert_eq!(blockers(&lab).await, listed);
    lab.owner("answer", respond(request.id, 1, text("Yes")))
        .await
        .unwrap();
    assert_eq!(blockers(&lab).await, listed);

    // The same list again is a check, and keeps the dates.
    sqlx::query("UPDATE ledger_goals SET state=json_set(state,'$.blockers_checked_ms',5)")
        .execute(&lab.store().pool)
        .await
        .unwrap();
    assert_eq!(blockers(&lab).await[1].2, Some(5));
    record_blockers(&lab, "again", all).await;
    assert!(blockers(&lab).await[1].2 >= checked);
    assert_eq!(read(&lab).await.blocked.unwrap()[5].since_ms, since);

    record_blockers(&lab, "over", serde_json::json!([])).await;
    assert!(blockers(&lab).await.is_empty());
    lab.finish().await;
}

#[tokio::test]
async fn every_wait_is_listed_whatever_its_wording() {
    let lab = Lab::named("Invoices").await;
    let task = lab.task("task").await;
    for key in ["offer", "price"] {
        let wait = lab.agent(key, record(task, key, None));
        wait.await.unwrap();
    }
    lab.task("other").await;
    let other = "UPDATE ledger_dependencies SET kind='task_outcome',
        upstream_task_id=(SELECT id FROM ledger_tasks WHERE id<>task_id) WHERE dependency_key='price'";
    sqlx::query(other).execute(&lab.store().pool).await.unwrap();
    lab.store()
        .set_task_center_goals(lab.case.browser(), lab.case.owner(), &lab.c, true)
        .await
        .unwrap();
    let same = "The synthetic condition offer holds";
    let blocked = serde_json::json!([{"text": "No samples yet", "owner": "person:Supplier"},
        {"text": same, "owner": "person:Supplier"}]);
    record_blockers(&lab, "goal", blocked).await;
    // Recorded conditions of the task: each has its own actor.
    let revision: i64 = sqlx::query_scalar("SELECT revision FROM ledger_tasks WHERE id=?")
        .bind(task.to_string())
        .fetch_one(&lab.store().pool)
        .await
        .unwrap();
    let actor = |kind: &str| serde_json::json!({"kind": kind});
    let conditions = serde_json::json!([
        {"condition": same, "actor": actor("unknown"), "reason": "r"},
        {"condition": "Sign the form", "actor": actor("owner"), "reason": "r"}]);
    let command = serde_json::json!({"kind": "work.fields.update", "expected_revision": revision,
        "subject": {"kind": "task", "id": task}, "wait": {"kind": "conditions", "conditions": conditions}});
    lab.owner("fields", serde_json::from_value(command).unwrap())
        .await
        .unwrap();
    let listed = read(&lab).await.blocked.unwrap().into_iter();
    let mut texts: Vec<_> = listed
        .map(|row| (row.text, row.on == Some(BlockedOn::Owner), row.on.is_some()))
        .collect();
    texts.sort();
    assert_eq!(
        texts,
        [
            ("No samples yet".into(), false, true),
            ("Sign the form".into(), true, true),
            (same.into(), false, false),
            (same.into(), false, false),
            (same.into(), false, true),
            ("The synthetic condition price holds".into(), false, false),
        ]
    );
    lab.finish().await;
}

#[tokio::test]
async fn the_voice_app_gets_what_waits_from_the_chats_it_may_read() {
    let lab = Lab::named("Invoices").await;
    let (store, owner) = (lab.store(), lab.case.owner());
    store
        .set_task_center_goals(lab.case.browser(), owner, &lab.c, true)
        .await
        .unwrap();
    let now = lab_now();
    let resource = "https://synthetic.example/mcp/voice";
    let me = owner.to_string();
    let key = store.mcp_issue_voice_key(&me, "Test", resource, now);
    let key = key.await.unwrap();
    let today = || async { store.mcp_voice_today(&key, resource, lab_now()).await };
    let empty = serde_json::json!({"rows": [], "more": 0});
    let value = today().await.unwrap();
    for group in ["questions", "blockers", "inbox"] {
        assert_eq!(value[group], empty, "{group}");
    }

    let request = lab.open("ask-1", ask("first", None)).await;
    let blockers = serde_json::json!([{"text": "No samples yet", "owner": "person:Supplier"},
        "old text", {"text": "Set the new password", "owner": "owner"}]);
    record_blockers(&lab, "goal", blockers).await;
    sqlx::query(
        "INSERT INTO operator_alerts(id,owner_id,source,name,severity,state,action_item,title,action,
             first_seen,last_seen,count,updated_ms)
         SELECT '90000000-0000-4000-8000-00000000000'||value,?1,'disk',value,'crit','firing',value,'Disk full','Free space',7,7,1,7
         FROM json_each('[0,1]')",
    )
    .bind(owner.to_string())
    .execute(&store.pool)
    .await
    .unwrap();
    let value = today().await.unwrap();
    let chat = format!("/#conversation/{}", lab.c);
    let question = &value["questions"]["rows"][0];
    assert_eq!(question["title"], "Invoices");
    assert_eq!(question["link"], format!("{chat}/request/{}", request.id));
    let rows = value["blockers"]["rows"].as_array().unwrap();
    let texts: Vec<_> = (rows.iter())
        .map(|row| (&row["text"], &row["note"]))
        .collect();
    assert_eq!(
        serde_json::json!(texts),
        serde_json::json!([
            ["[left out]", "Waits for you"],
            ["No samples yet", "Waits for Supplier"]
        ])
    );
    assert_eq!(value["blockers"]["more"], 1, "the old text is only counted");
    assert_eq!(rows[0]["link"], chat);
    let disk = serde_json::json!({"title": "Disk full", "text": "Free space", "since_ms": 7,
        "link": "/#ledger/alerts"});
    let inbox = serde_json::json!({"rows": [disk.clone()], "more": 0});
    assert_eq!(value["inbox"], inbox, "only what needs an action");

    // Entries that do not fit are counted.
    sqlx::query(
        "INSERT INTO operator_alerts(id,owner_id,source,name,severity,state,action_item,title,
             first_seen,last_seen,count,updated_ms)
         SELECT 'b'||value,?1,'more',value,'warn','firing',1,'More',1,1,1,1
         FROM json_each('[1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24]')",
    )
    .bind(&me)
    .execute(&store.pool)
    .await
    .unwrap();
    // The first entry is about this chat, which the key may still read.
    sqlx::query(
        "INSERT INTO sidebar_read_marks(owner_id,entry_key,marker,updated_at_ms)
         VALUES(?1,'inbox:named:90000000-0000-4000-8000-000000000001:'||?2,1,1)",
    )
    .bind(&me)
    .bind(lab.c.to_string())
    .execute(&store.pool)
    .await
    .unwrap();
    let inbox = today().await.unwrap()["inbox"].take();
    assert_eq!(inbox["rows"].as_array().unwrap().len(), 20);
    assert_eq!((&inbox["rows"][0], &inbox["more"]), (&disk, &5.into()));

    // Nothing of a restricted chat, and nothing without a live key.
    sqlx::query(
        "INSERT INTO restricted_threads(conversation_id,owner_id,enabled,revision,policy_json,session_id,updated_at_ms)
         VALUES(?,?,1,1,'{}','synthetic',1)",
    )
    .bind(lab.c.to_string())
    .bind(owner.to_string())
    .execute(&store.pool)
    .await
    .unwrap();
    let value = today().await.unwrap();
    let hidden = serde_json::json!({"rows": [], "more": 1});
    assert_eq!((&value["questions"], &value["blockers"]), (&hidden, &empty));
    let inbox = &value["inbox"];
    assert_eq!(
        (inbox["rows"].as_array().unwrap().len(), &inbox["more"]),
        (19, &6.into())
    );
    assert!(!inbox.to_string().contains("Disk full"));
    let other = store.mcp_voice_today("ovk_other", resource, now).await;
    assert_eq!(other.unwrap_err(), "bridge_grant_revoked");
    lab.finish().await;
}

#[tokio::test]
async fn what_was_finished_in_the_last_day_is_listed_newest_first() {
    let lab = Lab::named("Home").await;
    for key in ["old", "first", "second", "open"] {
        let task = lab.task(key).await;
        if key != "open" {
            lab.agent(key, complete(task)).await.unwrap();
        }
    }
    // By the test's clock: a day and a minute ago, and an hour ago.
    for (key, ago) in [("old", 86_460_000), ("first", 3_600_000)] {
        sqlx::query(
            "UPDATE ledger_tasks SET completion=json_set(completion,'$.completed_ms',?1) WHERE task_key=?2",
        )
        .bind(lab_now() - ago)
        .bind(key)
        .execute(&lab.store().pool)
        .await
        .unwrap();
    }
    let finished = read(&lab).await.finished.unwrap();
    let titles: Vec<_> = finished.iter().map(|task| task.title.as_str()).collect();
    assert_eq!(titles, ["Task second", "Task first"]);
    assert_eq!(finished[0].conversation.title.as_deref(), Some("Home"));
    lab.finish().await;
}
