//! A message sent to the running task in the app is never lost with that task.
use super::super::tests::request;
use super::super::waiting::{hand_back_unwritten, waiting_tests as chat};
use super::*;
use crate::production_runtime::{cut_release::CutPassRule, tests::Case};

/// How far the message got before the task was lost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Got {
    Reserved,
    Consumed,
    Written,
    Confirmed,
}

async fn sent(got: Got) -> (Case, CodexSteeringAuthority, String) {
    let (f, a) = chat::working().await;
    let input = request(&f, &a, "from-app").await;
    let (receipt, reservation) = f
        .handle
        .steer_execution_authenticated(&f.token, &f.conversation, &input, Some(&a))
        .await
        .unwrap();
    assert_eq!(receipt.disposition, SteeringDisposition::Reserved);
    if got != Got::Reserved {
        let SteeringConsumption::Deliver(mut delivery) = f
            .handle
            .consume_codex_steering(reservation.unwrap())
            .await
            .unwrap()
        else {
            panic!()
        };
        if got != Got::Consumed {
            chat::write(&f, &mut delivery);
        }
        if got == Got::Confirmed {
            f.handle
                .acknowledge_codex_steering(*delivery, 1, true)
                .await
                .unwrap();
        }
    }
    (f, a, receipt.event_id.to_string())
}

/// The window ends as it does after a crash.
async fn window_ends(f: &Case) {
    let window = Uuid::new_v4();
    let mut tx = f.store.begin_writer().await.unwrap();
    sqlx::query("PRAGMA defer_foreign_keys=ON")
        .execute(&mut *tx)
        .await
        .unwrap();
    for statement in [
        "UPDATE execution_windows SET id=?",
        "UPDATE execution_window_inputs SET window_id=?",
    ] {
        sqlx::query(statement)
            .bind(window.to_string())
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    for _ in 0..2 {
        // No window lists it, so its caller has nothing to release.
        let back = hand_back_unwritten(&mut tx, &window).await.unwrap();
        assert!(back.is_empty());
    }
    tx.commit().await.unwrap();
}

/// Inbox state, delivery state, waiting window intents, lines in the chat.
async fn outcome(f: &Case, event: &str) -> (String, String, i64, i64) {
    sqlx::query_as(
        "SELECT i.state,s.state,(SELECT count(*) FROM execution_window_queue q WHERE q.event_id=i.event_id AND q.state='queued'),
          (SELECT count(*) FROM conversation_posts p WHERE p.conversation_id=i.conversation_id AND p.request_key='steer-unconfirmed:'||s.id)
         FROM reasoning_inbox i JOIN production_steering s ON s.event_id=i.event_id WHERE i.event_id=?",
    )
    .bind(event)
    .fetch_one(&f.store.pool)
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unread_message_gets_its_own_turn_and_an_unclear_one_a_line() {
    for (got, inbox, delivery, intents, lines) in [
        (Got::Reserved, "queued", "rejected", 1, 0),
        (Got::Consumed, "queued", "rejected", 1, 0),
        (Got::Written, "consumed", "delivery_unknown", 0, 1),
        (Got::Confirmed, "consumed", "acknowledged", 0, 0),
    ] {
        let (f, _a, event) = sent(got).await;
        window_ends(&f).await;
        assert_eq!(
            outcome(&f, &event).await,
            (inbox.into(), delivery.into(), intents, lines),
            "{got:?}"
        );
    }
}

/// The owner stopped the task: what was sent to it waits for the owner.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unread_message_stays_held_behind_a_stop() {
    let (f, a, event) = sent(Got::Consumed).await;
    let stop = request(&f, &a, "stop").await.control;
    f.handle
        .stop_execution_authenticated(&f.token, &f.conversation, &stop)
        .await
        .unwrap();
    window_ends(&f).await;
    assert_eq!(
        outcome(&f, &event).await,
        ("queued".into(), "rejected".into(), 0, 0)
    );
    let held: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ordinary_input_holds WHERE event_id=?")
            .bind(&event)
            .fetch_one(&f.store.pool)
            .await
            .unwrap();
    assert_eq!(held, 1);
}

/// A release stopped the task: the pass over its holds lets the message go,
/// also one that was never handed to the task.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_cut_lets_an_unread_message_go_once() {
    let (f, a, event) = sent(Got::Consumed).await;
    // This one waits behind the first and was only queued.
    let input = request(&f, &a, "second").await;
    let (second, _) = f
        .handle
        .steer_execution_authenticated(&f.token, &f.conversation, &input, Some(&a))
        .await
        .unwrap();
    assert_eq!(second.disposition, SteeringDisposition::QueuedOrdered);
    let stop = request(&f, &a, "release-synthetic").await.control;
    f.handle
        .stop_execution_authenticated(&f.token, &f.conversation, &stop)
        .await
        .unwrap();
    window_ends(&f).await;
    assert_eq!(outcome(&f, &event).await.2, 0);
    let boundary: String = sqlx::query_scalar("SELECT event_id FROM production_stop_boundaries")
        .fetch_one(&f.store.pool)
        .await
        .unwrap();
    let rule = CutPassRule {
        wait_for_resume: false,
        last: false,
    };
    let mut released = Vec::new();
    for _ in 0..2 {
        let pass = f
            .store
            .release_cut_holds(&boundary, rule, &Default::default(), 50)
            .await
            .unwrap();
        released.extend(pass.released.into_iter().map(|hold| hold.event_id));
    }
    let second = second.event_id.to_string();
    assert_eq!(released, [event.clone(), second.clone()]);
    for (event, delivery) in [(&event, "rejected"), (&second, "queued")] {
        assert_eq!(
            outcome(&f, event).await,
            ("queued".into(), delivery.into(), 1, 0)
        );
    }
}
