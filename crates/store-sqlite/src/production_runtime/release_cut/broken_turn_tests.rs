//! A turn that broke for a technical reason goes on once; nothing that may have acted unseen.
use super::super::ledger_fixture::{Cut, LedgerCase};
use super::*;
use orkestr_v2_contracts::{ConversationId, InputAuthor};

const LIMIT: &str = "execution-window-work-deadline";
const SHUTDOWN: &str = "isolated-runtime-shutdown";

fn soon() -> i64 {
    crate::conversation_resources::now_ms() + SETTLE_MS + 1_000
}

async fn pass(case: &LedgerCase) -> usize {
    case.store().continue_broken_turns(soon()).await.unwrap()
}

/// A running turn of a due timer occurrence, and its run.
async fn timer_turn(case: &LedgerCase) -> (ConversationId, Uuid) {
    let c = case.conversation("Broken").await;
    case.timer_input(&c, "daily").await;
    case.start_turn(&c, "turn-1").await;
    let run = case.running_run(&c).await.0;
    (c, run)
}

async fn execute(case: &LedgerCase, sql: &str, values: &[String]) {
    let mut db = case.store().pool.acquire().await.unwrap();
    let off = "PRAGMA foreign_keys=OFF";
    sqlx::query(off).execute(&mut *db).await.unwrap();
    let mut query = sqlx::query(sql);
    for value in values {
        query = query.bind(value);
    }
    query.execute(&mut *db).await.unwrap();
    let on = "PRAGMA foreign_keys=ON";
    sqlx::query(on).execute(&mut *db).await.unwrap();
}

#[tokio::test]
async fn a_cut_timer_turn_goes_on_once_with_the_order_to_check_first() {
    let case = LedgerCase::new().await;
    let (c, _) = timer_turn(&case).await;
    assert_eq!(pass(&case).await, 0, "still running");
    case.stop_turn(&c, SHUTDOWN, Cut::Platform).await;
    let early = soon() - SETTLE_MS;
    assert_eq!(case.store().continue_broken_turns(early).await.unwrap(), 0);
    assert_eq!(pass(&case).await, 1);
    assert_eq!(pass(&case).await, 0);
    let text = case.start_turn_text(&c, "turn-2").await;
    assert!(text.contains("Check at the receiver"), "{text}");
    // It counts towards the automatic runs of the chat.
    let mut tx = case.store().pool.begin().await.unwrap();
    let owner = case.owner().to_string();
    let count = continued_since(&mut tx, &owner, &c.to_string(), 0).await;
    assert_eq!(count.unwrap().0, 1);
    drop(tx);
    // A second break is left to the owner.
    case.stop_turn(&c, SHUTDOWN, Cut::Platform).await;
    assert_eq!(pass(&case).await, 0);
    case.finish().await;
}

#[tokio::test]
async fn a_lost_process_goes_on_and_an_old_one_does_not() {
    let case = LedgerCase::new().await;
    let (c, run) = timer_turn(&case).await;
    case.stop_turn(&c, "lost", Cut::Platform).await;
    assert_eq!(pass(&case).await, 0, "an unknown runtime stop");
    let now = crate::conversation_resources::now_ms();
    let (run, c, now) = (run.to_string(), c.to_string(), now.to_string());
    execute(
        &case,
        "DROP TRIGGER IF EXISTS production_cancellations_no_delete",
        &[],
    )
    .await;
    execute(
        &case,
        "DELETE FROM production_cancellations WHERE run_id=?",
        std::slice::from_ref(&run),
    )
    .await;
    execute(
        &case,
        "INSERT INTO production_run_lapses SELECT r.id,'w',r.owner_id,?2,'server','lease_expired_process_gone',
          'running',r.event_id,r.lease_generation,r.dispatch_fence,1,r.binding_generation,CAST(?3 AS INTEGER)
         FROM production_runs r WHERE r.id=?1",
        &[run, c, now],
    )
    .await;
    let late = soon() + LOOKBACK_MS;
    assert_eq!(case.store().continue_broken_turns(late).await.unwrap(), 0);
    assert_eq!(pass(&case).await, 1);
    case.finish().await;
}

#[tokio::test]
async fn the_owner_a_pause_and_the_limits_come_first() {
    let case = LedgerCase::new().await;
    let (c, _) = timer_turn(&case).await;
    case.owner_stop(&c).await;
    assert_eq!(pass(&case).await, 0, "stopped by the owner");
    case.finish().await;

    let case = LedgerCase::new().await;
    let (c, _) = timer_turn(&case).await;
    case.stop_turn(&c, LIMIT, Cut::Platform).await;
    let chat = [case.owner().to_string(), c.to_string()];
    execute(&case, "INSERT INTO conversation_timer_pauses(owner_id,conversation_id,pause_until_ms,updated_ms) VALUES(?,?,9000000000000,1)", &chat).await;
    assert_eq!(pass(&case).await, 0, "paused");
    execute(&case, "DELETE FROM conversation_timer_pauses", &[]).await;
    execute(&case, "INSERT INTO ledger_system_limits(owner_id,conversation_id,per_hour,per_day,max_hops,updated_ms) VALUES(?,?,0,0,0,1)", &chat).await;
    assert_eq!(pass(&case).await, 0, "automatic runs are off");
    execute(&case, "DELETE FROM ledger_system_limits", &[]).await;
    case.message(&c, "later", "wait", Some(InputAuthor::Owner), true)
        .await;
    assert_eq!(pass(&case).await, 0, "the owner wrote since");
    case.finish().await;
}

#[tokio::test]
async fn a_turn_that_may_have_acted_unseen_is_left_alone() {
    let case = LedgerCase::new().await;
    let (c, run) = timer_turn(&case).await;
    case.stop_turn(&c, LIMIT, Cut::Platform).await;
    let (run, chat) = (run.to_string(), c.to_string());
    let now = crate::conversation_resources::now_ms().to_string();
    let lease = "INSERT INTO desktop_leases(owner_id,conversation_id,desktop_slug,v1_thread_id,v1_lease_id,fencing_version,token_hash,
       state,expires_at_ms,acquired_at_ms,heartbeat_at_ms,ended_at_ms)
      VALUES(?,?,'desk','t','l',1,'h','released',CAST(?3 AS INTEGER),1,1,CAST(?3 AS INTEGER))";
    let owner = case.owner().to_string();
    execute(&case, lease, &[owner.clone(), chat.clone(), now]).await;
    assert_eq!(pass(&case).await, 0, "the chat held a desk");
    execute(&case, "DELETE FROM desktop_leases", &[]).await;

    let window = Uuid::new_v4().to_string();
    execute(&case, "INSERT INTO execution_windows(id,owner_id,conversation_id,generation,state,input_message_id,input_event_id,
       opened_at_ms,work_deadline_ms,expires_at_ms,boot_id,manager_ack_hash,context_id,incarnation_id,credential_hash,credential_expires_at)
      SELECT ?1,r.owner_id,r.conversation_id,1,'closed',r.message_id,r.event_id,1,870001,900001,?1,'',r.context_id,r.incarnation_id,'',''
      FROM production_runs r WHERE r.id=?2", &[window.clone(), run.clone()]).await;
    let operation = "INSERT INTO managed_operations
      SELECT ?1,r.owner_id,r.conversation_id,?2,r.id,r.session_id,r.context_id,r.incarnation_id,1,1,1,'','root_request_submit',?3,1,'submitted',1
      FROM production_runs r WHERE r.id=?4";
    let id = Uuid::new_v4().to_string();
    let values = |text: &str| [id.clone(), window.clone(), text.to_owned(), run.clone()];
    execute(&case, operation, &values("{\"run\":\"send\"}")).await;
    assert_eq!(pass(&case).await, 0, "the result never came");
    let result = case
        .message(
            &c,
            &format!("automatic-host-result-{id}"),
            "done",
            None,
            true,
        )
        .await
        .to_string();
    execute(
        &case,
        "UPDATE reasoning_inbox SET state='consumed' WHERE message_id=?",
        &[result],
    )
    .await;
    execute(
        &case,
        "UPDATE managed_operations SET request_json='{\"run\":\"orkestr-desk-form\"}'",
        &[],
    )
    .await;
    assert_eq!(pass(&case).await, 0, "the command names a desk");
    execute(
        &case,
        "UPDATE managed_operations SET request_json='{\"run\":\"list\"}'",
        &[],
    )
    .await;
    assert_eq!(pass(&case).await, 1);
    case.finish().await;
}

#[tokio::test]
async fn a_provider_that_was_down_is_waited_for() {
    let case = LedgerCase::new().await;
    let (c, run) = timer_turn(&case).await;
    case.stop_turn(&c, SHUTDOWN, Cut::Platform).await;
    let class = |class: &str| [run.to_string(), class.to_owned()];
    let insert =
        "INSERT OR REPLACE INTO production_failure_classes(event_id,run_id,class) VALUES('e',?,?)";
    execute(&case, insert, &class("policy")).await;
    assert_eq!(pass(&case).await, 0, "a refusal");
    execute(&case, insert, &class("quota")).await;
    assert_eq!(pass(&case).await, 0, "still down");
    let other = case.conversation("Other").await;
    case.running_turn(&other, "other").await;
    case.finish_turn(&other, "other").await;
    assert_eq!(pass(&case).await, 1, "another run succeeded");
    case.finish().await;
}

#[tokio::test]
async fn zeros_that_nobody_chose_leave_two_retries_a_day() {
    let case = LedgerCase::new().await;
    let (c, _) = timer_turn(&case).await;
    case.stop_turn(&c, SHUTDOWN, Cut::Platform).await;
    let (owner, chat) = (case.owner().to_string(), c.to_string());
    let zeros = "INSERT INTO ledger_system_limits(owner_id,conversation_id,per_hour,per_day,max_hops,updated_ms) VALUES(?,?,0,0,0,0)";
    execute(&case, zeros, &[owner.clone(), chat.clone()]).await;
    let count = |now: i64| {
        let (owner, chat, pool) = (owner.clone(), chat.clone(), case.store().pool.clone());
        async move {
            let mut db = pool.acquire().await.unwrap();
            let gate = crate::ledger::system_gate::at_limit(&mut db, &owner, &chat, now);
            gate.await.unwrap()
        }
    };
    assert_eq!(pass(&case).await, 1);
    assert!(!count(soon()).await, "one retry is left");
    let key = format!("{CONTINUATION_PREFIX}{}:{}", Uuid::new_v4(), Uuid::new_v4());
    let text = format!("{NOTE}again");
    case.message(&c, &key, &text, None, true).await;
    assert!(count(soon()).await);
    assert!(!count(soon() + DAY_MS).await, "the next day");
    case.finish().await;
}

#[tokio::test]
async fn a_provider_that_stays_down_gets_three_tries() {
    let case = LedgerCase::new().await;
    let (c, _) = timer_turn(&case).await;
    let other = case.conversation("Other").await;
    let insert = "INSERT INTO production_failure_classes(event_id,run_id,class) VALUES(?1,?1,?2)";
    for attempt in 1..=4 {
        let run = case.running_run(&c).await.0.to_string();
        case.stop_turn(&c, SHUTDOWN, Cut::Platform).await;
        execute(&case, insert, &[run, "provider".into()]).await;
        assert_eq!(pass(&case).await, 0, "still down");
        let key = format!("other-{attempt}");
        case.running_turn(&other, &key).await;
        case.finish_turn(&other, &key).await;
        if attempt == 4 {
            assert_eq!(pass(&case).await, 0, "three tries are used up");
        } else {
            assert_eq!(pass(&case).await, 1, "try {attempt}");
            case.start_turn(&c, &format!("try-{attempt}")).await;
        }
    }
    case.finish().await;
}

#[tokio::test]
async fn a_turn_the_host_job_took_is_left_to_it() {
    for taken in [true, false] {
        let case = LedgerCase::new().await;
        let (c, run) = timer_turn(&case).await;
        case.stop_turn(&c, LIMIT, Cut::Platform).await;
        let named = if taken { run } else { Uuid::new_v4() };
        let key = format!("deadline-continuation-{named}");
        case.message(&c, &key, "go on", None, true).await;
        assert_eq!(pass(&case).await, usize::from(!taken));
        case.finish().await;
    }
}

#[tokio::test]
async fn a_turn_of_a_timer_turned_off_stays_ended() {
    for change in [
        "UPDATE dormant_timers SET state='disabled',next_due_ms=NULL",
        "UPDATE dormant_timer_claims SET cancelled=1",
    ] {
        let case = LedgerCase::new().await;
        let (c, _) = timer_turn(&case).await;
        case.stop_turn(&c, SHUTDOWN, Cut::Platform).await;
        execute(&case, change, &[]).await;
        assert_eq!(pass(&case).await, 0, "{change}");
        case.finish().await;
    }
}
