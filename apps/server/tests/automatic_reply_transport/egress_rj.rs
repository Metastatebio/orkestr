use super::{
    fixture::Case,
    ingress_commands::{admitted, Ingress, OWNER},
};
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use orkestr_v2_store_sqlite::whatsapp_egress::{
    enroll_whatsapp_egress_policy_in, EgressSettings, NativeHoldInterval,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::{sqlite::SqliteConnectOptions, Connection, SqliteConnection};
use tower::ServiceExt;
use uuid::Uuid;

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
