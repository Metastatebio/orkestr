use super::{
    fixture::Case,
    ingress_commands::{admitted, Ingress, MEMBER, OWNER},
};
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use orkestr_v2_contracts::capability::registry::InvocationOutcome;
use orkestr_v2_store_sqlite::capability_registry::{
    core_calls::{CallSource, CoreCallRequest, CoreCallSettlement, CoreCallStatus},
    runner::LiveRunner,
};
use orkestr_v2_store_sqlite::whatsapp_egress::{
    enroll_whatsapp_egress_policy_in, EgressSettings, NativeHoldInterval,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::{sqlite::SqliteConnectOptions, Connection, SqliteConnection};
use tower::ServiceExt;
use uuid::Uuid;

const LANES: &str = "orkestr.coordinator-lanes";

async fn connection(case: &Case) -> SqliteConnection {
    SqliteConnection::connect_with(
        &SqliteConnectOptions::new().filename(case.root.join("core.sqlite3")),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn locally_admitted_origin_is_scoped_and_pinned_with_its_author() {
    let c = Case::new(true).await;
    let ingress = Ingress::new(&c).await;
    let mut db = connection(&c).await;
    let mut tx = db.begin().await.unwrap();
    let mut settings = EgressSettings::default();
    settings.presentation.connected_assistant_label = Some("Fixture helper".into());
    settings.presentation.reply_prefix = Some("sample:".into());
    enroll_whatsapp_egress_policy_in(&mut tx, &ingress.scope, 1, &settings, &"a".repeat(64))
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        c.store
            .whatsapp_egress_policy(&ingress.scope)
            .await
            .unwrap()
            .settings,
        settings
    );

    let secret = "b".repeat(64);
    let owner_session = "browser:owner-fixture";
    let adapter_cookie = "c".repeat(64);
    let adapter_session = format!("browser:{adapter_cookie}");
    c.store.save_session(owner_session, &c.owner).await.unwrap();
    c.store
        .create_service_credential(owner_session, "synthetic-hash", "fixture", &secret)
        .await
        .unwrap()
        .unwrap();
    c.store
        .exchange_service_session(&secret, &adapter_session)
        .await
        .unwrap()
        .unwrap();
    let prefix = "[Orkestr V1: Ä]\n\n";
    let original = "x".repeat(22_000);
    let request = json!({
        "client_message_id": "local-request", "text": format!("{prefix}{original}\n\n[Origin note]"),
        "author": "v1_agent",
        "local_origin": {"label":"Fixture label","source":"thread_bridge_message","sender_ref":"fixture:helper",
                         "group_reply":true,"request_spans":[[prefix.len(), prefix.len()+original.len()]]},
    });
    assert!(c
        .store
        .admit_message_request(
            owner_session,
            &c.owner,
            &c.conversation,
            serde_json::from_value(request.clone()).unwrap(),
            None
        )
        .await
        .is_err());
    let app = orkestr_v2_server::router(
        orkestr_v2_server::AppState::new(
            c.store.clone(),
            "synthetic-bootstrap-token-at-least-32-bytes".into(),
            "http://localhost".into(),
        )
        .unwrap(),
    );
    let send = |body: String| {
        app.clone().oneshot(
            Request::post(format!("/api/v2/conversations/{}/messages", c.conversation))
                .header("content-type", "application/json")
                .header("host", "localhost")
                .header("origin", "http://localhost")
                .header("cookie", format!("orkestr_v2_session={adapter_cookie}"))
                .header(
                    "x-orkestr-csrf",
                    format!(
                        "{:x}",
                        Sha256::digest(format!("orkestr-v2-browser-csrf-v1:{adapter_cookie}"))
                    ),
                )
                .body(Body::from(body))
                .unwrap(),
        )
    };
    let mut invalid_span = request.clone();
    invalid_span["local_origin"]["request_spans"][0][0] = json!(prefix.find('Ä').unwrap() + 1);
    assert_eq!(
        send(invalid_span.to_string()).await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
    let mut body = request.to_string();
    assert!(body.len() < 23_000);
    body.push_str(&" ".repeat(40 * 1024 - body.len()));
    assert_eq!(
        send(body.clone() + " ").await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
    let response = send(body).await.unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let receipt: orkestr_v2_contracts::Receipt =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    let local = c
        .store
        .whatsapp_local_inputs(&c.owner, &c.conversation, &ingress.scope.binding_id, 0, 32)
        .await
        .unwrap();
    assert_eq!(local.len(), 1);
    assert_eq!(local[0].message_id, receipt.message_id.to_string());
    assert_eq!(local[0].text, original);
    assert_eq!(
        local[0].connected_assistant_label.as_deref(),
        Some("Fixture helper")
    );
    assert!(c
        .store
        .whatsapp_local_inputs(&c.owner, &c.conversation, "other-binding", 0, 32)
        .await
        .unwrap()
        .is_empty());
    db.close().await.unwrap();
    c.cleanup().await;
}

async fn install_host_tool(
    c: &Case,
    db: &mut SqliteConnection,
    id: &str,
    operations: serde_json::Value,
    tier: i64,
) -> orkestr_v2_store_sqlite::Store {
    let digest = "a".repeat(64);
    let permissions: Vec<_> = operations
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|op| op["permissions"].as_array().unwrap())
        .collect();
    let capability = json!({
        "schema_version":1,"id":id,"version":"0.1.0","kind":"host_tool","lifecycle":"active",
        "owner":{"thread":"thread:fixture"},"grants":{"default":"deny","chats":["chat:whatsapp-owner"]},
        "permissions":permissions,"operations":operations,
        "alert_route":{"default":"warn","to":"owner_thread","escalate":"owner_digest"},
        "health":{"probe":"bin/health","interval":"10m","stale_after":"30m"}
    });
    let package = json!({
        "version":"0.1.0","manifest_sha256":digest,"source_commit":"b".repeat(40),
        "package_sha256":digest,"release_lock_sha256":digest
    });
    sqlx::query(
        "INSERT INTO capability_versions(owner_id,capability_id,version,manifest,manifest_sha256,
         required_tier,lifecycle,package,current_install,health_observed_at_ms,health_valid_until_ms,health_ok)
         VALUES(?,?,'0.1.0',?,?,?,'active',?,1,unixepoch()*1000,unixepoch()*1000+600000,1)",
    )
    .bind(c.owner.to_string()).bind(id).bind(capability.to_string())
    .bind(&digest).bind(tier).bind(package.to_string()).execute(db).await.unwrap();
    c.store
        .clone()
        .with_capability_lock_operations(true)
        .with_live_capability_runners(
            [(
                serde_json::from_value(json!(id)).unwrap(),
                LiveRunner {
                    target: Uuid::new_v4(),
                    package_sha256: serde_json::from_value(json!(digest)).unwrap(),
                },
            )]
            .into(),
        )
}

async fn grant_host_tool(c: &Case, store: &orkestr_v2_store_sqlite::Store, id: &str) {
    use orkestr_v2_contracts::capability::registry::CapabilityGrantChange;

    let owner_session = "browser:root-capability-fixture";
    c.store.save_session(owner_session, &c.owner).await.unwrap();
    store
        .change_capability_grant(
            owner_session,
            &serde_json::from_value(json!(id)).unwrap(),
            &serde_json::from_value(json!("0.1.0")).unwrap(),
            &c.conversation,
            CapabilityGrantChange { enabled: true },
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn root_call_claims_once_and_replays_its_exact_result() {
    let c = Case::new(true).await;
    let mut ingress = Ingress::new(&c).await;
    let ordinary = admitted(
        &ingress
            .send(&c, OWNER, "An ordinary owner message")
            .await
            .unwrap(),
    );
    let mut db = connection(&c).await;
    let store = install_host_tool(
        &c, &mut db, LANES,
        json!([{"name":"read","permissions":["fs:read:coordinator-lanes"],"input_schema":"schemas/read.json"}]),
        1,
    ).await;
    grant_host_tool(&c, &store, LANES).await;
    let command = admitted(&ingress.send(&c, OWNER, "/lanes").await.unwrap());
    let arguments = json!({});
    let request = |message| CoreCallRequest {
        owner: &c.owner,
        conversation: &c.conversation,
        binding_id: &ingress.scope.binding_id,
        message,
        source: CallSource::Command,
        capability: LANES,
        operation: "read",
        arguments: &arguments,
        timeout_seconds: 10,
    };
    assert!(matches!(
        store.request_core_call(request(&ordinary)).await.unwrap(),
        CoreCallStatus::Unavailable
    ));
    assert!(matches!(
        store.request_core_call(request(&command)).await.unwrap(),
        CoreCallStatus::Pending
    ));
    let claim = store.claim_core_call(&c.owner).await.unwrap().unwrap();
    assert_eq!(claim.conversation, c.conversation);
    assert_eq!(claim.arguments, arguments);
    assert!(store.claim_core_call(&c.owner).await.unwrap().is_none());

    let result = json!({"file":"7b7d"});
    let settlement = |result| CoreCallSettlement {
        id: claim.id,
        claim: claim.claim,
        outcome: InvocationOutcome::Succeeded,
        result: Some(result),
    };
    store
        .settle_core_call(&c.owner, settlement(result.clone()))
        .await
        .unwrap();
    store
        .settle_core_call(&c.owner, settlement(result.clone()))
        .await
        .unwrap();
    assert!(store
        .settle_core_call(&c.owner, settlement(json!({"file":null})))
        .await
        .is_err());
    assert!(matches!(
        store.request_core_call(request(&command)).await.unwrap(),
        CoreCallStatus::Finished(InvocationOutcome::Succeeded, Some(value)) if value == result
    ));
    db.close().await.unwrap();
    c.cleanup().await;
}

#[tokio::test]
async fn a_revoked_owner_sender_neither_requests_nor_runs_a_root_call() {
    let c = Case::new(true).await;
    let mut ingress = Ingress::new(&c).await;
    let mut db = connection(&c).await;
    let store = install_host_tool(
        &c, &mut db, LANES,
        json!([{"name":"read","permissions":["fs:read:coordinator-lanes"],"input_schema":"schemas/read.json"}]),
        1,
    ).await;
    grant_host_tool(&c, &store, LANES).await;
    let mut commands = Vec::new();
    for _ in 0..3 {
        commands.push(admitted(&ingress.send(&c, OWNER, "/lanes").await.unwrap()));
    }
    let arguments = json!({});
    let request = |message| CoreCallRequest {
        owner: &c.owner,
        conversation: &c.conversation,
        binding_id: &ingress.scope.binding_id,
        message,
        source: CallSource::Command,
        capability: LANES,
        operation: "read",
        arguments: &arguments,
        timeout_seconds: 10,
    };
    let revoke = |sender| store.revoke_whatsapp_alias(&c.owner, &ingress.scope.binding_id, sender);

    // Another person's end leaves the owner's calls alone.
    revoke(MEMBER).await.unwrap();
    assert!(matches!(
        store.request_core_call(request(&commands[0])).await.unwrap(),
        CoreCallStatus::Pending
    ));
    assert!(store.claim_core_call(&c.owner).await.unwrap().is_some());

    // The second command is requested before the owner's sender ends.
    assert!(matches!(
        store.request_core_call(request(&commands[1])).await.unwrap(),
        CoreCallStatus::Pending
    ));
    revoke(OWNER).await.unwrap();
    assert!(store.claim_core_call(&c.owner).await.unwrap().is_none());
    assert!(matches!(
        store.request_core_call(request(&commands[2])).await.unwrap(),
        CoreCallStatus::Unavailable
    ));
    db.close().await.unwrap();
    c.cleanup().await;
}

#[tokio::test]
async fn model_command_queues_argv_and_resumes_with_the_scoped_root_result() {
    use super::ingress_commands::{answers, sends};
    use orkestr_v2_server::whatsapp_egress::command_answers::{AnswerState, CommandAnswers};

    const MODEL: &str = "orkestr.whatsapp-model-switch";
    let c = Case::new(true).await;
    let mut ingress = Ingress::new(&c).await;
    let mut db = connection(&c).await;
    let store = install_host_tool(&c, &mut db, MODEL, json!([
        {"name":"run", "permissions":["host:root:model-switch"], "input_schema":"schemas/run.json"},
        {"name":"history", "permissions":["fs:read:model-switch-records"], "input_schema":"schemas/history.json"}
    ]), 2).await;
    let input = admitted(&ingress.send(&c, OWNER, "/model").await.unwrap());
    let args = json!({"args": ["--status", "--json"]});
    let request = || CoreCallRequest {
        owner: &c.owner,
        conversation: &c.conversation,
        binding_id: &ingress.scope.binding_id,
        message: &input,
        source: CallSource::Command,
        capability: MODEL,
        operation: "run",
        arguments: &args,
        timeout_seconds: 45,
    };
    assert!(matches!(
        store.request_core_call(request()).await.unwrap(),
        CoreCallStatus::Unavailable
    ));
    grant_host_tool(&c, &store, MODEL).await;
    let driver = CommandAnswers {
        store: &store,
        ..answers(&c, &ingress)
    };
    let mut state = AnswerState::default();
    let offset = |_| 0;
    assert_eq!(
        driver
            .drive(&mut state, None, 100.0, &offset)
            .await
            .unwrap(),
        0
    );
    assert!(sends(&c).await.is_empty());
    let other = orkestr_v2_contracts::OwnerId(Uuid::new_v4());
    assert!(store.claim_core_call(&other).await.unwrap().is_none());
    let claim = store.claim_core_call(&c.owner).await.unwrap().unwrap();
    assert_eq!(claim.owner, c.owner);
    assert_eq!(claim.conversation, c.conversation);
    assert_eq!(claim.arguments, args);
    assert_eq!(claim.operation, "run");
    let status = json!({"chats": [{
        "conversation": c.conversation, "name": "Fixture", "provider": "codex",
        "model": "gpt-6.1-sol", "effort": "high"
    }]});
    store
        .settle_core_call(
            &c.owner,
            CoreCallSettlement {
                id: claim.id,
                claim: claim.claim,
                outcome: InvocationOutcome::Succeeded,
                result: Some(json!({"code": 0, "stdout": status.to_string(), "stderr": ""})),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        driver
            .drive(&mut state, None, 101.0, &offset)
            .await
            .unwrap(),
        1
    );
    let queued = sends(&c).await;
    assert_eq!(queued.len(), 1);
    assert!(queued[0].0.starts_with("whatsapp-egress:cmd_model:"));
    assert_eq!(
        queued[0].1,
        format!(
            "fixture: This chat (Fixture):
Agent: codex gpt-6.1-sol, effort high{}",
            orkestr_v2_server::whatsapp_egress::commands::SWITCH_FOOTER
        )
    );
    db.close().await.unwrap();
    c.cleanup().await;
}

#[tokio::test]
async fn native_hold_receipt_pins_the_released_queue_age() {
    let c = Case::new(true).await;
    let mut ingress = Ingress::new(&c).await;
    let input = admitted(
        &ingress
            .send(&c, OWNER, "Wait for the native terminal")
            .await
            .unwrap(),
    );
    let owner = c.owner.to_string();
    let conversation = c.conversation.to_string();
    let input = input.to_string();
    let recovery = || {
        c.store.whatsapp_recovery_evidence(
            &c.token,
            (&owner, &conversation),
            &ingress.scope.binding_id,
            &input,
        )
    };
    let admitted_ms = recovery().await.unwrap().attempts[0].admitted_ms;
    let release = admitted_ms + 1;
    let interval = NativeHoldInterval {
        conversation_id: c.conversation.clone(),
        started_ms: admitted_ms,
        expires_ms: admitted_ms + 30_000,
        released_ms: Some(release),
    };
    c.store
        .record_whatsapp_hold_intervals(&c.owner, &c.conversation, &[interval])
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    assert_eq!(recovery().await.unwrap().waited_until_ms, Some(release));
    c.cleanup().await;
}
