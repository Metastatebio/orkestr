//! A waiting message of the owner passes timers and agents' notes
//! (`runtime::inbox_order`); everything else keeps its arrival order.
use super::deep_groups_tests::{admit, busy, dispatch, finish, owner, queued, say, start};
use super::tests::{ready, setup, Case};
use super::*;
use crate::runtime::inbox_order::Queue;
use orkestr_v2_contracts::{ExecutionPhase, InputAuthor, MessageId, Receipt};
use std::time::Duration;

async fn note(f: &Case, key: &str) -> Receipt {
    say(
        f,
        key,
        "a note of another agent",
        Some(InputAuthor::V1Agent),
    )
    .await
}

/// `receipt` as an occurrence of a durable timer.
async fn timer(f: &Case, receipt: &Receipt) {
    let mut connection = f.store.pool.acquire().await.unwrap();
    sqlx::query("PRAGMA foreign_keys=OFF")
        .execute(&mut *connection)
        .await
        .unwrap();
    sqlx::query("INSERT INTO dormant_timer_inputs(claim_id,owner_id,namespace,generation,input_digest,message_id,event_id,scope_sequence) VALUES(?,?,?,1,?,?,?,?)")
        .bind(Uuid::new_v4().to_string()).bind(f.owner.to_string()).bind(Uuid::new_v4().to_string())
        .bind("0".repeat(64)).bind(receipt.message_id.to_string()).bind(receipt.event_id.to_string()).bind(receipt.sequence)
        .execute(&mut *connection).await.unwrap();
    sqlx::query("PRAGMA foreign_keys=ON")
        .execute(&mut *connection)
        .await
        .unwrap();
}

/// Run the next input to its accepted end; returns the input it took.
async fn turn(f: &Case, key: &str) -> MessageId {
    let run = admit(f, key).await.unwrap();
    dispatch(f, &run, &format!("{key}-reserve")).await;
    start(f, &run.provider).await;
    let status = f
        .store
        .execution_status(&f.owner, &f.conversation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        status.run_id,
        Some(run.provider.run.run_id.clone()),
        "{key}"
    );
    assert_eq!(status.phase, ExecutionPhase::Running, "{key}");
    let message: String = sqlx::query_scalar("SELECT message_id FROM production_runs WHERE id=?")
        .bind(run.provider.run.run_id.to_string())
        .fetch_one(&f.store.pool)
        .await
        .unwrap();
    finish(f, &run.provider, &format!("{key}-accept")).await;
    MessageId(Uuid::parse_str(&message).unwrap())
}

#[tokio::test]
async fn the_owner_passes_timers_and_notes_which_then_run_in_their_order() {
    let f = setup().await;
    let first = busy(&f).await;
    let occurrence = say(&f, "timer:occurrence", "timer text", None).await;
    timer(&f, &occurrence).await;
    let note = note(&f, "note").await;
    let asked = owner(&f, "question").await;
    finish(&f, &first, "accept-first").await;
    assert_eq!(turn(&f, "one").await, asked.message_id);
    assert_eq!(turn(&f, "two").await, occurrence.message_id);
    assert_eq!(turn(&f, "three").await, note.message_id);
    assert_eq!(queued(&f).await, 0);
}

#[tokio::test]
async fn people_keep_their_order_and_notes_alone_are_not_reordered() {
    let f = setup().await;
    let first = busy(&f).await;
    let early = note(&f, "early").await;
    let member = say(&f, "member", "member asks", Some(InputAuthor::Member)).await;
    finish(&f, &first, "accept-first").await;
    // No message of the owner waits: plain arrival order.
    assert_eq!(turn(&f, "one").await, early.message_id);
    let late = note(&f, "late").await;
    let second = say(&f, "member-2", "member asks", Some(InputAuthor::Member)).await;
    let asked = owner(&f, "question").await;
    assert_eq!(turn(&f, "two").await, member.message_id);
    assert_eq!(turn(&f, "three").await, second.message_id);
    assert_eq!(turn(&f, "four").await, asked.message_id);
    assert_eq!(turn(&f, "five").await, late.message_id);
}

#[tokio::test]
async fn a_note_claimed_before_the_owner_wrote_is_still_admitted() {
    let f = setup().await;
    let binding = ready(&f).await;
    let note = note(&f, "note").await;
    let lease = Duration::from_secs(60);
    let claim = f
        .handle
        .claim_next(&f.owner, &f.conversation, &binding.session_id, lease)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.message_id, note.message_id);
    owner(&f, "question").await;
    f.handle
        .admit_run(&claim, &binding.session_id, binding.generation, "note-run")
        .await
        .unwrap();
}

#[tokio::test]
async fn a_result_of_the_owners_turn_passes_the_note_that_turn_passed() {
    let f = setup().await;
    let first = busy(&f).await;
    let waiting = note(&f, "note").await;
    owner(&f, "question").await;
    finish(&f, &first, "accept-first").await;
    let run = admit(&f, "owner-run").await.unwrap();
    dispatch(&f, &run, "owner-reserve").await;
    start(&f, &run.provider).await;
    let result = note(&f, "automatic-host-result-synthetic").await;
    sqlx::query("INSERT INTO source_admission_fences(message_id,expected_provider_generation,source_run_id,source_native_session_id,source_provider,source_binding_generation) SELECT ?,0,id,native_session_id,provider_kind,binding_generation FROM production_runs WHERE id=?")
        .bind(result.message_id.to_string())
        .bind(run.provider.run.run_id.to_string())
        .execute(&f.store.pool)
        .await
        .unwrap();
    finish(&f, &run.provider, "owner-accept").await;
    assert_eq!(turn(&f, "result").await, result.message_id);
    assert_eq!(turn(&f, "note-turn").await, waiting.message_id);
}

#[tokio::test]
async fn only_automatic_inputs_can_be_passed() {
    let f = setup().await;
    let member = say(&f, "member", "member asks", Some(InputAuthor::Member)).await;
    let note = note(&f, "note").await;
    let asked = owner(&f, "question").await;
    let conversation = f.conversation.to_string();
    let queue = Queue {
        conversation: &conversation,
        window: None,
        slot_claimant: None,
    };
    let mut connection = f.store.pool.acquire().await.unwrap();
    assert_eq!(
        queue.next(&mut connection).await.unwrap(),
        Some(member.sequence)
    );
    for (sequence, expected) in [
        (member.sequence, true),
        (note.sequence, false),
        (asked.sequence, false),
    ] {
        assert_eq!(
            queue.in_order(&mut connection, sequence).await.unwrap(),
            expected
        );
    }
    sqlx::query("UPDATE reasoning_inbox SET state='consumed' WHERE sequence=?")
        .bind(member.sequence)
        .execute(&mut *connection)
        .await
        .unwrap();
    assert_eq!(
        queue.next(&mut connection).await.unwrap(),
        Some(asked.sequence)
    );
    assert!(queue
        .in_order(&mut connection, asked.sequence)
        .await
        .unwrap());
}
