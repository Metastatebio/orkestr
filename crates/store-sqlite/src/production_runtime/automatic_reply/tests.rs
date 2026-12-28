use super::*;
use crate::production_runtime::tests::{setup, Case};
async fn enabled(f: &Case) -> AutomaticReplyProducer {
    let p = f
        .handle
        .bind_automatic_reply_route(
            &f.token,
            &f.conversation,
            Uuid::new_v4(),
            "synthetic-account",
            0,
        )
        .await
        .unwrap();
    permission(f, &p, true, 0, "enable").await;
    p
}
async fn permission(f: &Case, p: &AutomaticReplyProducer, enabled: bool, revision: i64, key: &str) {
    f.store
        .set_automatic_reply_permission_authenticated(
            &f.token,
            &f.conversation,
            &AutomaticReplyPermissionRequest {
                route_id: p.route,
                expected_route_generation: p.generation,
                expected_permission_revision: revision,
                request_key: key.into(),
                enabled,
            },
        )
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn foreign_browser_and_revoked_historical_permission_refuse_without_writes() {
    let f = setup().await;
    let p = enabled(&f).await;
    let request = AutomaticReplyPermissionRequest {
        route_id: p.route,
        expected_route_generation: 1,
        expected_permission_revision: 0,
        request_key: "enable".into(),
        enabled: true,
    };
    let before: Vec<(String, String)> =
        sqlx::query_as("SELECT request_json,receipt_json FROM automatic_reply_permissions")
            .fetch_all(&f.store.pool)
            .await
            .unwrap();
    assert!(f
        .store
        .set_automatic_reply_permission_authenticated("unknown-browser", &f.conversation, &request)
        .await
        .is_err());
    let foreign = ConversationId(Uuid::new_v4());
    assert!(f
        .store
        .set_automatic_reply_permission_authenticated(&f.token, &foreign, &request)
        .await
        .is_err());
    f.store.revoke_session(&f.token).await.unwrap();
    assert!(f
        .store
        .set_automatic_reply_permission_authenticated(&f.token, &f.conversation, &request)
        .await
        .is_err());
    let after: Vec<(String, String)> =
        sqlx::query_as("SELECT request_json,receipt_json FROM automatic_reply_permissions")
            .fetch_all(&f.store.pool)
            .await
            .unwrap();
    assert_eq!(before, after);
    f.handle.close().await;
    f.store.close().await;
    std::fs::remove_dir_all(f.root).unwrap();
}
