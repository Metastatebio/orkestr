use crate::ledger::tests_fixture::*;
use orkestr_v2_contracts::{
    ledger::RequestOpen,
    task_center::{SignalKind, Today},
    ConversationId, InputAuthor,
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
