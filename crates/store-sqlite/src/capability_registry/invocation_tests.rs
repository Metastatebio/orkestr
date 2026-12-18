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

#[tokio::test]
async fn capability_registry_read_routes_obey_receipt_scope_and_revocation() {
    use crate::capability_registry::read::{Query, ReadRequest, Route};
    use serde_json::json;

    let mut lab = setup().await;
    lab.store = lab.store.with_capability_lock_operations(true);
    let chat = lab.conversation.clone();
    let other = conversation(&lab, "other-read-chat").await;
    lab.store.save_session(BROWSER, &lab.owner).await.unwrap();
    let mut proposal = sample("host_tool", "1.0.0", &chat);
    let mut manifest = serde_json::to_value(proposal.manifest).unwrap();
    let reviewed = json!([
        "core:read:conversation",
        "core:read:inputs",
        "core:read:grant-state",
        "core:read:all-conversations",
        "core:read:all-bindings",
        "core:read:all-runs",
        "core:read:all-windows",
        "core:read:all-posts",
        "core:read:all-activity",
        "core:read:all-timers",
        "core:read:operator-posts"
    ]);
    manifest["permissions"] = reviewed.clone();
    manifest["operations"][0]["permissions"] = reviewed;
    manifest["operations"].as_array_mut().unwrap().push(json!({
        "name":"own-only", "permissions":["core:read:conversation"], "input_schema":"lookup.json"
    }));
    proposal.manifest = serde_json::from_value(manifest).unwrap();
    let package = install(&lab.store, &proposal).await;
    health(&lab.store, &proposal, &package, ProbeResult::Healthy)
        .await
        .unwrap();
    change(&lab.store, &proposal, LifecycleAction::Activate)
        .await
        .unwrap();
    grant(&lab.store, &proposal, &chat, true).await.unwrap();
    let issued = lab
        .store
        .issue_agent_timer_grant(&lab.token, &lab.owner, &chat)
        .await
        .unwrap();
    asking_turn(&lab, &chat, "read-api-turn").await;
    asking_turn(&lab, &other, "read-api-other").await;
    for (chat, text) in [
        (&chat, "synthetic own operator"),
        (&other, "synthetic foreign operator"),
    ] {
        sqlx::query(
            "INSERT INTO conversation_posts(id,owner_id,conversation_id,request_key,author,label,text,after_sequence,created_ms)
             VALUES(?,?,?,'synthetic-post','operator','fixture',?,0,?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(lab.owner.to_string())
        .bind(chat.to_string())
        .bind(text)
        .bind(crate::conversation_resources::now_ms())
        .execute(&lab.store.pool)
        .await
        .unwrap();
    }
    sqlx::query(
        r#"INSERT INTO dormant_timers(owner_id,namespace,source_namespace,source_timer_id,source_enabled,source_digest,
          schedule_json,state,revision,generation,conversation_id,next_due_ms)
         VALUES(?,?,'fixture','source',1,'fixture-digest','["interval",60000]','enabled',1,1,?,?)"#,
    )
    .bind(lab.owner.to_string())
    .bind(Uuid::new_v4().to_string())
    .bind(chat.to_string())
    .bind(crate::conversation_resources::now_ms())
    .execute(&lab.store.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO conversation_timer_pauses(owner_id,conversation_id,pause_until_ms,updated_ms)
         VALUES(?,?,?,?)",
    )
    .bind(lab.owner.to_string())
    .bind(chat.to_string())
    .bind(crate::conversation_resources::now_ms() + 50 * 86_400_000)
    .bind(crate::conversation_resources::now_ms())
    .execute(&lab.store.pool)
    .await
    .unwrap();

    let manifest = proposal.manifest.v1();
    let CapabilityKind::HostTool { operations, .. } = &manifest.kind else {
        panic!("host tool fixture")
    };
    let call = |index: usize, request_id| CapabilityCall {
        request_id,
        timeout_ms: 60_000,
        id: &manifest.id,
        version: &manifest.version,
        operation: &operations[index].name,
        installed_package: &package,
        arguments: b"{}",
    };
    let start = |index| {
        lab.store
            .authorize_capability_call(&issued.grant, &chat, call(index, Uuid::new_v4()))
    };
    let Ok(InvocationAuthorization::Start(receipt)) = start(0).await else {
        panic!("authorized invocation")
    };
    let Ok(InvocationAuthorization::Start(narrow)) = start(1).await else {
        panic!("authorized invocation")
    };
    let token = receipt
        .core_read
        .as_ref()
        .unwrap()
        .expose_to_trusted_gateway();
    let narrow_token = narrow
        .core_read
        .as_ref()
        .unwrap()
        .expose_to_trusted_gateway();
    let request = |route: Route, foreign: bool| ReadRequest {
        route,
        query: Query::default(),
        chat: route
            .needs_conversation()
            .then(|| if foreign { other.clone() } else { chat.clone() }),
        message_key: matches!(route, Route::Message).then(|| {
            if foreign {
                "read-api-other"
            } else {
                "read-api-turn"
            }
            .into()
        }),
        grant: matches!(route, Route::GrantCheck).then(|| {
            serde_json::from_value(json!({
            "kind":"agent-timer",
            "file_sha256": crate::digest(&format!("orkestr-v2-agent-timer-grant:{}", issued.grant))
        })).unwrap()
        }),
    };

    for route in [
        Route::Conversations,
        Route::Conversation,
        Route::Bindings,
        Route::RunHealth,
        Route::DeadlineCuts,
        Route::Windows,
        Route::WindowQueue,
        Route::Inputs,
        Route::Posts,
        Route::Activity,
        Route::Message,
        Route::Timers,
        Route::TimerPauses,
        Route::GrantCheck,
        Route::ProviderPolicy,
    ] {
        let own = request(route, false);
        assert!(matches!(
            lab.store.capability_read(&issued.grant, &own).await,
            Err(ResourceError::NotFound)
        ));
        if !matches!(route, Route::Conversation | Route::ProviderPolicy) {
            assert!(matches!(
                lab.store.capability_read(narrow_token, &own).await,
                Err(ResourceError::NotFound)
            ));
        }
        let result = lab.store.capability_read(token, &own).await;
        assert!(result.is_ok(), "{route:?}: {result:?}");
        let result = result.unwrap();
        if route.needs_conversation() && !matches!(route, Route::Conversation) {
            assert!(matches!(
                lab.store
                    .capability_read(token, &request(route, true))
                    .await,
                Err(ResourceError::NotFound)
            ));
        }
        match route {
            Route::Conversations | Route::Bindings | Route::RunHealth | Route::Activity => {
                assert!(result["items"].as_array().unwrap().len() >= 2)
            }
            Route::Inputs => assert_eq!(result["items"].as_array().unwrap().len(), 1),
            Route::Message => assert_eq!(result["admitted"], true),
            Route::Posts => {
                let items = result["items"].as_array().unwrap();
                assert_eq!(items.len(), 2);
                assert!(items.iter().all(|item| item.get("text").is_none()));
                let mut selected = request(Route::Posts, false);
                selected.query.author = Some("operator".into());
                selected.query.conversation = Some(chat.clone());
                let own_post = lab.store.capability_read(token, &selected).await.unwrap();
                assert_eq!(own_post["items"][0]["text"], "synthetic own operator");
                selected.query.conversation = Some(other.clone());
                let foreign_post = lab.store.capability_read(token, &selected).await.unwrap();
                assert!(foreign_post["items"][0].get("text").is_none());
            }
            Route::Timers => {
                assert_eq!(result["items"][0]["controller_armed"], false);
                assert_eq!(result["items"][0]["stop_revoked"], false);
                assert_eq!(result["items"][0]["schedule"], json!(["interval", 60_000]));
            }
            Route::TimerPauses => assert_eq!(result["items"][0]["enabled_timers"], 1),
            Route::GrantCheck => {
                assert_eq!(result, json!({"matches":true,"issued":true,"generation":1}))
            }
            Route::ProviderPolicy => assert_eq!(result["settings"]["provider"], "codex"),
            _ => {}
        }
    }

    let foreign = request(Route::Conversation, true);
    assert!(matches!(
        lab.store.capability_read(narrow_token, &foreign).await,
        Err(ResourceError::NotFound)
    ));
    assert_eq!(
        lab.store.capability_read(token, &foreign).await.unwrap()["conversation_id"],
        other.to_string()
    );
    let mut paged = request(Route::Conversations, false);
    paged.query.limit = Some(1);
    let first = lab.store.capability_read(token, &paged).await.unwrap();
    paged.query.after = first["next_after"].as_i64();
    assert!(paged.query.after.is_some());
    let second = lab.store.capability_read(token, &paged).await.unwrap();
    assert_ne!(first["items"][0], second["items"][0]);
    paged.query.limit = Some(101);
    assert!(matches!(
        lab.store.capability_read(token, &paged).await,
        Err(ResourceError::Invalid)
    ));

    let audit: i64 = sqlx::query_scalar(
        "SELECT count(DISTINCT route) FROM capability_read_audit WHERE outcome='allowed'",
    )
    .fetch_one(&lab.store.pool)
    .await
    .unwrap();
    assert_eq!(audit, 15);
    let mixed = request(Route::Conversation, false);
    let replay = lab
        .store
        .authorize_capability_call(&issued.grant, &chat, call(0, receipt.id))
        .await
        .unwrap();
    assert!(matches!(replay, InvocationAuthorization::Recorded(_)));
    lab.store
        .finish_capability_call(receipt.id, InvocationOutcome::Succeeded)
        .await
        .unwrap();
    assert!(matches!(
        lab.store.capability_read(token, &mixed).await,
        Err(ResourceError::NotFound)
    ));
    assert!(lab
        .store
        .capability_read(narrow_token, &mixed)
        .await
        .is_ok());

    let Ok(InvocationAuthorization::Start(expiring)) = start(0).await else {
        panic!("authorized invocation")
    };
    sqlx::query("UPDATE capability_audit SET deadline_at_ms=0 WHERE invocation_id=?")
        .bind(expiring.id.to_string())
        .execute(&lab.store.pool)
        .await
        .unwrap();
    assert!(matches!(
        lab.store
            .capability_read(
                expiring
                    .core_read
                    .as_ref()
                    .unwrap()
                    .expose_to_trusted_gateway(),
                &mixed
            )
            .await,
        Err(ResourceError::NotFound)
    ));
    grant(&lab.store, &proposal, &chat, false).await.unwrap();
    grant(&lab.store, &proposal, &chat, true).await.unwrap();
    assert!(matches!(
        lab.store.capability_read(narrow_token, &mixed).await,
        Err(ResourceError::NotFound)
    ));
    let Ok(InvocationAuthorization::Start(disabled)) = start(0).await else {
        panic!("authorized invocation")
    };
    change(&lab.store, &proposal, LifecycleAction::Disable)
        .await
        .unwrap();
    change(&lab.store, &proposal, LifecycleAction::Activate)
        .await
        .unwrap();
    assert!(matches!(
        lab.store
            .capability_read(
                disabled
                    .core_read
                    .as_ref()
                    .unwrap()
                    .expose_to_trusted_gateway(),
                &mixed
            )
            .await,
        Err(ResourceError::NotFound)
    ));
    let Ok(InvocationAuthorization::Start(rotated)) = start(0).await else {
        panic!("authorized invocation")
    };
    lab.store
        .issue_agent_timer_grant(&lab.token, &lab.owner, &chat)
        .await
        .unwrap();
    assert!(matches!(
        lab.store
            .capability_read(
                rotated
                    .core_read
                    .as_ref()
                    .unwrap()
                    .expose_to_trusted_gateway(),
                &mixed
            )
            .await,
        Err(ResourceError::NotFound)
    ));
}
