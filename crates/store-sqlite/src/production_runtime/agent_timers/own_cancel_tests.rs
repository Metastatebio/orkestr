//! A timer turn that cancels its own timer ("done, stop checking") finishes: its lease renews,
//! its answer is accepted, and the host results behind it run. Until 2026-12-25 the cancel
//! fenced the turn that made it, so the answer was lost. A cancel by the owner still stops the
//! run at once, and one by another turn ends the occurrence that waits.
use super::super::super::observation_tests::input;
use super::super::super::thread_asks::tests::{finish, ready_in};
use super::*;
use crate::history_import::timers::{TimerControl, TimerControlRequest};
use orkestr_v2_contracts::{InputAuthor, MessageInput};
use std::time::Duration;

/// The timer fires now.
async fn fire(f: &Case, timer: Uuid) {
    sqlx::query("UPDATE dormant_timers SET next_due_ms=0 WHERE namespace=?")
        .bind(timer.to_string())
        .execute(&f.store.pool)
        .await
        .unwrap();
    let issuer = f.handle.authorize_timer_scheduler(timer).await.unwrap();
    f.handle
        .admit_authorized_timer_turn(&issuer, timer, false)
        .await
        .unwrap();
}
/// The timer fires and its Deep turn runs.
async fn fired(f: &Case, c: &ConversationId, timer: Uuid) -> ProviderAdmission {
    fire(f, timer).await;
    next_turn(f, c, "timer-turn").await
}
/// A one-time timer the agent set in an earlier turn.
async fn one_time(f: &Case, c: &ConversationId, g: &str) -> Uuid {
    let (_, turn) = asking_turn(f, c, "turn").await;
    let timer = f
        .store
        .create_agent_timer(g, c, &once("reminder", now_ms() + DAY))
        .await
        .unwrap()
        .timer
        .namespace;
    finish(f, c, &turn, "Set.", "turn").await;
    timer
}
async fn cancel(f: &Case, c: &ConversationId, g: &str, timer: Uuid) {
    let receipt = f
        .store
        .control_agent_timer(
            g,
            c,
            timer,
            &control("done", AgentTimerOperation::Cancel, None),
        )
        .await
        .unwrap();
    assert!(receipt.changed);
    assert_eq!(receipt.timer.state, "disabled");
}
async fn owner_control(f: &Case, timer: Uuid, action: TimerControl) {
    let revision: i64 = sqlx::query_scalar("SELECT revision FROM dormant_timers WHERE namespace=?")
        .bind(timer.to_string())
        .fetch_one(&f.store.pool)
        .await
        .unwrap();
    f.store
        .control_dormant_timer(
            &f.token,
            &f.owner,
            &TimerControlRequest {
                namespace: timer,
                expected_revision: revision,
                request_key: format!("owner-{revision}"),
                action,
            },
        )
        .await
        .unwrap();
}
/// The check every renewal, provider event and acceptance of a run makes.
async fn may_go_on(f: &Case, p: &ProviderAdmission) -> bool {
    let event: String = sqlx::query_scalar("SELECT event_id FROM production_runs WHERE id=?")
        .bind(p.run.run_id.to_string())
        .fetch_one(&f.store.pool)
        .await
        .unwrap();
    let mut conn = f.store.pool.acquire().await.unwrap();
    let held = super::super::super::cut_turn::run_held(&mut conn, &event)
        .await
        .unwrap();
    drop(conn);
    // The first provider event of the turn passes the same check.
    let appended = f
        .handle
        .append_provider_event(&f.owner, p, &input(p, 1, ProviderEvent::Started))
        .await;
    assert_eq!(appended.is_ok(), !held, "{appended:?}");
    !held
}

#[tokio::test]
async fn a_turn_that_cancels_its_own_timer_finishes_and_its_host_results_run() {
    for recurring in [false, true] {
        let f = setup().await;
        let c = f.conversation.clone();
        let g = grant(&f, &c).await;
        let timer = if recurring {
            owner_timer(&f, &c, "check").await
        } else {
            one_time(&f, &c, &g).await
        };
        let turn = fired(&f, &c, timer).await;
        // Its host request answers while it runs, and it stops the timer.
        cancel(&f, &c, &g, timer).await;
        f.store
            .admit_authenticated_attributed(
                &f.token,
                &f.owner,
                &c,
                &MessageInput {
                    client_message_id: "host-result".into(),
                    text: "Synthetic host result".into(),
                },
                None,
                Some(0),
                Some(&turn.run.run_id),
                Some(InputAuthor::V1Agent),
                None,
            )
            .await
            .unwrap();
        finish(&f, &c, &turn, "Done, stopped checking.", "timer-turn").await;
        // The host result behind it is no superseded one: the next turn takes it.
        let binding = f
            .handle
            .ensure_role_bindings(&f.owner, &c)
            .await
            .unwrap()
            .deep;
        let claim = f
            .handle
            .claim_next(&f.owner, &c, &binding.session_id, Duration::from_secs(60))
            .await
            .unwrap()
            .unwrap();
        assert!(!f
            .handle
            .retire_superseded_source_claim(&claim)
            .await
            .unwrap());
        f.handle
            .admit_run(
                &claim,
                &binding.session_id,
                binding.generation,
                "run-result",
            )
            .await
            .unwrap();
        // The timer itself is over.
        let state: (String, Option<i64>) =
            sqlx::query_as("SELECT state,next_due_ms FROM dormant_timers WHERE namespace=?")
                .bind(timer.to_string())
                .fetch_one(&f.store.pool)
                .await
                .unwrap();
        assert_eq!(state, ("disabled".into(), None));
    }
}

/// The renewal that was refused on 2026-12-25 at 20:04:01Z.
#[tokio::test]
async fn the_lease_of_a_turn_that_cancelled_its_own_timer_renews() {
    let f = setup().await;
    let c = f.conversation.clone();
    let g = grant(&f, &c).await;
    let timer = owner_timer(&f, &c, "check").await;
    fire(&f, timer).await;
    let binding = ready_in(&f, &c).await;
    let claim = f
        .handle
        .claim_next(&f.owner, &c, &binding.session_id, Duration::from_secs(60))
        .await
        .unwrap()
        .unwrap();
    let run = f
        .handle
        .admit_run(&claim, &binding.session_id, binding.generation, "run")
        .await
        .unwrap();
    let DispatchClaimResult::Reserved(reservation) = f
        .handle
        .claim_provider_dispatch(&run, "reserve")
        .await
        .unwrap()
    else {
        panic!("reserved")
    };
    let ExecutionConsumption::Dispatch(dispatch) =
        f.handle.consume_execution(&reservation).await.unwrap()
    else {
        panic!("dispatched")
    };
    let mut authority = f.handle.authorize_running_renewal(&dispatch).await.unwrap();
    let started = input(dispatch.provider(), 1, ProviderEvent::Started);
    f.handle
        .append_provider_event(&f.owner, dispatch.provider(), &started)
        .await
        .unwrap();
    cancel(&f, &c, &g, timer).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    f.handle.heartbeat_supervisor().await.unwrap();
    f.handle.renew_running(&mut authority).await.unwrap();
}

#[tokio::test]
async fn a_cancel_by_the_owner_still_stops_the_running_timer_turn() {
    for (own_first, action) in [
        (false, TimerControl::Disable),
        // The timer is off already: only the later control tells them apart.
        (true, TimerControl::Disable),
        (true, TimerControl::Stop),
    ] {
        let f = setup().await;
        let c = f.conversation.clone();
        let g = grant(&f, &c).await;
        let timer = owner_timer(&f, &c, "check").await;
        let turn = fired(&f, &c, timer).await;
        if own_first {
            cancel(&f, &c, &g, timer).await;
        }
        owner_control(&f, timer, action).await;
        assert!(!may_go_on(&f, &turn).await, "own first: {own_first}");
    }
}

#[tokio::test]
async fn a_cancel_by_another_turn_ends_an_occurrence_that_waits() {
    let f = setup().await;
    let c = f.conversation.clone();
    let g = grant(&f, &c).await;
    let timer = owner_timer(&f, &c, "check").await;
    let (binding, turn) = asking_turn(&f, &c, "turn").await;
    // The timer fires behind the running turn, which cancels it.
    fire(&f, timer).await;
    cancel(&f, &c, &g, timer).await;
    let event: String =
        sqlx::query_scalar("SELECT event_id FROM dormant_timer_inputs WHERE namespace=?")
            .bind(timer.to_string())
            .fetch_one(&f.store.pool)
            .await
            .unwrap();
    let mut conn = f.store.pool.acquire().await.unwrap();
    assert!(super::super::super::cut_turn::run_held(&mut conn, &event)
        .await
        .unwrap());
    drop(conn);
    finish(&f, &c, &turn, "Cancelled it.", "turn").await;
    assert!(f
        .handle
        .claim_next(&f.owner, &c, &binding.session_id, Duration::from_secs(60))
        .await
        .unwrap()
        .is_none());
}
