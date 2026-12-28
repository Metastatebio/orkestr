use super::tests::{event, issue, read, write};
use super::*;
use crate::production_runtime::ledger_fixture::LedgerCase;
use orkestr_v2_contracts::InputAuthor;

fn about(source: &str, name: &str, id: &str) -> AlertEvent {
    AlertEvent {
        source: source.into(),
        name: name.into(),
        action_item: false,
        ..event(id, Severity::Warn)
    }
}

async fn open(case: &LedgerCase) -> Vec<String> {
    case.store().close_ended_alerts().await.unwrap();
    let alerts = read(case).await.alerts.into_iter();
    let mut open: Vec<_> = alerts
        .filter(|alert| alert.state == AlertState::Firing)
        .map(|alert| alert.name)
        .collect();
    open.sort();
    open
}

async fn input_of(case: &LedgerCase, message: &str) -> String {
    sqlx::query_scalar("SELECT event_id FROM reasoning_inbox WHERE message_id=?")
        .bind(message)
        .fetch_one(&case.store().pool)
        .await
        .unwrap()
}

async fn settle(case: &LedgerCase, input: &str) {
    sqlx::query(
        "INSERT INTO owner_input_retirements(id,owner_id,conversation_id,message_id,event_id,
           scope_sequence,request_key,reason,retired_at_ms,receipt_json)
         SELECT 'settled',?,conversation_id,message_id,event_id,sequence,'settled','Settled',1,'{}'
         FROM reasoning_inbox WHERE event_id=?",
    )
    .bind(case.owner().to_string())
    .bind(input)
    .execute(&case.store().pool)
    .await
    .unwrap();
}

/// The window of one message fails to open, then the message runs.
#[tokio::test]
async fn a_warning_about_one_message_closes_when_that_message_ran() {
    let case = LedgerCase::new().await;
    issue(&case).await;
    let chat = case.conversation("Late").await;
    let message = case
        .message(&chat, "late", "synthetic", Some(InputAuthor::Owner), true)
        .await
        .to_string();
    let pool = &case.store().pool;
    let input = input_of(&case, &message).await;
    let beside = case.conversation("Beside").await;
    let second = case
        .message(
            &beside,
            "second",
            "synthetic",
            Some(InputAuthor::Owner),
            true,
        )
        .await
        .to_string();
    let second_input = input_of(&case, &second).await;
    let (window, failure) = (Uuid::new_v4().to_string(), Uuid::new_v4().to_string());
    let (owner, c, at) = (
        case.owner().to_string(),
        chat.to_string(),
        crate::conversation_resources::now_ms(),
    );
    sqlx::query("INSERT INTO execution_windows(id,owner_id,conversation_id,generation,state,input_message_id,
        input_event_id,opened_at_ms,work_deadline_ms,expires_at_ms) VALUES(?1,?2,?3,1,'closed',?4,?5,?6,?6+870000,?6+900000)")
        .bind(&window).bind(&owner).bind(&c).bind(&message).bind(&input).bind(at).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO execution_window_open_failures(id,window_id,owner_id,conversation_id,generation,
        actor,decision,cause,hard_deadline_passed,reconciled_at_ms) VALUES(?,?,?,?,1,'server','abandon_unaccepted','credential_unbound',0,?)")
        .bind(&failure).bind(&window).bind(&owner).bind(&c).bind(at).execute(pool).await.unwrap();
    for (event, message) in [(&input, &message), (&second_input, &second)] {
        sqlx::query(
            "INSERT INTO execution_window_open_failure_inputs(event_id,failure_id,window_id,owner_id,
            conversation_id,request_key,semantic_digest,message_id,input_request_key,receipt_json)
            VALUES(?,?,?,?,?,'synthetic-window','synthetic',?,'late','{}')",
        )
        .bind(event)
        .bind(&failure)
        .bind(&window)
        .bind(&owner)
        .bind(&c)
        .bind(message)
        .execute(pool)
        .await
        .unwrap();
    }

    let lost = Uuid::new_v4().to_string();
    let opened = about("v2-window-open-failed", &window, "1");
    let queue = about("v2-window-queue-deferred", &input, "1");
    let unknown = about("v2-window-queue-withdrawn", &lost, "1");
    let other = about("synthetic:other", "other", "1");
    write(&case, &[opened, queue, unknown, other]).await;
    let mut all = vec![window.clone(), input.clone(), lost.clone(), "other".into()];
    all.sort();
    assert_eq!(open(&case).await, all, "nobody knows yet how it ended");

    case.run_queued_turn(&chat, "late").await;
    assert_eq!(open(&case).await, all, "a turn that runs is not an end");
    case.finish_turn(&chat, "late").await;
    let mut left = vec![window.clone(), lost.clone(), "other".into()];
    left.sort();
    assert_eq!(open(&case).await, left, "the window held a second message");
    settle(&case, &second_input).await;
    let mut left = vec![lost.clone(), "other".into()];
    left.sort();
    assert_eq!(open(&case).await, left);

    // A producer that is late with its warning opens nothing.
    write(&case, &[about("v2-window-queue-withdrawn", &input, "2")]).await;
    assert_eq!(open(&case).await, left);
    // An unknown end stays open whatever its age, and says so.
    sqlx::query("UPDATE operator_alerts SET updated_ms=updated_ms-?")
        .bind(QUIET_MS + 1000)
        .execute(pool)
        .await
        .unwrap();
    write(&case, &[about("synthetic:other", "new", "3")]).await;
    let mut left = vec![lost.clone(), "new".into()];
    left.sort();
    assert_eq!(open(&case).await, left);
    let alerts = read(&case).await.alerts;
    assert!(alerts.iter().any(|a| a.name == lost && a.end_unknown()));
    case.finish().await;
}

/// Only success or a settlement ends a message. A failed turn does not.
#[tokio::test]
async fn a_warning_stays_open_when_the_turn_failed_until_the_owner_settles_it() {
    let case = LedgerCase::new().await;
    issue(&case).await;
    let chat = case.conversation("Fails").await;
    case.running_turn(&chat, "fails").await;
    let (_, message) = case.running_run(&chat).await;
    let input = input_of(&case, &message.to_string()).await;
    write(&case, &[about("v2-window-queue-withdrawn", &input, "1")]).await;
    case.fail_turn(&chat).await;
    assert_eq!(open(&case).await, std::slice::from_ref(&input));

    settle(&case, &input).await;
    assert!(open(&case).await.is_empty());
    case.finish().await;
}
