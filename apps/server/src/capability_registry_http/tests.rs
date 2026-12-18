use super::*;
use crate::conversation_resources_http::tests::{case, send};
use serde_json::json;
use sha2::{Digest, Sha256};

#[tokio::test]
async fn capability_registry_routes_enforce_browser_and_chat_scope() {
    let lab = case().await;
    let auth = lab.auth();
    let cookie = format!("Cookie: orkestr_v2_session={}", lab.cookie);
    let origin = "Origin: http://127.0.0.1:19882";
    let csrf = format!(
        "X-Orkestr-CSRF: {:x}",
        Sha256::digest(format!("orkestr-v2-browser-csrf-v1:{}", lab.cookie).as_bytes())
    );
    let browser = [&cookie[..], origin, &csrf[..]];
    let (owner, _) = lab
        .state
        .store
        .credentials("synthetic-owner")
        .await
        .unwrap()
        .unwrap();
    let service_value = "b".repeat(64);
    let adapter = lab
        .state
        .store
        .create_service_credential(
            &browser::stored(&lab.cookie),
            "synthetic-hash",
            "fixture",
            &service_value,
        )
        .await
        .unwrap()
        .unwrap();
    let service_cookie_value = "c".repeat(64);
    lab.state
        .store
        .exchange_service_session(&service_value, &browser::stored(&service_cookie_value))
        .await
        .unwrap()
        .unwrap();
    let service_cookie = format!("Cookie: orkestr_v2_session={service_cookie_value}");
    for headers in [vec![], vec![&auth[..]], vec![&service_cookie[..]]] {
        assert_eq!(
            send(&lab.state, "GET", REGISTRY_PATH, &headers, "").await.0,
            401
        );
    }

    let proposal = json!({"manifest": {
        "schema_version":1,"id":"example.guide","version":"1.0.0","kind":"skill",
        "owner":{"thread":"thread:sample-maintainer"},
        "grants":{"default":"deny","chats":[format!("chat:{}", lab.conversation)]},
        "permissions":[],
        "alert_route":{"default":"info","to":"owner_thread","escalate":"owner_digest"}
    }})
    .to_string();
    assert_eq!(
        send(
            &lab.state,
            "POST",
            REGISTRY_PATH,
            &[&cookie, origin],
            &proposal
        )
        .await
        .0,
        403
    );
    lab.state.deploy_drain().set(true);
    let (code, response) = send(&lab.state, "POST", REGISTRY_PATH, &browser, &proposal).await;
    assert_eq!(code, 409);
    assert_eq!(response["code"], "capability_maintenance");
    lab.state.deploy_drain().set(false);
    let (code, response) = send(&lab.state, "POST", REGISTRY_PATH, &browser, &proposal).await;
    assert_eq!(code, 201);
    assert_eq!(response["status"]["lifecycle"], "proposed");
    let path = "/api/v2/capabilities/example.guide/1.0.0/lifecycle";
    let (code, response) = send(
        &lab.state,
        "POST",
        path,
        &browser,
        r#"{"action":"activate"}"#,
    )
    .await;
    assert_eq!(code, 409);
    assert_eq!(response["code"], "capability_lock_operations_disabled");
    let (code, response) = send(
        &lab.state,
        "POST",
        "/api/v2/capabilities/train/lifecycle",
        &[],
        &json!({
            "payload": json!({
                "audience": "fixture",
                "issuer_policy_revision": 1,
                "owner": owner,
                "id": "example.guide",
                "version": "1.0.0",
                "expected_audit_sequence": 1,
                "expires_at_ms": 1,
                "action": {"action":"activate"}
            }).to_string(),
            "train_signature": ""
        })
        .to_string(),
    )
    .await;
    assert_eq!(code, 409);
    assert_eq!(
        response["message"],
        "Capability lock operations not enabled (wave 2)"
    );
    let (code, response) = send(&lab.state, "GET", REGISTRY_PATH, &[&cookie], "").await;
    assert_eq!(code, 200);
    assert_eq!(response["entries"].as_array().unwrap().len(), 1);
    let scoped = lab.path("/capabilities");
    let (code, response) = send(&lab.state, "GET", &scoped, &[&cookie], "").await;
    assert_eq!(code, 200);
    assert_eq!(response["capabilities"], json!([]));
    // An ungranted chat sees zero entries (the proposal above has no grant).
    let view = lab.path("/capabilities/view");
    let caps = lab.path("/capabilities/caps");
    for path in [&view, &caps] {
        assert_eq!(send(&lab.state, "GET", path, &[], "").await.0, 401);
        assert_eq!(send(&lab.state, "GET", path, &[&auth], "").await.0, 401);
    }
    let (code, response) = send(&lab.state, "GET", &view, &[&cookie], "").await;
    assert_eq!(code, 200);
    assert_eq!(response["capabilities"], json!([]));
    let (code, response) = send(&lab.state, "GET", &caps, &[&cookie], "").await;
    assert_eq!(code, 200);
    assert_eq!(response["count"], 0);
    assert_eq!(
        response["text"],
        "No capabilities are granted to this chat."
    );
    assert_eq!(
        send(&lab.state, "GET", &caps, &[&service_cookie], "").await,
        (200, response)
    );
    for path in [&scoped, &view] {
        assert_eq!(
            send(&lab.state, "GET", path, &[&service_cookie], "")
                .await
                .0,
            401
        );
    }
    let alerts = "1".repeat(64);
    lab.state
        .store
        .create_alerts_service_credential(
            &browser::stored(&lab.cookie),
            "synthetic-hash",
            "fixture alerts",
            &alerts,
        )
        .await
        .unwrap()
        .unwrap();
    let alerts_cookie = "2".repeat(64);
    assert!(lab
        .state
        .store
        .exchange_service_session(&alerts, &browser::stored(&alerts_cookie))
        .await
        .unwrap()
        .is_none());
    let alerts_bearer = format!("Authorization: Bearer {alerts}");
    assert_eq!(
        send(&lab.state, "GET", &caps, &[&alerts_bearer], "")
            .await
            .0,
        401
    );
    let other_caps = format!(
        "/api/v2/conversations/{}/capabilities/caps",
        uuid::Uuid::new_v4()
    );
    assert_eq!(
        send(&lab.state, "GET", &other_caps, &[&service_cookie], "")
            .await
            .0,
        404
    );
    assert!(lab
        .state
        .store
        .revoke_service_credential(&browser::stored(&lab.cookie), &adapter)
        .await
        .unwrap());
    assert_eq!(
        send(&lab.state, "GET", &caps, &[&service_cookie], "")
            .await
            .0,
        401
    );
    let unknown = format!(
        "/api/v2/conversations/{}/capabilities/view",
        uuid::Uuid::new_v4()
    );
    assert_eq!(
        send(&lab.state, "GET", &unknown, &[&cookie], "").await.0,
        404
    );
    let grant = lab
        .state
        .store
        .issue_agent_timer_grant(&lab.bearer, &owner, &lab.conversation)
        .await
        .unwrap()
        .grant;
    let header = format!("{AGENT_TIMER_GRANT_HEADER}: {grant}");
    assert_eq!(
        send(&lab.state, "GET", REGISTRY_PATH, &[&header], "")
            .await
            .0,
        401
    );
    assert_eq!(
        send(&lab.state, "GET", &scoped, &[&header], "").await.0,
        401,
        "the shared-directory grant alone has no registry access"
    );
    assert_eq!(
        send(&lab.state, "GET", &scoped, &[&header, &cookie], "")
            .await
            .0,
        401
    );
    for path in [&view, &caps] {
        assert_eq!(
            send(&lab.state, "GET", path, &[&header], "").await.0,
            401,
            "the shared-directory grant alone has no view or caps access"
        );
        assert_eq!(
            send(&lab.state, "GET", path, &[&header, &cookie], "")
                .await
                .0,
            401
        );
    }

    let oversized = format!(r#"{{"manifest":{}}}"#, " ".repeat(REGISTRY_BODY_MAX));
    assert_eq!(
        send(&lab.state, "POST", REGISTRY_PATH, &browser, &oversized)
            .await
            .0,
        413
    );
    lab.finish().await;
}
