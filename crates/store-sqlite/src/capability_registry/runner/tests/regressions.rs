use super::*;

async fn pass(store: &Store, owner: &OwnerId, at: i64) -> Result<()> {
    let mut tx = store.capability_runner_write().await?;
    shadow_pass(&mut tx, owner, at).await?;
    supervise_live_alerts(store, &mut tx, owner, at).await?;
    store.commit_capability_runner(tx).await
}

async fn count(store: &Store, query: &str) -> i64 {
    sqlx::query_scalar(query)
        .fetch_one(&store.pool)
        .await
        .unwrap()
}

fn unsupported_watcher(chat: &ConversationId, thread: &str) -> CapabilityProposal {
    let mut proposal = sample("watcher", "1.0.0", chat);
    manifest_change(&mut proposal, |m| {
        m["owner"]["thread"] = json!(thread);
        m["trigger"]["schedule"] = json!("Mon *-*-* 03:00");
    });
    proposal
}

#[tokio::test]
async fn cross_thread_owner_route_requires_coordinator_review() {
    let (_scratch, store, chat, owner) = fixture().await;
    let other = Uuid::new_v4().to_string();
    sqlx::query("INSERT INTO conversations(id,owner_id,standalone) VALUES(?,?,1)")
        .bind(&other)
        .bind(owner.to_string())
        .execute(&store.pool)
        .await
        .unwrap();
    let local = unsupported_watcher(&chat, &format!("thread:{chat}"));
    let cross = unsupported_watcher(&chat, "thread:sample-maintainer");
    let mut local = local;
    manifest_change(&mut local, |m| m["id"] = json!("example.local"));
    assert_eq!(
        store
            .propose_capability(BROWSER, &local)
            .await
            .unwrap()
            .required_tier,
        ReviewTier::T0
    );
    sqlx::query(
        "INSERT INTO conversation_lineage(owner_id,conversation_id,source_instance,source_thread_id,recorded_at_ms)
         VALUES(?,?,'fixture','sample-maintainer',?)",
    )
    .bind(owner.to_string()).bind(&other).bind(now_ms()).execute(&store.pool).await.unwrap();
    activate(&store, &cross).await;
    assert_eq!(
        count(
            &store,
            "SELECT required_tier FROM capability_versions WHERE capability_id='example.watcher'"
        )
        .await,
        ReviewTier::T1 as i64
    );

    // A second source can add the same alias after activation. The alert
    // must keep its original binding even though the alias is now ambiguous.
    sqlx::query(
        "INSERT INTO conversation_lineage(owner_id,conversation_id,source_instance,source_thread_id,recorded_at_ms)
         VALUES(?,?,'another-fixture','sample-maintainer',?)",
    )
    .bind(owner.to_string()).bind(chat.to_string()).bind(now_ms()).execute(&store.pool).await.unwrap();
    pass(&store, &owner, now_ms()).await.unwrap();
    let delivered: String = sqlx::query_scalar("SELECT conversation_id FROM conversation_posts")
        .fetch_one(&store.pool)
        .await
        .unwrap();
    assert_eq!(delivered, other);
}

#[tokio::test]
async fn registry_only_shadow_preserves_live_work_and_never_posts() {
    let (scratch, store, chat, owner) = registry_fixture().await;
    activate(&store, &sample("hook", "1.0.0", &chat)).await;
    activate(
        &store,
        &unsupported_watcher(&chat, &format!("thread:{chat}")),
    )
    .await;
    let now = now_ms();
    publish(&store, &owner, "live-event", now).await.unwrap();
    pass(&store, &owner, now).await.unwrap();
    store.close().await;

    let store = Store::open(&scratch.db())
        .await
        .unwrap()
        .with_capability_lock_operations(true);
    pass(&store, &owner, now + 16 * 60_000).await.unwrap();
    assert_eq!(
        count(&store, "SELECT count(*) FROM conversation_posts").await,
        0
    );
    assert_eq!(
        count(&store, "SELECT count(*) FROM operator_alerts").await,
        0
    );
    assert_eq!(
        count(
            &store,
            "SELECT count(*) FROM capability_effects WHERE shadow=1"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &store,
            "SELECT count(*) FROM capability_effects WHERE shadow=0"
        )
        .await,
        0
    );
    assert!(store
        .claim_hook_deliveries(&owner)
        .await
        .unwrap()
        .is_empty());

    let mismatched = store.clone().with_live_capability_runners(
        [(
            serde_json::from_value(json!("example.hook")).unwrap(),
            LiveRunner {
                package_sha256: proof("other"),
                target: TARGET,
            },
        )]
        .into(),
    );
    assert!(mismatched
        .claim_hook_deliveries(&owner)
        .await
        .unwrap()
        .is_empty());

    let live = qualify(store, TARGET, &["example.hook"]);
    let claim = live.claim_hook_deliveries(&owner).await.unwrap().remove(0);
    assert_eq!(claim.event_name, EVENT);
    assert!(live
        .prepare_capability_effect(claim.id, Uuid::from_u128(51))
        .await
        .unwrap()
        .is_none());
    assert!(live
        .prepare_capability_effect(claim.id, TARGET)
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn expired_prepared_effect_does_not_stall_unrelated_shadow_work() {
    let (_scratch, store, chat, owner) = fixture().await;
    activate(&store, &sample("hook", "1.0.0", &chat)).await;
    activate(&store, &sample("watcher", "1.0.0", &chat)).await;
    let now = now_ms();
    publish(&store, &owner, "uncertain", now).await.unwrap();
    publish(&store, &owner, "next", now).await.unwrap();
    let leased = hook(&store, &owner, now).await.remove(0);
    let target = Target::new(None).await;
    let original = store
        .prepare_capability_effect(leased.id, target.id())
        .await
        .unwrap()
        .unwrap();
    // The old target can no longer be replayed after its qualification changes.
    let rotated = qualify(store.clone(), Uuid::from_u128(51), &["example.hook"]);
    pass(&rotated, &owner, leased.deadline_at_ms).await.unwrap();
    pass(&rotated, &owner, now + 16 * 60_000).await.unwrap();
    let terminal: (String, String, bool) = sqlx::query_as(
        "SELECT effect_key,target_id,unconfirmed_at_ms IS NOT NULL FROM capability_effects WHERE shadow=0",
    ).fetch_one(&store.pool).await.unwrap();
    assert_eq!(
        terminal,
        (original.key().into(), target.id().to_string(), true)
    );
    assert_eq!(target.mutations().await, 0);
    assert!(
        count(
            &store,
            "SELECT count(*) FROM capability_effects WHERE shadow=1"
        )
        .await
            >= 2
    );
    let next = hook(&rotated, &owner, now + 16 * 60_000).await.remove(0);
    assert!(next.event_seq > leased.event_seq);
}

#[tokio::test]
async fn prepared_effects_with_no_returning_worker_end_after_the_replay_grace() {
    let (_scratch, store, chat, owner) = fixture().await;
    activate(&store, &sample("hook", "1.0.0", &chat)).await;
    let now = now_ms();
    publish(&store, &owner, "orphaned", now).await.unwrap();
    let leased = hook(&store, &owner, now).await.remove(0);
    let permit = store
        .prepare_capability_effect(leased.id, TARGET)
        .await
        .unwrap()
        .unwrap();
    pass(&store, &owner, leased.deadline_at_ms).await.unwrap();
    let retry_at: i64 =
        sqlx::query_scalar("SELECT retry_at_ms FROM capability_hook_cursors WHERE shadow=0")
            .fetch_one(&store.pool)
            .await
            .unwrap();
    pass(&store, &owner, retry_at + EFFECT_REPLAY_GRACE_MS)
        .await
        .unwrap();
    let terminal: (String, String, bool) = sqlx::query_as(
        "SELECT effect_key,target_id,unconfirmed_at_ms IS NOT NULL FROM capability_effects WHERE shadow=0",
    ).fetch_one(&store.pool).await.unwrap();
    assert_eq!(terminal, (permit.key().into(), TARGET.to_string(), true));
    assert_eq!(
        count(
            &store,
            "SELECT count(*) FROM capability_hook_failures WHERE failure_code='effect_unconfirmed'"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn activation_rejects_a_subscription_without_a_producer() {
    let (_scratch, store, chat, _) = fixture().await;
    let mut proposal = sample("hook", "1.0.0", &chat);
    manifest_change(&mut proposal, |m| {
        m["subscribes"] = json!([
            "capability.state_changed",
            "desk.started",
            "agent_session.stopped"
        ])
    });
    let package = install(&store, &proposal).await;
    health(&store, &proposal, &package, ProbeResult::Healthy)
        .await
        .unwrap();
    assert!(matches!(
        change(&store, &proposal, LifecycleAction::Activate).await,
        Err(ResourceError::Conflict(
            "capability_event_producer_unregistered"
        ))
    ));
}

#[tokio::test]
async fn rapid_health_failures_persist_alerts_and_release_the_registration() {
    let (_scratch, store, chat, _) = fixture().await;
    let proposal = sample("watcher", "1.0.0", &chat);
    let package = install(&store, &proposal).await;
    health(&store, &proposal, &package, ProbeResult::Healthy)
        .await
        .unwrap();
    change(&store, &proposal, LifecycleAction::Activate)
        .await
        .unwrap();
    for _ in 0..3 {
        health(&store, &proposal, &package, ProbeResult::Failed)
            .await
            .unwrap();
    }
    assert_eq!(
        count(&store, "SELECT count(*) FROM capability_watch_timers").await,
        0
    );
    assert_eq!(count(&store, "SELECT count(*) FROM capability_events WHERE json_extract(payload,'$.transition')='disabled_after_failed_health'").await, 1);
    assert_eq!(
        count(
            &store,
            "SELECT count FROM operator_alerts WHERE name='health_failed'"
        )
        .await,
        3
    );
    assert_eq!(
        count(
            &store,
            "SELECT count(*) FROM capability_shadow_alerts WHERE name='health_failed'"
        )
        .await,
        3
    );
}

#[tokio::test]
async fn critical_health_posts_and_unmatched_route_reaches_digest_and_operator() {
    let (_scratch, store, chat, owner) = fixture().await;
    let mut proposal = sample("watcher", "1.0.0", &chat);
    manifest_change(&mut proposal, |m| {
        m["owner"]["thread"] = json!(format!("thread:{chat}"));
        m["alert_route"]["default"] = json!("crit");
    });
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
    let mut missing = unsupported_watcher(&chat, "thread:missing");
    manifest_change(&mut missing, |m| m["id"] = json!("example.missing"));
    activate(&store, &missing).await;
    pass(&store, &owner, now_ms()).await.unwrap();
    assert_eq!(
        count(&store, "SELECT count(*) FROM conversation_posts").await,
        1
    );
    assert_eq!(
        count(&store, "SELECT count(*) FROM capability_thread_alerts").await,
        0
    );
    assert_eq!(count(&store, "SELECT count(*) FROM operator_alerts WHERE name='alert_route_unavailable' AND action_item=1").await, 1);
    assert_eq!(count(&store, "SELECT count(*) FROM operator_alerts WHERE name='schedule_unsupported_route_fallback' AND action_item=0").await, 1);
}

#[tokio::test]
async fn recurring_incidents_post_once_until_case_changes() {
    let (_scratch, store, chat, owner) = fixture().await;
    let mut proposal = sample("watcher", "1.0.0", &chat);
    manifest_change(&mut proposal, |m| {
        m["owner"]["thread"] = json!(format!("thread:{chat}"))
    });
    activate(&store, &proposal).await;
    let now = now_ms();
    for at in [now + 16 * 60_000, now + 32 * 60_000] {
        let run = watch(&store, &owner, at).await.remove(0);
        finish(
            &store,
            run.id,
            RunOutcome::Failed(FailureCode::WorkerFailed),
            at,
        )
        .await
        .unwrap();
    }
    pass(&store, &owner, now + 32 * 60_000).await.unwrap();
    assert_eq!(
        count(&store, "SELECT count(*) FROM conversation_posts").await,
        1
    );
    assert_eq!(
        count(
            &store,
            "SELECT count FROM operator_alerts WHERE name='watcher_failed'"
        )
        .await,
        2
    );
    assert_eq!(count(&store, "SELECT count FROM operator_alerts WHERE name='watcher_failed_repeat' AND action_item=0").await, 1);
    let mut tx = store.capability_runner_write().await.unwrap();
    alerts::resolve(
        &mut tx,
        &owner.to_string(),
        proposal.manifest.v1(),
        "watcher_failed",
        now + 40 * 60_000,
    )
    .await
    .unwrap();
    store.commit_capability_runner(tx).await.unwrap();
    let at = now + 48 * 60_000;
    let run = watch(&store, &owner, at).await.remove(0);
    finish(
        &store,
        run.id,
        RunOutcome::Failed(FailureCode::WorkerFailed),
        at,
    )
    .await
    .unwrap();
    pass(&store, &owner, at).await.unwrap();
    assert_eq!(
        count(&store, "SELECT count(*) FROM conversation_posts").await,
        2
    );
}
