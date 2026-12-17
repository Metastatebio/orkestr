use super::{
    tests::setup,
    thread_asks::tests::{asking_turn, conversation},
};
use crate::{
    capability_registry::{
        tests::{change, grant, health, install, proof, retirement, sample, BROWSER},
        CapabilityCall, InvocationAuthorization, RegistryViewer,
    },
    ResourceError, Store,
};
use orkestr_v2_contracts::capability::{registry::*, CapabilityKind};
use uuid::Uuid;

#[tokio::test]
async fn capability_registry_rechecks_grant_and_recovers_digest_receipt() {
    let mut lab = setup().await;
    lab.store = lab.store.with_capability_lock_operations(true);
    let chat = lab.conversation.clone();
    let other = conversation(&lab, "other-registry-chat").await;
    lab.store.save_session(BROWSER, &lab.owner).await.unwrap();
    let proposal = sample("host_tool", "1.0.0", &chat);
    let package = install(&lab.store, &proposal).await;
    assert!(matches!(
        change(&lab.store, &proposal, LifecycleAction::Activate).await,
        Err(ResourceError::Conflict("capability_health_gate"))
    ));
    health(&lab.store, &proposal, &package, ProbeResult::Healthy)
        .await
        .unwrap();
    change(&lab.store, &proposal, LifecycleAction::Activate)
        .await
        .unwrap();
    assert!(matches!(
        grant(&lab.store, &proposal, &other, true).await,
        Err(ResourceError::Conflict("capability_grant_scope"))
    ));

    let issue = lab
        .store
        .issue_agent_timer_grant(&lab.token, &lab.owner, &chat)
        .await
        .unwrap();
    let other_issue = lab
        .store
        .issue_agent_timer_grant(&lab.token, &lab.owner, &other)
        .await
        .unwrap();
    asking_turn(&lab, &chat, "capability-turn").await;
    asking_turn(&lab, &other, "other-capability-turn").await;
    let manifest = proposal.manifest.v1();
    let CapabilityKind::HostTool { operations, .. } = &manifest.kind else {
        panic!("host tool fixture")
    };
    let args = br#"{"sample":"synthetic private arguments"}"#;
    let wrong = PackageEvidence {
        version: serde_json::from_str("\"1.0.1\"").unwrap(),
        ..package.clone()
    };
    let request_id = Uuid::new_v4();
    let call = |request_id, package| CapabilityCall {
        request_id,
        timeout_ms: 60_000,
        id: &manifest.id,
        version: &manifest.version,
        operation: &operations[0].name,
        installed_package: package,
        arguments: args,
    };
    assert!(matches!(
        lab.store
            .authorize_capability_call(&issue.grant, &chat, call(Uuid::new_v4(), &package))
            .await,
        Err(ResourceError::NotFound)
    ));
    let shadow = lab.store.clone().with_capability_lock_operations(false);
    grant(&shadow, &proposal, &chat, true).await.unwrap();
    health(&shadow, &proposal, &package, ProbeResult::Healthy)
        .await
        .unwrap();
    assert!(matches!(
        shadow
            .authorize_capability_call(&issue.grant, &chat, call(Uuid::new_v4(), &package))
            .await,
        Err(ResourceError::Conflict(
            "capability_lock_operations_disabled"
        ))
    ));
    let view = shadow
        .chat_capabilities(RegistryViewer::RunningAgent(&issue.grant), &chat, 0)
        .await
        .unwrap();
    assert_eq!(view.capabilities.len(), 1);
    sqlx::query("UPDATE capability_versions SET health_observed_at_ms=0, health_valid_until_ms=1")
        .execute(&lab.store.pool)
        .await
        .unwrap();
    assert!(lab
        .store
        .chat_capabilities(RegistryViewer::RunningAgent(&issue.grant), &chat, 0)
        .await
        .unwrap()
        .capabilities
        .is_empty());
    let owner_view = lab
        .store
        .chat_capabilities(RegistryViewer::OwnerBrowser(BROWSER), &chat, 0)
        .await
        .unwrap();
    assert_eq!(owner_view.capabilities[0].health, CapabilityHealth::Stale);
    health(&lab.store, &proposal, &package, ProbeResult::Healthy)
        .await
        .unwrap();
    let other_view = lab
        .store
        .chat_capabilities(RegistryViewer::RunningAgent(&other_issue.grant), &other, 0)
        .await
        .unwrap();
    assert!(other_view.capabilities.is_empty());
    assert!(matches!(
        lab.store
            .authorize_capability_call(&other_issue.grant, &chat, call(Uuid::new_v4(), &package))
            .await,
        Err(ResourceError::Unauthorized)
    ));
    assert!(matches!(
        lab.store
            .authorize_capability_call(&issue.grant, &chat, call(Uuid::new_v4(), &wrong))
            .await,
        Err(ResourceError::NotFound)
    ));

    let InvocationAuthorization::Start(receipt) = lab
        .store
        .authorize_capability_call(&issue.grant, &chat, call(request_id, &package))
        .await
        .unwrap()
    else {
        panic!("expected first start");
    };
    assert_eq!(receipt.id, request_id);
    assert!(matches!(
        lab.store.authorize_capability_call(&issue.grant, &chat, call(request_id, &package)).await,
        Ok(InvocationAuthorization::Recorded(row)) if row.outcome == "running"
    ));
    assert!(matches!(
        lab.store
            .authorize_capability_call(&issue.grant, &chat, call(request_id, &wrong))
            .await,
        Err(ResourceError::Conflict("capability_request_id_conflict"))
    ));
    grant(&lab.store, &proposal, &chat, false).await.unwrap();
    assert!(matches!(
        lab.store
            .authorize_capability_call(&issue.grant, &chat, call(Uuid::new_v4(), &package))
            .await,
        Err(ResourceError::NotFound)
    ));
    assert!(lab
        .store
        .chat_capabilities(RegistryViewer::RunningAgent(&issue.grant), &chat, 0)
        .await
        .unwrap()
        .capabilities
        .is_empty());
    grant(&lab.store, &proposal, &chat, true).await.unwrap();
    change(&lab.store, &proposal, LifecycleAction::Disable)
        .await
        .unwrap();
    assert!(lab
        .store
        .chat_capabilities(RegistryViewer::RunningAgent(&issue.grant), &chat, 0)
        .await
        .unwrap()
        .capabilities
        .is_empty());
    let owner_view = lab
        .store
        .chat_capabilities(RegistryViewer::OwnerBrowser(BROWSER), &chat, 0)
        .await
        .unwrap();
    assert_eq!(
        owner_view.capabilities[0].lifecycle,
        CapabilityLifecycle::Disabled
    );
    assert!(matches!(
        lab.store
            .authorize_capability_call(&issue.grant, &chat, call(Uuid::new_v4(), &package))
            .await,
        Err(ResourceError::NotFound)
    ));
    change(&lab.store, &proposal, LifecycleAction::NominateRetirement)
        .await
        .unwrap();
    let finalizer = LifecycleAction::Retire {
        evidence: retirement(package.clone()),
    };
    assert!(matches!(
        change(&lab.store, &proposal, finalizer.clone()).await,
        Err(ResourceError::Conflict("capability_invocations_pending"))
    ));

    lab.store.close().await;
    let reopened = Store::open(&lab.root.join("core.sqlite3"))
        .await
        .unwrap()
        .with_capability_lock_operations(true);
    assert!(matches!(
        change(&reopened, &proposal, finalizer.clone()).await,
        Err(ResourceError::Conflict("capability_invocations_pending"))
    ));
    reopened
        .finish_capability_call(receipt.id, InvocationOutcome::Succeeded)
        .await
        .unwrap();
    reopened
        .finish_capability_call(receipt.id, InvocationOutcome::Succeeded)
        .await
        .unwrap();
    assert!(matches!(
        reopened
            .finish_capability_call(receipt.id, InvocationOutcome::Failed)
            .await,
        Err(ResourceError::Conflict("capability_invocation_settled"))
    ));
    change(&reopened, &proposal, finalizer).await.unwrap();
    let audit = reopened
        .capability_audit(BROWSER, &manifest.id, &manifest.version, 0)
        .await
        .unwrap();
    let done = audit
        .iter()
        .find(|row| row.invocation == Some(receipt.id))
        .unwrap();
    assert_eq!(done.conversation.as_ref(), Some(&chat));
    assert_eq!(done.operation.as_ref(), Some(&operations[0].name));
    assert_eq!(
        done.argument_sha256,
        Some(proof(std::str::from_utf8(args).unwrap()))
    );
    assert_eq!(done.result, "succeeded");
    assert!(done.duration_ms.is_some());
    assert_eq!(audit.iter().filter(|row| row.result == "denied").count(), 4);
    assert!(!serde_json::to_string(&audit)
        .unwrap()
        .contains("synthetic private arguments"));
    reopened.close().await;
    std::fs::remove_dir_all(&lab.root).unwrap();
}

#[tokio::test]
async fn lost_start_response_reconciles_once_after_restart_and_deadline() {
    let mut lab = setup().await;
    lab.store = lab.store.with_capability_lock_operations(true);
    let chat = lab.conversation.clone();
    lab.store.save_session(BROWSER, &lab.owner).await.unwrap();
    let proposal = sample("host_tool", "1.0.0", &chat);
    let package = install(&lab.store, &proposal).await;
    health(&lab.store, &proposal, &package, ProbeResult::Healthy)
        .await
        .unwrap();
    change(&lab.store, &proposal, LifecycleAction::Activate)
        .await
        .unwrap();
    grant(&lab.store, &proposal, &chat, true).await.unwrap();
    let issue = lab
        .store
        .issue_agent_timer_grant(&lab.token, &lab.owner, &chat)
        .await
        .unwrap();
    asking_turn(&lab, &chat, "lost-start-response").await;
    let manifest = proposal.manifest.v1();
    let CapabilityKind::HostTool { operations, .. } = &manifest.kind else {
        panic!("host tool fixture")
    };
    let call = |request_id, timeout_ms| CapabilityCall {
        request_id,
        timeout_ms,
        id: &manifest.id,
        version: &manifest.version,
        operation: &operations[0].name,
        installed_package: &package,
        arguments: b"synthetic arguments",
    };
    let lost = Uuid::new_v4();
    let fresh = Uuid::new_v4();
    let _ = lab
        .store
        .authorize_capability_call(&issue.grant, &chat, call(lost, 1))
        .await
        .unwrap();
    let _ = lab
        .store
        .authorize_capability_call(&issue.grant, &chat, call(fresh, 60_000))
        .await
        .unwrap();
    lab.store.close().await;

    let reopened = Store::open(&lab.root.join("core.sqlite3"))
        .await
        .unwrap()
        .with_capability_lock_operations(true);
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    assert_eq!(
        reopened.reconcile_expired_capability_calls().await.unwrap(),
        1
    );
    assert_eq!(
        reopened.reconcile_expired_capability_calls().await.unwrap(),
        0
    );
    assert!(matches!(
        reopened.authorize_capability_call(&issue.grant, &chat, call(lost, 1)).await,
        Ok(InvocationAuthorization::Recorded(row)) if row.outcome == "timed_out"
    ));
    assert!(matches!(
        reopened.authorize_capability_call(&issue.grant, &chat, call(fresh, 60_000)).await,
        Ok(InvocationAuthorization::Recorded(row)) if row.outcome == "running"
    ));
    reopened
        .finish_capability_call(fresh, InvocationOutcome::Cancelled)
        .await
        .unwrap();
    change(&reopened, &proposal, LifecycleAction::Disable)
        .await
        .unwrap();
    change(&reopened, &proposal, LifecycleAction::NominateRetirement)
        .await
        .unwrap();
    change(
        &reopened,
        &proposal,
        LifecycleAction::Retire {
            evidence: retirement(package.clone()),
        },
    )
    .await
    .unwrap();
    reopened.close().await;
    std::fs::remove_dir_all(&lab.root).unwrap();
}
