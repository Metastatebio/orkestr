use super::*;
use crate::capability_registry::{
    dispatch::*,
    read::{
        deadline_effect::{self, ContinuationRequest, DeadlineReceipt},
        publication, Query, ReadRequest, Route,
    },
    runner::LiveRunner,
};
use crate::conversation_resources::now_ms;
use serde_json::json;

async fn register(store: &Store, proposal: &CapabilityProposal) -> PackageEvidence {
    let package = install(store, proposal).await;
    health(store, proposal, &package, ProbeResult::Healthy)
        .await
        .unwrap();
    change(store, proposal, LifecycleAction::Activate)
        .await
        .unwrap();
    package
}

#[tokio::test]
async fn app_links_effect_replays_before_loading_and_grant_revocation_fences_it() {
    let mut lab = setup().await;
    lab.store = lab.store.with_capability_lock_operations(true);
    lab.store.save_session(BROWSER, &lab.owner).await.unwrap();
    let chat = &lab.conversation;
    let mut proposal = sample("host_tool", "1.0.0", chat);
    let mut manifest = serde_json::to_value(&proposal.manifest).unwrap();
    manifest["id"] = json!("orkestr.app-links");
    manifest["state"] = serde_json::Value::Null;
    manifest["permissions"] = json!([publication::PERMISSION]);
    manifest["operations"][0]["name"] = json!("install");
    manifest["operations"][0]["permissions"] = json!([publication::PERMISSION]);
    proposal.manifest = serde_json::from_value(manifest).unwrap();
    let package = register(&lab.store, &proposal).await;
    grant(&lab.store, &proposal, chat, true).await.unwrap();
    let issue = lab
        .store
        .issue_agent_timer_grant(&lab.token, &lab.owner, chat)
        .await
        .unwrap();
    let (_, turn) = asking_turn(&lab, chat, "publish-links").await;
    let broker = DispatchBroker {
        deployment: Uuid::new_v4(),
        id: Uuid::new_v4(),
        owner: lab.owner.clone(),
    };
    let version = proposal.manifest.v1();
    let mut call = DispatchStart {
        scope: DispatchScope {
            owner: lab.owner.clone(),
            conversation: chat.clone(),
            run: turn.run.run_id.0,
            fence: turn.run.dispatch_fence as i64,
            watcher: None,
        },
        invocation: Uuid::new_v4(),
        id: version.id.clone(),
        version: version.version.clone(),
        operation: serde_json::from_value(json!("install")).unwrap(),
        schema: Some(serde_json::from_value(json!("lookup.json")).unwrap()),
        schema_sha256: Some(proof("synthetic-schema")),
        snapshot_sha256: proof("synthetic-payload"),
        argument_sha256: proof("{}"),
        package,
        deadline_at_ms: now_ms() + 10_000,
        watcher_target: None,
        replay_only: false,
        recovery_sha256: Some(proof("synthetic-recovery")),
    };
    let store = &lab.store;
    let boot = Uuid::new_v4();
    let start = async |call: &DispatchStart| {
        let DispatchAuthorization::Start {
            core_read: Some(token),
            ..
        } = store
            .start_capability_dispatch(&broker, &"ab".repeat(32), &issue.grant, call, boot)
            .await
            .unwrap()
        else {
            panic!("expected Apps publication credential")
        };
        token
    };
    let token = start(&call).await;
    let token = token.expose_to_trusted_gateway();
    let initial = r#"{"format":"orkestr-app-links-v1","links":[{"id":"one","title":"One","url":"https://one.example.test/"}]}"#;
    let receipt = store
        .publish_app_links(token, move |has_publication| {
            assert!(!has_publication);
            Ok((initial.to_owned(), Some(initial.to_owned())))
        })
        .await
        .unwrap();
    assert_eq!(receipt.invocation, call.invocation);
    assert!(!receipt.changed);
    call.invocation = Uuid::new_v4();
    let next = start(&call).await;
    let updated = initial.replace("one.example.test", "two.example.test");
    let candidate = updated.clone();
    let committed = store
        .publish_app_links(next.expose_to_trusted_gateway(), move |has_publication| {
            assert!(has_publication);
            Ok((candidate, None))
        })
        .await
        .unwrap();
    assert!(committed.changed);
    let replay = store
        .publish_app_links(token, |_| panic!("publication replay loaded the source"))
        .await
        .unwrap();
    assert_eq!(replay.invocation, receipt.invocation);
    assert!(!replay.changed);
    assert_eq!(
        store.published_app_links(&lab.owner).await.unwrap(),
        Some(updated)
    );
    grant(store, &proposal, chat, false).await.unwrap();
    assert!(matches!(
        store
            .publish_app_links(token, |_| panic!("revoked publication loaded the source"))
            .await,
        Err(ResourceError::NotFound)
    ));
}

#[tokio::test]
async fn deadline_effect_baselines_then_queues_once_under_the_target_grant() {
    let mut lab = setup().await;
    lab.store = lab.store.with_capability_lock_operations(true);
    lab.store.save_session(BROWSER, &lab.owner).await.unwrap();
    let invocation = &lab.conversation;
    let historical = conversation(&lab, "deadline-baseline-chat").await;
    let target = conversation(&lab, "deadline-target-chat").await;
    let mut proposal = sample("watcher", "1.0.0", invocation);
    let mut manifest = serde_json::to_value(&proposal.manifest).unwrap();
    manifest["id"] = json!("platform.deadline-continuation");
    manifest["grants"]["chats"] = json!([
        format!("chat:{invocation}"),
        format!("chat:{historical}"),
        format!("chat:{target}")
    ]);
    manifest["permissions"] = json!([
        "core:read:all-runs",
        "core:read:all-deadline-excerpts",
        deadline_effect::PERMISSION
    ]);
    proposal.manifest = serde_json::from_value(manifest).unwrap();
    let version = proposal.manifest.v1();
    let runner_id = Uuid::new_v4();
    lab.store = lab.store.with_live_capability_runners(
        [(
            version.id.clone(),
            LiveRunner {
                package_sha256: proof("package"),
                target: runner_id,
            },
        )]
        .into(),
    );
    let store = &lab.store;
    let package = register(store, &proposal).await;
    grant(store, &proposal, invocation, true).await.unwrap();
    grant(store, &proposal, &historical, true).await.unwrap();
    let issue = store
        .issue_agent_timer_grant(&lab.token, &lab.owner, invocation)
        .await
        .unwrap();
    sqlx::query("UPDATE capability_watch_timers SET next_run_at_ms=? WHERE shadow=0")
        .bind(now_ms() - 10)
        .execute(&store.pool)
        .await
        .unwrap();
    let broker = DispatchBroker {
        deployment: Uuid::new_v4(),
        id: Uuid::new_v4(),
        owner: lab.owner.clone(),
    };
    let binding = WatcherBinding {
        owner: lab.owner.clone(),
        conversation: invocation.clone(),
        id: version.id.clone(),
        version: version.version.clone(),
        target: runner_id,
        operation: serde_json::from_value(json!("watch")).unwrap(),
    };
    let WatcherDispatch {
        scope,
        deadline_at_ms,
    } = store
        .claim_dispatch_watcher(&broker, &issue.grant, &binding)
        .await
        .unwrap()
        .expect("due watcher");
    let call = DispatchStart {
        invocation: scope.run,
        scope,
        id: binding.id,
        version: binding.version,
        operation: binding.operation,
        schema: None,
        schema_sha256: None,
        argument_sha256: proof("{}"),
        snapshot_sha256: proof("synthetic-payload"),
        package,
        deadline_at_ms: deadline_at_ms.min(now_ms() + 20_000),
        watcher_target: Some(runner_id),
        replay_only: false,
        recovery_sha256: Some(proof("synthetic-recovery")),
    };
    let DispatchAuthorization::Start {
        core_read: Some(token),
        ..
    } = store
        .start_capability_dispatch(
            &broker,
            &"ab".repeat(32),
            &issue.grant,
            &call,
            Uuid::new_v4(),
        )
        .await
        .unwrap()
    else {
        panic!("expected watcher credential")
    };
    let token = token.expose_to_trusted_gateway();
    let cut = async |chat: &orkestr_v2_contracts::ConversationId, key: &str| {
        let (_, turn) = asking_turn(&lab, chat, key).await;
        lab.handle
            .request_platform_cancel(
                &lab.owner,
                &turn.run.run_id,
                "execution-window-work-deadline",
            )
            .await
            .unwrap();
        turn.run.run_id.0
    };
    let old = cut(&historical, "old-deadline").await;
    let effect = |run| store.continue_capability_deadline(token, ContinuationRequest { run });
    assert_eq!(effect(None).await.unwrap(), DeadlineReceipt::Ready);
    assert_eq!(effect(Some(old)).await.unwrap(), DeadlineReceipt::Baseline);
    let run = cut(&target, "fresh-deadline").await;
    assert_eq!(effect(Some(run)).await, Err(ResourceError::NotFound));
    let query = ReadRequest {
        route: Route::DeadlineCuts,
        chat: None,
        query: Query::default(),
        selector: None,
        grant: None,
    };
    let page = store.capability_read(token, &query).await.unwrap();
    assert!(page["items"][1]["input_excerpt"].is_null());
    grant(store, &proposal, &target, true).await.unwrap();
    let page = store.capability_read(token, &query).await.unwrap();
    assert!(page["items"][1]["input_excerpt"].is_string());
    assert_eq!(page["items"][1]["continuation_pending"], true);
    let (a, b) = tokio::join!(effect(Some(run)), effect(Some(run)));
    let a = a.unwrap();
    assert!(matches!(a, DeadlineReceipt::Queued { .. }));
    assert_eq!(a, b.unwrap());
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM execution_window_queue WHERE request_key=?")
            .bind(format!("deadline-continuation-window-{run}-1"))
            .fetch_one(&store.pool)
            .await
            .unwrap();
    assert_eq!(count, 1);
    grant(store, &proposal, &target, false).await.unwrap();
    assert_eq!(effect(Some(run)).await, Err(ResourceError::NotFound));
}
