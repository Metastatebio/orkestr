use super::*;
use crate::capability_registry::tests::{
    change, fixture, health, install, sample, Scratch, BROWSER,
};
use orkestr_v2_contracts::capability::registry::*;
use serde_json::json;

const HOOK_EVENT: &str = "fixture.received";

async fn activate(store: &Store, proposal: &CapabilityProposal) {
    let package = install(store, proposal).await;
    health(store, proposal, &package, ProbeResult::Healthy)
        .await
        .unwrap();
    change(store, proposal, LifecycleAction::Activate)
        .await
        .unwrap();
}

/// A watcher whose trigger is changed after `sample` built the base manifest.
fn watcher_with(chat: &ConversationId, trigger: serde_json::Value) -> CapabilityProposal {
    let mut proposal = sample("watcher", "1.0.0", chat);
    let mut body = serde_json::to_value(&proposal.manifest).unwrap();
    body["trigger"] = trigger;
    proposal.manifest = serde_json::from_value(body).unwrap();
    proposal
}

async fn effects(store: &Store) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM capability_effects")
        .fetch_one(&store.pool)
        .await
        .unwrap()
}

async fn alerts(store: &Store, name: &str) -> Vec<(String, bool, String, String)> {
    sqlx::query_as(
        "SELECT severity,action_item,action,state FROM operator_alerts WHERE name=? ORDER BY id",
    )
    .bind(name)
    .fetch_all(&store.pool)
    .await
    .unwrap()
}

fn base() -> i64 {
    now_ms()
}

#[tokio::test]
async fn restart_recovers_a_pending_timer_and_a_leased_hook_with_one_effect_each() {
    let (scratch, store, chat, owner) = fixture().await;
    activate(&store, &sample("watcher", "1.0.0", &chat)).await;
    activate(&store, &sample("hook", "1.0.0", &chat)).await;
    let now = base();
    let synced = store.sync_capability_runner(now).await.unwrap();
    assert_eq!(
        (synced.schedules_created, synced.subscriptions_created),
        (1, 1)
    );
    store
        .publish_capability_event(&owner, HOOK_EVENT, "e1", &json!({"n": 1}))
        .await
        .unwrap();
    // A runner claims the delivery and the process dies before reporting.
    let first = store.claim_hook_deliveries(now, 10).await.unwrap();
    assert_eq!(first.len(), 1);
    assert!(store
        .claim_hook_deliveries(now + 1, 10)
        .await
        .unwrap()
        .is_empty());
    store.close().await;

    let store = Store::open(&scratch.db()).await.unwrap();
    assert_eq!(
        store.sync_capability_runner(now + 1).await.unwrap(),
        RunnerSync::default(),
        "recovery creates nothing twice"
    );
    // The leased event is delivered again once its lease lapsed.
    let later = now + 16 * 60_000;
    let again = store.claim_hook_deliveries(later, 10).await.unwrap();
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].event_seq, first[0].event_seq);
    assert_eq!(again[0].effect_key, first[0].effect_key);
    // The pending timer survived and is claimed at its slot.
    let claims = store.claim_watcher_runs(later).await.unwrap();
    assert_eq!(claims.len(), 1);
    assert_eq!(
        store
            .finish_watcher_run(claims[0].run_id, &RunOutcome::Succeeded, later)
            .await
            .unwrap(),
        Completion::Applied
    );
    assert_eq!(
        store
            .complete_hook_delivery(
                again[0].capability_seq,
                again[0].event_seq,
                &RunOutcome::Succeeded,
                later
            )
            .await
            .unwrap(),
        Completion::Applied
    );
    assert_eq!(effects(&store).await, 2);
    assert!(store
        .claim_hook_deliveries(later + 1, 10)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn replaying_an_event_and_its_report_twice_has_one_effect() {
    let (_scratch, store, chat, owner) = fixture().await;
    activate(&store, &sample("hook", "1.0.0", &chat)).await;
    let now = base();
    store.sync_capability_runner(now).await.unwrap();
    let sent = store
        .publish_capability_event(&owner, HOOK_EVENT, "same", &json!({"a": 1}))
        .await
        .unwrap();
    let replay = store
        .publish_capability_event(&owner, HOOK_EVENT, "same", &json!({"a": 1}))
        .await
        .unwrap();
    assert!(!sent.duplicate && replay.duplicate && replay.seq == sent.seq);
    assert!(matches!(
        store
            .publish_capability_event(&owner, HOOK_EVENT, "same", &json!({"a": 2}))
            .await,
        Err(ResourceError::Conflict("capability_event_key_reuse"))
    ));
    assert!(matches!(
        store
            .publish_capability_event(&owner, "NotTyped", "k", &json!({}))
            .await,
        Err(ResourceError::Invalid)
    ));
    // Two runners hold the same event across a lease expiry and both report.
    let a = store
        .claim_hook_deliveries(now, 10)
        .await
        .unwrap()
        .remove(0);
    let b = store
        .claim_hook_deliveries(now + 61_000, 10)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(a.effect_key, b.effect_key);
    let done = |at| {
        store.complete_hook_delivery(a.capability_seq, a.event_seq, &RunOutcome::Succeeded, at)
    };
    assert_eq!(done(now + 62_000).await.unwrap(), Completion::Applied);
    assert_eq!(done(now + 63_000).await.unwrap(), Completion::Duplicate);
    assert_eq!(effects(&store).await, 1);
}

#[tokio::test]
async fn exhausted_hook_delivery_dead_letters_and_alerts_the_owner_route() {
    let (_scratch, store, chat, owner) = fixture().await;
    activate(&store, &sample("hook", "1.0.0", &chat)).await;
    let mut now = base();
    store.sync_capability_runner(now).await.unwrap();
    for key in ["poison", "next"] {
        store
            .publish_capability_event(&owner, HOOK_EVENT, key, &json!({}))
            .await
            .unwrap();
    }
    let mut last = None;
    for attempt in 1..=HOOK_ATTEMPTS {
        let claim = store
            .claim_hook_deliveries(now, 10)
            .await
            .unwrap()
            .remove(0);
        assert_eq!(claim.attempt, attempt);
        let result = store
            .complete_hook_delivery(
                claim.capability_seq,
                claim.event_seq,
                &RunOutcome::Failed("boom\nline".into()),
                now,
            )
            .await
            .unwrap();
        if let Completion::RetryAt(at) = result {
            assert!(store
                .claim_hook_deliveries(at - 1, 10)
                .await
                .unwrap()
                .is_empty());
            now = at;
        }
        last = Some(result);
    }
    assert_eq!(last, Some(Completion::DeadLettered));
    assert_eq!(effects(&store).await, 0);
    let rows = alerts(&store, "hook_dead_letter").await;
    assert_eq!(rows.len(), 1);
    // The default route is info; a dead letter still raises an action item.
    assert_eq!(rows[0].0, "warn");
    assert!(rows[0].1 && rows[0].2.contains("thread:sample-maintainer") && rows[0].3 == "firing");
    // The poison event no longer blocks the subscriber.
    let next = store.claim_hook_deliveries(now, 10).await.unwrap();
    assert_eq!(next.len(), 1);
    assert!(next[0].payload == "{}" && next[0].attempt == 1);
    let dead: i64 =
        sqlx::query_scalar("SELECT count(*) FROM capability_hook_failures WHERE state='dead'")
            .fetch_one(&store.pool)
            .await
            .unwrap();
    assert_eq!(dead, 1);
}

#[tokio::test]
async fn disabling_a_capability_releases_its_schedule_and_subscription() {
    let (_scratch, store, chat, owner) = fixture().await;
    let watcher = sample("watcher", "1.0.0", &chat);
    let hook = sample("hook", "1.0.0", &chat);
    activate(&store, &watcher).await;
    activate(&store, &hook).await;
    let now = base();
    store.sync_capability_runner(now).await.unwrap();
    store
        .publish_capability_event(&owner, HOOK_EVENT, "e", &json!({}))
        .await
        .unwrap();
    let hook_claim = store
        .claim_hook_deliveries(now, 10)
        .await
        .unwrap()
        .remove(0);
    let watch_claim = store
        .claim_watcher_runs(now + 16 * 60_000)
        .await
        .unwrap()
        .remove(0);

    change(&store, &watcher, LifecycleAction::Disable)
        .await
        .unwrap();
    change(&store, &hook, LifecycleAction::Disable)
        .await
        .unwrap();
    let released = store.sync_capability_runner(now + 1).await.unwrap();
    assert_eq!(
        (released.schedules_released, released.subscriptions_released),
        (1, 1)
    );
    assert!(store
        .claim_watcher_runs(now + 60 * 60_000)
        .await
        .unwrap()
        .is_empty());
    assert!(store
        .claim_hook_deliveries(now + 60 * 60_000, 10)
        .await
        .unwrap()
        .is_empty());
    // Late reports from the released runners cannot write.
    assert_eq!(
        store
            .finish_watcher_run(watch_claim.run_id, &RunOutcome::Succeeded, now)
            .await
            .unwrap(),
        Completion::Released
    );
    assert_eq!(
        store
            .complete_hook_delivery(
                hook_claim.capability_seq,
                hook_claim.event_seq,
                &RunOutcome::Succeeded,
                now
            )
            .await
            .unwrap(),
        Completion::Released
    );
    assert_eq!(effects(&store).await, 0);
}

#[tokio::test]
async fn watcher_deadline_retry_and_exhaustion_use_the_durable_timer() {
    let (_scratch, store, chat, _) = fixture().await;
    let proposal = watcher_with(
        &chat,
        json!({"schedule":"*:0/15","deadline":"1m","overlap":"skip","retry":{"max_attempts":2,"backoff":"10s"}}),
    );
    activate(&store, &proposal).await;
    let now = base();
    store.sync_capability_runner(now).await.unwrap();
    let slot = now + 15 * 60_000 - now % 60_000; // upper bound; the real slot is claimed below
    let due = slot + 15 * 60_000;
    let first = store.claim_watcher_runs(due).await.unwrap().remove(0);
    assert_eq!(first.attempt, 1);
    assert_eq!(first.deadline_at_ms, due + 60_000);
    assert!(store.claim_watcher_runs(due + 1).await.unwrap().is_empty());
    // The runner hangs. After the deadline Core fails the attempt and retries.
    let overdue = first.deadline_at_ms;
    assert!(store.claim_watcher_runs(overdue).await.unwrap().is_empty());
    let retry = store
        .claim_watcher_runs(overdue + 10_000)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(
        (
            retry.attempt,
            retry.scheduled_at_ms,
            retry.effect_key.as_str()
        ),
        (2, first.scheduled_at_ms, first.effect_key.as_str())
    );
    // The hung first runner reports late and cannot write.
    assert_eq!(
        store
            .finish_watcher_run(first.run_id, &RunOutcome::Succeeded, overdue + 11_000)
            .await
            .unwrap(),
        Completion::Released
    );
    assert_eq!(effects(&store).await, 0);
    assert_eq!(
        store
            .finish_watcher_run(
                retry.run_id,
                &RunOutcome::Failed("still down".into()),
                overdue + 12_000
            )
            .await
            .unwrap(),
        Completion::DeadLettered
    );
    let rows = alerts(&store, "watcher_failed").await;
    assert_eq!(rows.len(), 1);
    assert!(rows[0].1 && rows[0].2.contains("thread:sample-maintainer"));
    // The next slot still runs after exhaustion, and success resolves the alert.
    let later = overdue + 30 * 60_000;
    let next = store.claim_watcher_runs(later).await.unwrap().remove(0);
    assert_eq!(next.attempt, 1);
    assert_eq!(
        store
            .finish_watcher_run(next.run_id, &RunOutcome::Succeeded, later)
            .await
            .unwrap(),
        Completion::Applied
    );
    assert_eq!(effects(&store).await, 1);
    assert_eq!(alerts(&store, "watcher_failed").await[0].3, "resolved");
}

#[tokio::test]
async fn overlap_skip_drops_the_slot_and_queue_runs_it_once_after() {
    for (overlap, queued_runs) in [("skip", 0), ("queue", 1)] {
        let (_scratch, store, chat, _) = fixture().await;
        let proposal = watcher_with(
            &chat,
            json!({"schedule":"*:0/15","deadline":"1h","overlap":overlap}),
        );
        activate(&store, &proposal).await;
        let now = base();
        store.sync_capability_runner(now).await.unwrap();
        let due = now + 15 * 60_000;
        let running = store.claim_watcher_runs(due).await.unwrap().remove(0);
        let during = due + 16 * 60_000;
        assert!(store.claim_watcher_runs(during).await.unwrap().is_empty());
        assert_eq!(
            store
                .finish_watcher_run(running.run_id, &RunOutcome::Succeeded, during + 1)
                .await
                .unwrap(),
            Completion::Applied
        );
        let extra = store.claim_watcher_runs(during + 2).await.unwrap();
        assert_eq!(extra.len(), queued_runs, "{overlap}");
        assert_eq!(store.claim_watcher_runs(during + 3).await.unwrap().len(), 0);
    }
}

#[tokio::test]
async fn failed_health_raises_one_deduped_alert_and_recovery_resolves_it() {
    let (_scratch, store, chat, _) = fixture().await;
    let proposal = sample("watcher", "1.0.0", &chat);
    let package = install(&store, &proposal).await;
    health(&store, &proposal, &package, ProbeResult::Healthy)
        .await
        .unwrap();
    change(&store, &proposal, LifecycleAction::Activate)
        .await
        .unwrap();
    health(&store, &proposal, &package, ProbeResult::Failed)
        .await
        .unwrap();
    let now = base();
    assert_eq!(store.raise_capability_health_alerts(now).await.unwrap(), 1);
    assert_eq!(
        store.raise_capability_health_alerts(now + 1).await.unwrap(),
        1
    );
    let rows = alerts(&store, "health_failed").await;
    // Routine failure follows the info route: a digest line, not an action item.
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].0.as_str(), rows[0].1), ("info", false));
    let count: i64 =
        sqlx::query_scalar("SELECT count FROM operator_alerts WHERE name='health_failed'")
            .fetch_one(&store.pool)
            .await
            .unwrap();
    assert_eq!(count, 1, "the same observation does not repeat");
    health(&store, &proposal, &package, ProbeResult::Healthy)
        .await
        .unwrap();
    store.raise_capability_health_alerts(base()).await.unwrap();
    assert_eq!(alerts(&store, "health_failed").await[0].3, "resolved");
}

#[tokio::test]
async fn unsupported_schedule_is_refused_with_an_alert_not_guessed() {
    let (_scratch, store, chat, _) = fixture().await;
    let proposal = watcher_with(
        &chat,
        json!({"schedule":"Mon *-*-* 03:00","deadline":"1m","overlap":"skip"}),
    );
    activate(&store, &proposal).await;
    let report = store.sync_capability_runner(base()).await.unwrap();
    assert_eq!((report.schedules_created, report.refused_schedules), (0, 1));
    assert_eq!(alerts(&store, "schedule_unsupported").await.len(), 1);
}

#[tokio::test]
async fn nothing_runs_or_holds_a_schedule_unless_active_and_writes_follow_the_fence() {
    let (_scratch, store, chat, _) = fixture().await;
    let proposal = sample("watcher", "1.0.0", &chat);
    install(&store, &proposal).await; // installed, not active
    assert_eq!(
        store.sync_capability_runner(base()).await.unwrap(),
        RunnerSync::default()
    );
    let held = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let probe = held.clone();
    let store =
        store.with_capability_write_fence(move || probe.load(std::sync::atomic::Ordering::SeqCst));
    assert!(matches!(
        store.claim_watcher_runs(base()).await,
        Err(ResourceError::Conflict("capability_maintenance"))
    ));
    held.store(false, std::sync::atomic::Ordering::SeqCst);
    assert!(store.claim_watcher_runs(base()).await.unwrap().is_empty());
    let _ = (Scratch::new, BROWSER);
}
