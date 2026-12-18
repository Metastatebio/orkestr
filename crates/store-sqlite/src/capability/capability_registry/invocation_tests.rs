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
    use super::thread_asks::tests::{finish_parts, next_turn, owner_input};
    use crate::capability_registry::read::{Query, ReadRequest, Route};
    use orkestr_v2_contracts::PayloadId;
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
        "core:read:operator-posts",
        "core:read:execution",
        "core:read:held-inputs",
        "core:read:accepted-results",
        "core:read:result-text",
        "core:read:timer",
        "core:read:all-post-parents",
        "core:read:delivery-intakes",
        "core:read:handoff-status"
    ]);
    manifest["permissions"] = reviewed.clone();
    manifest["operations"][0]["permissions"] = reviewed;
    manifest["operations"].as_array_mut().unwrap().push(json!({
        "name":"own-only", "permissions":["core:read:conversation"], "input_schema":"lookup.json"
    }));
    manifest["operations"].as_array_mut().unwrap().push(json!({
        "name":"metadata", "permissions":["core:read:accepted-results","core:read:all-posts"], "input_schema":"lookup.json"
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
    let (_, history) = asking_turn(&lab, &chat, "read-api-history").await;
    finish_parts(
        &lab,
        &chat,
        &history,
        &["earlier synthetic output", &"X".repeat(32_768)],
        "read-api-accept",
    )
    .await;
    owner_input(&lab, &chat, "read-api-turn").await;
    let turn = next_turn(&lab, &chat, "read-api-turn").await;
    let (_, foreign_history) = asking_turn(&lab, &other, "read-api-other").await;
    finish_parts(
        &lab,
        &other,
        &foreign_history,
        &["foreign fixture result"],
        "foreign-accept",
    )
    .await;
    let foreign_payload: String =
        sqlx::query_scalar("SELECT id FROM production_payloads WHERE run_id=?")
            .bind(foreign_history.run.run_id.to_string())
            .fetch_one(&lab.store.pool)
            .await
            .unwrap();
    owner_input(&lab, &other, "read-api-other-live").await;
    let other_turn = next_turn(&lab, &other, "read-api-other-live").await;
    let timer = Uuid::new_v4().to_string();
    let foreign_timer = Uuid::new_v4().to_string();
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
    for (namespace, target, state) in [
        (&timer, &chat, "disabled"),
        (&foreign_timer, &other, "disabled"),
    ] {
        sqlx::query(
            r#"INSERT INTO dormant_timers(owner_id,namespace,source_namespace,source_timer_id,source_enabled,source_digest,
              schedule_json,state,revision,generation,conversation_id,next_due_ms)
             VALUES(?,?,'fixture',?,1,'fixture-digest','["interval",60000]',?,7,3,?,NULL)"#,
        )
        .bind(lab.owner.to_string())
        .bind(namespace)
        .bind(namespace)
        .bind(state)
        .bind(target.to_string())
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
    let Ok(InvocationAuthorization::Start(metadata)) = start(2).await else {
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
    let metadata_token = metadata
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
        selector: matches!(route, Route::Message).then(|| {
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
        Route::SessionHealthStreaks,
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
        Route::Execution,
        Route::HeldInputs,
        Route::AcceptedResults,
        Route::HandoffStatus,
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
            Route::Conversations
            | Route::Bindings
            | Route::RunHealth
            | Route::SessionHealthStreaks => {
                assert!(result["items"].as_array().unwrap().len() >= 2)
            }
            Route::Activity => {
                assert!(result["items"].as_array().unwrap().len() >= 2);
                assert!(result["items"][0]["fresh_session_input"].is_object());
            }
            Route::Inputs => assert_eq!(result["items"].as_array().unwrap().len(), 2),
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
            Route::Execution => {
                assert_eq!(result["run_id"], turn.run.run_id.to_string());
                assert!(result["control_revision"].as_i64().is_some());
            }
            Route::HeldInputs => assert_eq!(result["eligible_input_available"], false),
            Route::AcceptedResults => {
                assert_eq!(result["items"][0]["run_id"], history.run.run_id.to_string())
            }
            Route::HandoffStatus => assert_eq!(result["continuity_ready"], false),
            _ => {}
        }
    }

    let history_read = request(Route::AcceptedResults, false);
    let results = lab
        .store
        .capability_read(metadata_token, &history_read)
        .await
        .unwrap();
    let result = &results["items"][0];
    assert!(result.get("text").is_none());
    let payload: PayloadId = serde_json::from_value(result["payload_id"].clone()).unwrap();
    let mut payload_read = request(Route::ResultPayload, false);
    payload_read.selector = Some(payload.to_string());
    assert_eq!(
        lab.store
            .capability_read(metadata_token, &payload_read)
            .await,
        Err(ResourceError::NotFound)
    );
    let output = lab
        .store
        .capability_read(token, &payload_read)
        .await
        .unwrap();
    assert_eq!(output["text"].as_str().unwrap().len(), 32_768);
    payload_read.chat = Some(other.clone());
    assert_eq!(
        lab.store.capability_read(token, &payload_read).await,
        Err(ResourceError::NotFound)
    );
    payload_read.chat = Some(chat.clone());
    // Use the invocation chat in the URL while guessing a real foreign ID.
    for selector in [foreign_payload, Uuid::new_v4().to_string()] {
        payload_read.selector = Some(selector);
        assert_eq!(
            lab.store.capability_read(token, &payload_read).await,
            Err(ResourceError::NotFound)
        );
    }
    payload_read.selector = Some(payload.to_string());
    let original_time: String = sqlx::query_scalar(
        "SELECT occurred_at FROM events WHERE id=(SELECT event_id FROM production_payloads WHERE id=?)",
    )
    .bind(payload.to_string())
    .fetch_one(&lab.store.pool)
    .await
    .unwrap();
    for timestamp in ["2000-01-01T00:00:00.000Z", original_time.as_str()] {
        sqlx::query("UPDATE events SET occurred_at=? WHERE id=(SELECT event_id FROM production_payloads WHERE id=?)")
            .bind(timestamp)
            .bind(payload.to_string())
            .execute(&lab.store.pool)
            .await
            .unwrap();
        let body = lab.store.capability_read(token, &payload_read).await;
        assert_eq!(body.is_ok(), timestamp == original_time);
        if timestamp != original_time {
            assert_eq!(body, Err(ResourceError::NotFound));
            let metadata = lab
                .store
                .capability_read(metadata_token, &history_read)
                .await
                .unwrap();
            assert_eq!(metadata["items"][0]["payload_id"], payload.to_string());
            assert_eq!(metadata["items"][0]["payload_removed"], false);
        }
    }
    let progress_payload: String =
        sqlx::query_scalar("SELECT id FROM production_payloads WHERE run_id=? AND id!=?")
            .bind(history.run.run_id.to_string())
            .bind(payload.to_string())
            .fetch_one(&lab.store.pool)
            .await
            .unwrap();
    payload_read.selector = Some(progress_payload);
    assert_eq!(
        lab.store.capability_read(token, &payload_read).await,
        Err(ResourceError::NotFound)
    );
    lab.store
        .remove_provider_payload(&lab.owner, &chat, &payload)
        .await
        .unwrap();
    payload_read.selector = Some(payload.to_string());
    assert_eq!(
        lab.store.capability_read(token, &payload_read).await,
        Err(ResourceError::NotFound)
    );
    let removed = lab
        .store
        .capability_read(token, &history_read)
        .await
        .unwrap();
    assert_eq!(removed["items"][0]["payload_removed"], true);

    let mut timer_read = request(Route::Timer, false);
    timer_read.selector = Some(timer);
    let detail = lab.store.capability_read(token, &timer_read).await.unwrap();
    assert_eq!(detail["state"], "disabled");
    assert_eq!(detail["revision"], 7);
    assert_eq!(detail["instruction_present"], false);
    assert!(detail.get("instruction").is_none() && detail.get("source_digest").is_none());
    for selector in [foreign_timer, Uuid::new_v4().to_string()] {
        timer_read.selector = Some(selector);
        assert_eq!(
            lab.store.capability_read(token, &timer_read).await,
            Err(ResourceError::NotFound)
        );
    }

    let mut exact_execution = request(Route::Execution, false);
    exact_execution.query.run_id = Some(other_turn.run.run_id.0);
    assert_eq!(
        lab.store.capability_read(token, &exact_execution).await,
        Err(ResourceError::NotFound)
    );
    let mut bounded = request(Route::AcceptedResults, false);
    bounded.query.limit = Some(51);
    assert_eq!(
        lab.store.capability_read(token, &bounded).await,
        Err(ResourceError::Invalid)
    );
    let mut newest = request(Route::Inputs, false);
    newest.query.newest = Some(true);
    newest.query.limit = Some(1);
    let latest = lab.store.capability_read(token, &newest).await.unwrap();
    assert_eq!(latest["items"][0]["text"], "synthetic input read-api-turn");
    newest.query.after = latest["next_after"].as_i64();
    let prior = lab.store.capability_read(token, &newest).await.unwrap();
    assert_eq!(
        prior["items"][0]["text"],
        "synthetic input read-api-history"
    );
    assert!(prior["next_after"].is_null());

    let (parent_message, parent_event, parent_sequence): (String, String, i64) = sqlx::query_as(
        "SELECT message_id,event_id,sequence FROM reasoning_inbox
         WHERE conversation_id=? ORDER BY sequence DESC LIMIT 1",
    )
    .bind(chat.to_string())
    .fetch_one(&lab.store.pool)
    .await
    .unwrap();
    let mut delivery = request(Route::DeliveryIntakes, false);
    delivery.query.conversation = Some(chat.clone());
    assert_eq!(
        lab.store.capability_read(metadata_token, &delivery).await,
        Err(ResourceError::NotFound)
    );
    let intakes = lab.store.capability_read(token, &delivery).await.unwrap();
    let intake = intakes["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["message_id"] == parent_message)
        .unwrap();
    assert_eq!(intake["event_id"], parent_event);
    assert_eq!(intake["sequence"], parent_sequence);
    assert!(intake["runs"]
        .as_array()
        .unwrap()
        .iter()
        .any(|run| run["run_id"] == turn.run.run_id.to_string() && run["role"] == "deep"));
    assert!(intake.get("text").is_none());
    for key in [
        "legacy-coordinator-post",
        "coordinator-input:explicit:answer",
    ] {
        sqlx::query(
            "INSERT INTO conversation_posts(id,owner_id,conversation_id,request_key,author,label,text,after_sequence,created_ms)
             VALUES(?,?,?,?,'coordinator','fixture','private fixture',?,?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(lab.owner.to_string())
        .bind(chat.to_string())
        .bind(key)
        .bind(parent_sequence)
        .bind(crate::conversation_resources::now_ms())
        .execute(&lab.store.pool)
        .await
        .unwrap();
    }
    let mut anchors = request(Route::Posts, false);
    anchors.query.author = Some("coordinator".into());
    anchors.query.include_parent = Some(true);
    assert_eq!(
        lab.store.capability_read(metadata_token, &anchors).await,
        Err(ResourceError::NotFound)
    );
    let anchored = lab.store.capability_read(token, &anchors).await.unwrap();
    assert_eq!(
        anchored["items"][0]["inbox_parent"],
        json!({
            "status":"sequence_anchor","message_id":parent_message,"event_id":parent_event,"sequence":parent_sequence
        })
    );
    assert_eq!(
        anchored["items"][1]["inbox_parent"],
        json!({"status":"explicit_unverified"})
    );
    assert!(anchored["items"][0].get("text").is_none());
    anchors.query.include_parent = None;
    let unanchored = lab
        .store
        .capability_read(metadata_token, &anchors)
        .await
        .unwrap();
    assert!(unanchored["items"][0].get("inbox_parent").is_none());

    sqlx::query(
        "INSERT INTO execution_window_queue(owner_id,conversation_id,request_key,semantic_digest,
             message_id,event_id,input_request_key,state,withdrawal,queued_at_ms)
         VALUES(?,?,'fixture','synthetic',?,?,'read-api-turn','withdrawn','input_unavailable',0)",
    )
    .bind(lab.owner.to_string())
    .bind(chat.to_string())
    .bind(&parent_message)
    .bind(&parent_event)
    .execute(&lab.store.pool)
    .await
    .unwrap();
    let mut entry = request(Route::QueueEntry, false);
    entry.selector = Some(parent_event);
    let exact = lab.store.capability_read(token, &entry).await.unwrap();
    assert_eq!(exact["state"], "withdrawn");
    assert_eq!(exact["input_kind"], "human");
    entry.query.limit = Some(1);
    assert_eq!(
        lab.store.capability_read(token, &entry).await,
        Err(ResourceError::Invalid)
    );

    check_exact_queue(&lab, token).await;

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

    let mixed = request(Route::Conversation, false);
    let writer = lab.store.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    assert!(tokio::time::timeout(
        std::time::Duration::from_secs(2),
        lab.store.capability_read(token, &history_read)
    )
    .await
    .expect("read must bypass the Core writer")
    .is_ok());
    writer.rollback().await.unwrap();

    lab.handle.heartbeat_supervisor().await.unwrap();
    let renewed = lab
        .handle
        .production_renew(&turn.run, turn.run.lease_generation)
        .await
        .unwrap();
    assert!(renewed.lease_generation > turn.run.lease_generation);
    assert_eq!(renewed.dispatch_fence, turn.run.dispatch_fence);
    assert!(lab.store.capability_read(token, &mixed).await.is_ok());

    let mut health = request(Route::RunHealth, false);
    check_bounded_run_history(&lab.store, &chat, &renewed.run_id, token, &mut health).await;
    sqlx::query("UPDATE production_runs SET state='failed' WHERE id=?")
        .bind(other_turn.run.run_id.to_string())
        .execute(&lab.store.pool)
        .await
        .unwrap();
    let future_health = lab.store.capability_read(token, &health).await.unwrap();
    let failed = future_health["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["conversation_id"] == other.to_string())
        .unwrap();
    assert_eq!(failed["runs_since"], 0);
    assert_eq!(failed["failure_streak"], 1);
    assert!(failed["latest_failure"]["event_id"].is_string());
    assert_eq!(failed["streak_truncated"], false);
    let session_health = lab
        .store
        .capability_read(token, &request(Route::SessionHealthStreaks, false))
        .await
        .unwrap();
    let session_failure = session_health["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["conversation_id"] == other.to_string())
        .unwrap();
    assert_eq!(session_failure["failure_streak"], 1);
    assert_eq!(
        session_failure["latest_failure"]["event_id"],
        failed["latest_failure"]["event_id"]
    );
    assert!(session_failure["latest_failure"]["occurred_at"].is_string());
    check_current_input(&lab.store, &lab.owner, &chat, token).await;
    let handoff = lab
        .store
        .capability_read(token, &request(Route::HandoffStatus, false))
        .await
        .unwrap();
    assert_eq!(handoff["incomplete"], true);
    assert_eq!(handoff["continuity_ready"], false);
    check_cut_pagination(&lab, token).await;

    // Hold the writer across an uncommitted fence replacement. Readers still
    // see the committed fence until the transaction lands.
    let mut writer = lab.store.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    sqlx::query("UPDATE production_runs SET dispatch_fence=dispatch_fence+1 WHERE id=?")
        .bind(renewed.run_id.to_string())
        .execute(&mut *writer)
        .await
        .unwrap();
    assert!(lab.store.capability_read(token, &mixed).await.is_ok());
    writer.commit().await.unwrap();
    assert_eq!(
        lab.store.capability_read(token, &mixed).await,
        Err(ResourceError::NotFound)
    );
    sqlx::query("UPDATE production_runs SET dispatch_fence=? WHERE id=?")
        .bind(renewed.dispatch_fence as i64)
        .bind(renewed.run_id.to_string())
        .execute(&lab.store.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE production_runs SET lease_deadline_ms=1 WHERE id=?")
        .bind(renewed.run_id.to_string())
        .execute(&lab.store.pool)
        .await
        .unwrap();
    assert_eq!(
        lab.store.capability_read(token, &mixed).await,
        Err(ResourceError::NotFound)
    );
    sqlx::query("UPDATE production_runs SET lease_deadline_ms=? WHERE id=?")
        .bind(renewed.lease_deadline_ms)
        .bind(renewed.run_id.to_string())
        .execute(&lab.store.pool)
        .await
        .unwrap();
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
    let invalid = expiring
        .core_read
        .as_ref()
        .unwrap()
        .expose_to_trusted_gateway();
    {
        let writer = lab.store.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        assert_eq!(
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                lab.store.capability_read(invalid, &mixed)
            )
            .await
            .expect("expiry must bypass the Core writer"),
            Err(ResourceError::NotFound)
        );
        writer.rollback().await.unwrap();
    }
    grant(&lab.store, &proposal, &chat, false).await.unwrap();
    grant(&lab.store, &proposal, &chat, true).await.unwrap();
    let pinned_writer = lab.store.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    for invalid in [
        expiring
            .core_read
            .as_ref()
            .unwrap()
            .expose_to_trusted_gateway(),
        narrow_token,
    ] {
        assert_eq!(
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                lab.store.capability_read(invalid, &mixed)
            )
            .await
            .expect("refusal must bypass the Core writer"),
            Err(ResourceError::NotFound)
        );
    }
    pinned_writer.rollback().await.unwrap();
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

async fn check_exact_queue(lab: &super::tests::Case, token: &str) {
    use super::{observation_tests::input, thread_asks::tests::input_by, ProviderEvent};
    use crate::capability_registry::read::{Query, ReadRequest, Route};
    use orkestr_v2_application::runtime::RuntimeStore;
    use orkestr_v2_contracts::{ExecutionControlRequest, InputAuthor};

    let chat = conversation(lab, "queue-release-chat").await;
    let (_, mut turn) = asking_turn(lab, &chat, "queue-release-run").await;
    lab.handle
        .append_provider_event(&lab.owner, &turn, &input(&turn, 1, ProviderEvent::Started))
        .await
        .unwrap();
    let status = lab
        .handle
        .execution_run_status_authenticated(BROWSER, &chat, &turn.run.run_id)
        .await
        .unwrap()
        .unwrap();
    let (_, cancel) = lab
        .handle
        .stop_execution_for_release_train_authenticated(
            BROWSER,
            &chat,
            &ExecutionControlRequest {
                run_id: turn.run.run_id.clone(),
                expected_revision: status.revision,
                expected_control_revision: status.control_revision,
                request_key: "queue-release".into(),
            },
        )
        .await
        .unwrap();
    turn.run = cancel.new_fenced_admission;
    lab.handle
        .append_provider_event(&lab.owner, &turn, &input(&turn, 2, ProviderEvent::Stopped))
        .await
        .unwrap();

    let key = "queue-release-handback";
    input_by(lab, &chat, key, Some(InputAuthor::V1Agent)).await;
    let (message, event): (String, String) = sqlx::query_as(
        "SELECT m.id,e.id FROM messages m JOIN events e ON e.message_id=m.id AND e.kind='message_accepted'
         WHERE m.conversation_id=? AND m.request_key=?",
    )
    .bind(chat.to_string())
    .bind(key)
    .fetch_one(&lab.store.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO message_request_sources(message_id,owner_id,session_kind,credential_hash)
         VALUES(?,?,'service_browser','synthetic')",
    )
    .bind(&message)
    .bind(lab.owner.to_string())
    .execute(&lab.store.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO source_admission_fences(message_id,expected_provider_generation,source_run_id,
             source_native_session_id,source_provider,source_binding_generation)
         SELECT ?,0,id,native_session_id,provider_kind,binding_generation FROM production_runs WHERE id=?",
    )
    .bind(&message)
    .bind(turn.run.run_id.to_string())
    .execute(&lab.store.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO execution_window_queue(owner_id,conversation_id,request_key,semantic_digest,
             message_id,event_id,input_request_key,state,withdrawal,queued_at_ms)
         VALUES(?,?,'queue-release','synthetic',?,?,'queue-release-handback','withdrawn','input_unavailable',0)",
    )
    .bind(lab.owner.to_string())
    .bind(chat.to_string())
    .bind(&message)
    .bind(&event)
    .execute(&lab.store.pool)
    .await
    .unwrap();
    let mut entry = ReadRequest {
        route: Route::QueueEntry,
        chat: None,
        query: Query::default(),
        selector: Some(event.clone()),
        grant: None,
    };
    let expected = lab.store.capability_read(token, &entry).await.unwrap();
    assert_eq!(expected["source_run"]["terminal_kind"], "stopped");
    assert_eq!(expected["source_run"]["stop_cause"], "platform_cut");
    entry.route = Route::WindowQueue;
    entry.selector = None;
    let page = lab.store.capability_read(token, &entry).await.unwrap();
    assert!(page["items"].as_array().unwrap().contains(&expected));

    sqlx::query(
        "INSERT INTO restricted_threads
            (conversation_id,owner_id,enabled,revision,policy_json,session_id,updated_at_ms)
         VALUES(?,?,1,1,'{}','synthetic',0)",
    )
    .bind(chat.to_string())
    .bind(lab.owner.to_string())
    .execute(&lab.store.pool)
    .await
    .unwrap();
    entry.route = Route::QueueEntry;
    for id in [Uuid::new_v4().to_string(), event] {
        entry.selector = Some(id);
        assert_eq!(
            lab.store.capability_read(token, &entry).await,
            Err(ResourceError::NotFound)
        );
    }
}

async fn check_bounded_run_history(
    store: &Store,
    chat: &orkestr_v2_contracts::ConversationId,
    run: &orkestr_v2_contracts::RunId,
    token: &str,
    request: &mut crate::capability_registry::read::ReadRequest,
) {
    // The latest success lies behind a long gap of cancelled runs without
    // failure evidence. Those runs must count toward the scan cap.
    sqlx::query("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<4096)
        INSERT INTO production_runs(
            id,context_id,incarnation_id,owner_id,conversation_id,session_id,native_session_id,
            provider_kind,binding_generation,message_id,event_id,scope_sequence,claim_generation,
            request_key,input_digest,lease_generation,dispatch_fence,lease_deadline_ms,attempt,state,dispatch_state
        )
        SELECT 'read-history-'||n.i,r.context_id,r.incarnation_id,r.owner_id,r.conversation_id,
            r.session_id,r.native_session_id,r.provider_kind,r.binding_generation,r.message_id,
            r.event_id,100000+n.i,r.claim_generation,'read-history-'||n.i,r.input_digest,
            r.lease_generation,r.dispatch_fence,r.lease_deadline_ms,1,
            CASE WHEN n.i=1 THEN 'succeeded' ELSE 'cancelled' END,'quarantined'
        FROM production_runs r CROSS JOIN n WHERE r.id=?")
        .bind(run.to_string())
        .execute(&store.pool)
        .await
        .unwrap();

    let page = store.capability_read(token, request).await.unwrap();
    let chat = chat.to_string();
    let row = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["conversation_id"] == chat)
        .unwrap();
    assert_eq!(row["history_truncated"], true);
    assert_eq!(row["streak_truncated"], true);
    assert_eq!(row["failure_streak"], 0);
    assert_eq!(row["provider_failure_streak"], 0);
    assert_eq!(row["runs_since"], 256);
    assert_eq!(row["active_deep_run"], run.to_string());
    assert!(
        row["last_success_at_ms"].as_i64().is_some(),
        "success lies beyond the history slice"
    );

    request.query.since_ms = Some(crate::conversation_resources::now_ms() + 60_000);
    let future = store.capability_read(token, request).await.unwrap();
    assert!(future["items"]
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["runs_since"] == 0));
    let future_row = future["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["conversation_id"] == chat)
        .unwrap();
    assert_eq!(future_row["last_success_at_ms"], row["last_success_at_ms"]);
    assert_eq!(future_row["streak_truncated"], true);
    assert_eq!(future_row["failure_streak"], row["failure_streak"]);
    assert_eq!(
        future_row["provider_failure_streak"],
        row["provider_failure_streak"]
    );

    // A valid request for a larger page must still get a continuation.
    sqlx::query(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<21)
         INSERT INTO conversations (id,owner_id,standalone)
         SELECT printf('00000000-0000-4000-8000-%012d',i),owner_id,1
         FROM n CROSS JOIN conversations WHERE id=?",
    )
    .bind(chat)
    .execute(&store.pool)
    .await
    .unwrap();
    request.query.limit = Some(100);
    let first = store.capability_read(token, request).await.unwrap();
    assert_eq!(first["items"].as_array().unwrap().len(), 20);
    request.query.after = Some(first["next_after"].as_i64().unwrap());
    let last = store.capability_read(token, request).await.unwrap();
    assert_eq!(last["items"].as_array().unwrap().len(), 3);
    assert!(last["next_after"].is_null());
    request.query.after = None;
}

async fn check_cut_pagination(lab: &super::tests::Case, token: &str) {
    use crate::capability_registry::read::{Query, ReadRequest, Route};
    use orkestr_v2_contracts::{ConversationId, OwnerId};
    use serde_json::json;

    let mut request = ReadRequest {
        route: Route::DeadlineCuts,
        chat: None,
        query: Query {
            limit: Some(1),
            ..Query::default()
        },
        selector: None,
        grant: None,
    };
    let foreign = {
        let owner = OwnerId(Uuid::new_v4());
        let chat = ConversationId(Uuid::new_v4());
        let mut fixture = lab.store.pool.begin().await.unwrap();
        // The shipping schema allows one owner. Seed a second only in this
        // fixture so the owner-wide read must prove its isolation.
        sqlx::query("PRAGMA ignore_check_constraints=ON")
            .execute(&mut *fixture)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO owners(id,username,password_hash,singleton)
             VALUES(?,'foreign-fixture','fixture-hash',2)",
        )
        .bind(owner.to_string())
        .execute(&mut *fixture)
        .await
        .unwrap();
        sqlx::query("PRAGMA ignore_check_constraints=OFF")
            .execute(&mut *fixture)
            .await
            .unwrap();
        sqlx::query("INSERT INTO conversations(id,owner_id) VALUES(?,?)")
            .bind(chat.to_string())
            .bind(owner.to_string())
            .execute(&mut *fixture)
            .await
            .unwrap();
        fixture.commit().await.unwrap();
        let browser = "cd".repeat(32);
        lab.store.save_session(&browser, &owner).await.unwrap();
        let handle = lab
            .store
            .authorize_supervisor(
                &browser,
                super::tests::config(super::ProductionTakeover::First),
            )
            .await
            .unwrap();
        super::tests::Case {
            store: lab.store.clone(),
            handle,
            root: lab.root.clone(),
            owner,
            conversation: chat,
            token: browser,
        }
    };
    let (_, turn) = asking_turn(&foreign, &foreign.conversation, "cut-foreign").await;
    foreign
        .handle
        .request_platform_cancel(
            &foreign.owner,
            &turn.run.run_id,
            "execution-window-work-deadline",
        )
        .await
        .unwrap();
    assert_eq!(
        lab.store.capability_read(token, &request).await.unwrap(),
        json!({"items":[],"next_after":null})
    );

    let mut visible = Vec::new();
    for (name, old, restricted) in [
        ("cut-too-old", true, false),
        ("cut-restricted", false, true),
        ("cut-visible-first", false, false),
        ("cut-visible-second", false, false),
    ] {
        let chat = conversation(lab, name).await;
        let (_, turn) = asking_turn(lab, &chat, name).await;
        lab.handle
            .request_platform_cancel(
                &lab.owner,
                &turn.run.run_id,
                "execution-window-work-deadline",
            )
            .await
            .unwrap();
        if old {
            sqlx::query(
                "UPDATE events SET occurred_at='2000-01-01T00:00:00.000Z'
                WHERE id=(SELECT event_id FROM production_cancellations WHERE run_id=?)",
            )
            .bind(turn.run.run_id.to_string())
            .execute(&lab.store.pool)
            .await
            .unwrap();
        }
        if restricted {
            sqlx::query(
                "INSERT INTO restricted_threads(
                 conversation_id,owner_id,enabled,revision,policy_json,session_id,updated_at_ms)
                 VALUES(?,?,1,1,'{}','synthetic',0)",
            )
            .bind(chat.to_string())
            .bind(lab.owner.to_string())
            .execute(&lab.store.pool)
            .await
            .unwrap();
        }
        if old || restricted {
            assert_eq!(
                lab.store.capability_read(token, &request).await.unwrap(),
                json!({"items":[],"next_after":null})
            );
        } else {
            if name == "cut-visible-first" {
                seed_cut_read_evidence(lab, &chat, &turn.run.run_id).await;
            }
            visible.push(turn.run.run_id.to_string());
        }
    }

    let first = lab.store.capability_read(token, &request).await.unwrap();
    assert_eq!(first["items"][0]["run_id"], visible[0]);
    let cut = &first["items"][0];
    assert!(cut["input_accepted_at_ms"].is_i64());
    assert!(cut["input_excerpt"].is_null());
    let result_evidence = &cut["result_evidence"];
    assert_eq!(result_evidence["truncated"], true);
    let items = result_evidence["items"].as_array().unwrap();
    assert_eq!(items.len(), 100);
    assert!(items
        .iter()
        .any(|item| item["disposition"] == "held_by_cut"));
    assert!(items
        .iter()
        .any(|item| item["disposition"] == "source_superseded"));
    assert_eq!(cut["undelivered_results"].as_array().unwrap().len(), 98);
    request.query.after = Some(first["next_after"].as_i64().unwrap());
    let second = lab.store.capability_read(token, &request).await.unwrap();
    assert_eq!(second["items"][0]["run_id"], visible[1]);
    assert!(second["next_after"].is_null());

    request.query.since_ms = Some(crate::conversation_resources::now_ms() + 60_000);
    request.query.after = None;
    assert_eq!(
        lab.store.capability_read(token, &request).await.unwrap(),
        json!({"items":[],"next_after":null})
    );
}

async fn seed_cut_read_evidence(
    lab: &super::tests::Case,
    chat: &orkestr_v2_contracts::ConversationId,
    run: &orkestr_v2_contracts::RunId,
) {
    for index in 0..101 {
        super::thread_asks::tests::owner_input(
            lab,
            chat,
            &format!("automatic-host-result-fixture-{index}"),
        )
        .await;
    }
    let mut db = lab.store.pool.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO source_admission_fences(message_id,expected_provider_generation,source_run_id,
             source_native_session_id,source_provider,source_binding_generation)
         SELECT m.id,0,r.id,r.native_session_id,r.provider_kind,r.binding_generation
         FROM production_runs r JOIN messages m ON m.conversation_id=r.conversation_id
         WHERE r.id=? AND m.request_key LIKE 'automatic-host-result-fixture-%' ORDER BY m.sequence",
    )
    .bind(run.to_string())
    .execute(&mut *db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO production_stop_boundaries(event_id,owner_id,conversation_id,run_id,through_scope_sequence)
         SELECT e.id,e.owner_id,e.conversation_id,c.run_id,e.sequence-1
         FROM production_cancellations c JOIN events e ON e.id=c.event_id WHERE c.run_id=?",
    )
    .bind(run.to_string())
    .execute(&mut *db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO production_held_inputs(event_id,conversation_id,scope_sequence,message_id,boundary_event_id,reason)
         SELECT i.event_id,i.conversation_id,i.sequence,i.message_id,b.event_id,'stop_boundary'
         FROM production_stop_boundaries b JOIN reasoning_inbox i ON i.conversation_id=b.conversation_id
         JOIN messages m ON m.id=i.message_id WHERE b.run_id=? AND m.request_key='automatic-host-result-fixture-0'",
    )
    .bind(run.to_string())
    .execute(&mut *db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO owner_input_retirements(id,owner_id,conversation_id,message_id,event_id,
             scope_sequence,request_key,reason,retired_at_ms,receipt_json)
         SELECT ?,m.owner_id,m.conversation_id,m.id,i.event_id,i.sequence,'cut-fixture','source_superseded',0,'{}'
         FROM reasoning_inbox i JOIN messages m ON m.id=i.message_id
         WHERE i.conversation_id=? AND m.request_key='automatic-host-result-fixture-1'",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(chat.to_string())
    .execute(&mut *db)
    .await
    .unwrap();
    db.commit().await.unwrap();
}

async fn check_current_input(
    store: &Store,
    owner: &orkestr_v2_contracts::OwnerId,
    chat: &orkestr_v2_contracts::ConversationId,
    token: &str,
) {
    use crate::capability_registry::read::{Query, ReadRequest, Route};
    use orkestr_v2_contracts::{
        InputAuthor, MessageInput, MessageRevisionKind, MessageRevisionRequest,
        MessageRevisionSource,
    };

    let message = store
        .admit_authenticated_attributed(
            BROWSER,
            owner,
            chat,
            &MessageInput {
                client_message_id: "read-edited".into(),
                text: "original text".into(),
            },
            None,
            None,
            None,
            Some(InputAuthor::Owner),
            None,
        )
        .await
        .unwrap()
        .receipt
        .message_id;

    let request = ReadRequest {
        route: Route::Inputs,
        chat: Some(chat.clone()),
        query: Query::default(),
        selector: None,
        grant: None,
    };
    let original = store.capability_read(token, &request).await.unwrap();
    let original_items = original["items"].as_array().unwrap();
    assert_eq!(original_items.last().unwrap()["text"], "original text");
    let retained = original_items.len() - 1;

    for (index, text) in [Some("edited once"), Some("current text"), None]
        .into_iter()
        .enumerate()
    {
        let receipt = store
            .revise_owner_message(
                BROWSER,
                owner,
                chat,
                &message,
                &MessageRevisionRequest {
                    request_key: format!("read-revision-{index}"),
                    kind: if text.is_some() {
                        MessageRevisionKind::Edit
                    } else {
                        MessageRevisionKind::Delete
                    },
                    text: text.map(str::to_owned),
                    source: MessageRevisionSource::Web,
                    expected_revision: None,
                    part: false,
                },
            )
            .await
            .unwrap();
        if index == 0 {
            assert!(!receipt.agent_saw_earlier_text);
        }
        let page = store.capability_read(token, &request).await.unwrap();
        let items = page["items"].as_array().unwrap();
        assert_eq!(
            items.len(),
            retained + usize::from(text.is_some()),
            "generated notices must be excluded"
        );
        if let Some(text) = text {
            assert_eq!(items.last().unwrap()["text"], text);
        }
    }

    // Withdrawn inputs and generated notices cannot extend the page.
    let mut paged = request;
    paged.query.limit = Some(retained.try_into().unwrap());
    let first = store.capability_read(token, &paged).await.unwrap();
    assert_eq!(first["items"].as_array().unwrap().len(), retained);
    assert!(first["next_after"].is_null());
}

#[tokio::test]
async fn authenticated_dispatch_fences_replay_and_settlement() {
    use crate::{capability_registry::dispatch::*, conversation_resources::now_ms};
    use serde_json::json;

    let mut lab = setup().await;
    lab.store = lab.store.with_capability_lock_operations(true);
    let chat = lab.conversation.clone();
    lab.store.save_session(BROWSER, &lab.owner).await.unwrap();
    let mut proposal = sample("host_tool", "1.0.0", &chat);
    let mut manifest = serde_json::to_value(&proposal.manifest).unwrap();
    manifest["permissions"] = json!(["core:read:conversation"]);
    manifest["operations"][0]["permissions"] = json!(["core:read:conversation"]);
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
    let (_, turn) = asking_turn(&lab, &chat, "attested-dispatch").await;
    let broker = DispatchBroker {
        deployment: Uuid::new_v4(),
        id: Uuid::new_v4(),
        owner: lab.owner.clone(),
    };
    let bearer = "ab".repeat(32);
    let boot = Uuid::new_v4();
    let recovery_secret = "56".repeat(32);
    let mut call = DispatchStart {
        scope: DispatchScope {
            owner: lab.owner.clone(),
            conversation: chat.clone(),
            run: Uuid::parse_str(&turn.run.run_id.to_string()).unwrap(),
            fence: i64::try_from(turn.run.dispatch_fence).unwrap(),
            watcher: None,
        },
        invocation: Uuid::new_v4(),
        id: proposal.manifest.v1().id.clone(),
        version: proposal.manifest.v1().version.clone(),
        operation: serde_json::from_value(json!("lookup")).unwrap(),
        schema: Some(serde_json::from_value(json!("lookup.json")).unwrap()),
        schema_sha256: Some(proof("synthetic-schema")),
        snapshot_sha256: proof("synthetic-payload"),
        argument_sha256: proof("synthetic-argument"),
        package,
        deadline_at_ms: now_ms() + 12_000,
        watcher_target: None,
        replay_only: false,
        recovery_sha256: Some(proof(&format!(
            "orkestr-capability-dispatch-settle-v1:{recovery_secret}"
        ))),
    };
    call.scope.fence += 1;
    assert!(matches!(
        lab.store
            .start_capability_dispatch(&broker, &bearer, &issued.grant, &call, boot)
            .await,
        Err(ResourceError::Unauthorized)
    ));
    call.scope.fence -= 1;
    call.schema = Some(serde_json::from_value(json!("wrong.json")).unwrap());
    assert!(matches!(
        lab.store
            .start_capability_dispatch(&broker, &bearer, &issued.grant, &call, boot)
            .await,
        Err(ResourceError::NotFound)
    ));
    call.schema = Some(serde_json::from_value(json!("lookup.json")).unwrap());
    let DispatchAuthorization::Start {
        core_read: Some(token),
        settle_token,
        ..
    } = lab
        .store
        .start_capability_dispatch(&broker, &bearer, &issued.grant, &call, boot)
        .await
        .unwrap()
    else {
        panic!("expected attested first admission")
    };
    // A replay after pruning has a fresh deadline and recovery key.
    call.deadline_at_ms += 200;
    call.recovery_sha256 = Some(proof("fresh-replay-key"));
    assert!(matches!(
        lab.store
            .start_capability_dispatch(&broker, &bearer, &issued.grant, &call, boot)
            .await
            .unwrap(),
        DispatchAuthorization::Recorded(_)
    ));
    let request = crate::capability_registry::read::ReadRequest {
        route: crate::capability_registry::read::Route::Conversation,
        query: Default::default(),
        chat: Some(chat.clone()),
        selector: None,
        grant: None,
    };
    assert!(lab
        .store
        .capability_read(token.expose_to_trusted_gateway(), &request)
        .await
        .is_ok());
    sqlx::query("UPDATE production_runs SET lease_generation=lease_generation+1 WHERE id=?")
        .bind(call.scope.run.to_string())
        .execute(&lab.store.pool)
        .await
        .unwrap();
    assert!(lab
        .store
        .capability_read(token.expose_to_trusted_gateway(), &request)
        .await
        .is_ok());
    sqlx::query("UPDATE production_runs SET dispatch_fence=dispatch_fence+1 WHERE id=?")
        .bind(call.scope.run.to_string())
        .execute(&lab.store.pool)
        .await
        .unwrap();
    assert!(lab
        .store
        .capability_read(token.expose_to_trusted_gateway(), &request)
        .await
        .is_err());
    let new_grant = lab
        .store
        .issue_agent_timer_grant(&lab.token, &lab.owner, &chat)
        .await
        .unwrap();
    grant(&lab.store, &proposal, &chat, false).await.unwrap();
    assert!(lab
        .store
        .start_capability_dispatch(&broker, &bearer, &new_grant.grant, &call, boot)
        .await
        .is_err());
    sqlx::query("UPDATE capability_audit SET deadline_at_ms=? WHERE invocation_id=?")
        .bind(now_ms() - 1)
        .bind(call.invocation.to_string())
        .execute(&lab.store.pool)
        .await
        .unwrap();
    assert_eq!(
        lab.store
            .reconcile_expired_capability_calls()
            .await
            .unwrap(),
        0
    );
    let mut settle = DispatchSettle {
        scope: call.scope,
        invocation: call.invocation,
        outcome: InvocationOutcome::TimedOut,
        operator_alerts: Vec::new(),
        stop: StopEvidence {
            unit: format!("orkestr-cap-{}.service", call.invocation),
            boot_id: boot,
            admission_closed: true,
            cgroup_empty: false,
            observed_at_ms: now_ms(),
        },
    };
    assert!(matches!(
        lab.store
            .settle_capability_dispatch(&settle_token, &settle)
            .await,
        Err(ResourceError::Invalid)
    ));
    settle.stop.cgroup_empty = true;
    assert!(matches!(
        lab.store.settle_capability_dispatch(&bearer, &settle).await,
        Err(ResourceError::NotFound)
    ));
    assert!(matches!(
        lab.store
            .settle_capability_dispatch(&"cd".repeat(32), &settle)
            .await,
        Err(ResourceError::NotFound)
    ));
    settle.scope.fence += 1;
    assert!(matches!(
        lab.store
            .settle_capability_dispatch(&settle_token, &settle)
            .await,
        Err(ResourceError::NotFound)
    ));
    settle.scope.fence -= 1;
    // Simulate a lost start response, with the broker's gate closed before
    // Core's admission timestamp. The original recovery credential can close it.
    settle.stop.observed_at_ms = now_ms() - 10_000;
    assert!(matches!(
        lab.store.settle_capability_dispatch(&recovery_secret, &settle).await.unwrap(),
        DispatchSettlement::Receipt(receipt) if receipt.outcome == "timed_out"
    ));
    settle.stop.observed_at_ms = now_ms();
    assert!(matches!(
        lab.store.settle_capability_dispatch(&settle_token, &settle).await.unwrap(),
        DispatchSettlement::Receipt(receipt) if receipt.outcome == "timed_out"
    ));
    settle.outcome = InvocationOutcome::Succeeded;
    assert!(matches!(
        lab.store
            .settle_capability_dispatch(&settle_token, &settle)
            .await,
        Err(ResourceError::Conflict("capability_invocation_settled"))
    ));
}

#[tokio::test]
async fn dispatch_operator_alert_is_atomic_and_deduplicated() {
    use crate::{capability_registry::dispatch::*, conversation_resources::now_ms};
    use serde_json::json;

    let mut lab = setup().await;
    lab.store = lab.store.with_capability_lock_operations(true);
    let chat = lab.conversation.clone();
    let destination = conversation(&lab, "operator-route").await;
    lab.store.save_session(BROWSER, &lab.owner).await.unwrap();
    let mut proposal = sample("host_tool", "1.0.0", &chat);
    let mut manifest = serde_json::to_value(&proposal.manifest).unwrap();
    manifest["owner"]["thread"] = json!(format!("thread:{destination}"));
    manifest["permissions"] = json!(["core:read:conversation", "core:deliver:operator-alert"]);
    manifest["operations"][0]["permissions"] = json!(["core:deliver:operator-alert"]);
    manifest["operations"].as_array_mut().unwrap().push(json!({
        "name":"inspect", "permissions":["core:read:conversation"], "input_schema":"lookup.json"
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
    let (_, turn) = asking_turn(&lab, &chat, "dispatch-operator-alert").await;
    let broker = DispatchBroker {
        deployment: Uuid::new_v4(),
        id: Uuid::new_v4(),
        owner: lab.owner.clone(),
    };
    let boot = Uuid::new_v4();
    let bearer = "ab".repeat(32);
    let mut call = DispatchStart {
        scope: DispatchScope {
            owner: lab.owner.clone(),
            conversation: chat.clone(),
            run: Uuid::parse_str(&turn.run.run_id.to_string()).unwrap(),
            fence: i64::try_from(turn.run.dispatch_fence).unwrap(),
            watcher: None,
        },
        invocation: Uuid::new_v4(),
        id: proposal.manifest.v1().id.clone(),
        version: proposal.manifest.v1().version.clone(),
        operation: serde_json::from_value(json!("lookup")).unwrap(),
        schema: Some(serde_json::from_value(json!("lookup.json")).unwrap()),
        schema_sha256: Some(proof("schema")),
        snapshot_sha256: proof("payload"),
        argument_sha256: proof("arguments"),
        package,
        deadline_at_ms: now_ms() + 12_000,
        watcher_target: None,
        replay_only: false,
        recovery_sha256: Some(proof("recovery")),
    };
    let item = json!({"event_id":"fixture:opened", "severity":"warn", "title":"Sample  queue", "summary":"Needs  review"});
    let other = json!({"event_id":"fixture:second", "severity":"info", "title":"Other sample"});
    let expected = ["committed", "committed", "refused", "refused", "refused"];
    let mut committed_post = None;
    for (index, status) in expected.into_iter().enumerate() {
        call.invocation = Uuid::new_v4();
        if index == 3 {
            call.operation = serde_json::from_value(json!("inspect")).unwrap();
        } else if index == 4 {
            call.operation = serde_json::from_value(json!("lookup")).unwrap();
        }
        let DispatchAuthorization::Start {
            settle_token,
            operator_alerts,
            ..
        } = lab
            .store
            .start_capability_dispatch(&broker, &bearer, &issued.grant, &call, boot)
            .await
            .unwrap()
        else {
            panic!("expected a new invocation")
        };
        assert_eq!(operator_alerts, index != 3);
        if index == 4 {
            grant(&lab.store, &proposal, &chat, false).await.unwrap();
            grant(&lab.store, &proposal, &chat, true).await.unwrap();
        }
        let mut changed = item.clone();
        changed["title"] = json!("changed text");
        let mut settlement = DispatchSettle {
            scope: call.scope.clone(),
            invocation: call.invocation,
            outcome: InvocationOutcome::Succeeded,
            operator_alerts: if index == 2 {
                vec![
                    serde_json::from_value(other.clone()).unwrap(),
                    serde_json::from_value(changed).unwrap(),
                ]
            } else if index >= 3 {
                vec![serde_json::from_value(other.clone()).unwrap()]
            } else {
                vec![serde_json::from_value(item.clone()).unwrap()]
            },
            stop: StopEvidence {
                unit: format!("orkestr-cap-{}.service", call.invocation),
                boot_id: boot,
                admission_closed: true,
                cgroup_empty: true,
                observed_at_ms: now_ms(),
            },
        };
        let check = |receipt| {
            let DispatchSettlement::Receipt(receipt) = receipt else {
                panic!("expected a dispatch receipt");
            };
            assert_eq!(receipt.alert_status.as_deref(), Some(status));
            if status == "committed" {
                assert_eq!(receipt.outcome, "succeeded");
                let posts = receipt.alert_post_ids.unwrap();
                assert_eq!(posts.len(), 1);
                Some(posts["fixture:opened"])
            } else {
                assert_eq!(receipt.outcome, "failed");
                assert!(receipt.alert_post_ids.is_none());
                None
            }
        };
        let (first, replay) = tokio::join!(
            lab.store
                .settle_capability_dispatch(&settle_token, &settlement),
            lab.store
                .settle_capability_dispatch(&settle_token, &settlement),
        );
        let post = check(first.unwrap());
        assert_eq!(check(replay.unwrap()), post);
        if index == 0 {
            committed_post = post;
        } else if status == "committed" {
            assert_eq!(post, committed_post);
        }
        let mut replay_call = call.clone();
        replay_call.replay_only = true;
        let replayed = lab
            .store
            .start_capability_dispatch(&broker, &bearer, &issued.grant, &replay_call, boot)
            .await;
        if index == 4 {
            assert!(matches!(
                replayed,
                Err(ResourceError::Conflict("capability_request_id_conflict"))
            ));
        } else {
            let DispatchAuthorization::Recorded(replayed) = replayed.unwrap() else {
                panic!("expected recorded admission");
            };
            assert_eq!(check(DispatchSettlement::Receipt(replayed)), post);
        }
        settlement.operator_alerts.clear();
        assert!(matches!(
            lab.store
                .settle_capability_dispatch(&settle_token, &settlement)
                .await,
            Err(ResourceError::Conflict(
                "capability_operator_alert_conflict"
            ))
        ));
    }
    let posts: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT conversation_id,author,label,text FROM conversation_posts WHERE request_key LIKE 'cap-notify:%'",
    ).fetch_all(&lab.store.pool).await.unwrap();
    assert_eq!(
        posts,
        vec![(
            destination.to_string(),
            "operator".into(),
            "Operator".into(),
            "⚠️ Sample queue\nNeeds review".into()
        )]
    );
    let effects: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM capability_effects WHERE effect_key LIKE 'cap-notify:%' AND committed_at_ms IS NOT NULL",
    ).fetch_one(&lab.store.pool).await.unwrap();
    assert_eq!(effects, 1);
}
