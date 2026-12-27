use crate::ledger::tests_fixture::*;
use orkestr_v2_contracts::{
    task_center::{SignalKind, Today},
    ConversationId, InputAuthor, MessageId, OwnerInputRetirementRequest,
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
        needs.map(|item| item.request.conversation_id).collect(),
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
        [vec![asks, asks], vec![failed.0], vec![runs.0, queued.0]]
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
    assert_eq!(
        chats(&today),
        [vec![asks, asks], vec![failed.0], Vec::new()]
    );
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
        rows.map(|row| (row.message_id, row.text, row.can_start))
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

    assert!(store
        .start_input_for_browser(browser, &lost.0, &lost.1)
        .await
        .unwrap());
    let again = store.start_input_for_browser(browser, &lost.0, &lost.1);
    assert!(!again.await.unwrap(), "it has its place already");
    let drop = OwnerInputRetirementRequest {
        request_key: format!("dropped-by-owner:{}", dropped.1),
        reason: "Dropped by the owner".into(),
    };
    store
        .retire_owner_input_for_browser(browser, &dropped.0, &dropped.1, &drop)
        .await
        .unwrap();
    assert!(!store
        .start_input_for_browser(browser, &dropped.0, &dropped.1)
        .await
        .unwrap());
    assert!(listed().await.is_empty());
    assert_eq!(chats(&read(&lab).await)[2].last(), Some(&lost.0 .0));
    lab.finish().await;
}
