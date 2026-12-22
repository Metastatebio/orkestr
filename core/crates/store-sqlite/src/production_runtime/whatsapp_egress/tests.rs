use super::*;

const ACCOUNT: &str = "fixture-account";

async fn core_account(f: &super::super::tests::Case, owner_kind: &str) {
    sqlx::query(
        "INSERT INTO whatsapp_transport_accounts(account_id,peer_id) VALUES(?,'fixture-peer')
         ON CONFLICT(account_id) DO NOTHING",
    )
    .bind(ACCOUNT)
    .execute(&f.store.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO whatsapp_sender_accounts(account_id,epoch,owner_kind,state)
         VALUES(?,0,?,'inactive')
         ON CONFLICT(account_id) DO UPDATE SET owner_kind=excluded.owner_kind",
    )
    .bind(ACCOUNT)
    .bind(owner_kind)
    .execute(&f.store.pool)
    .await
    .unwrap();
}

/// An open export cut whose cohort holds `binding-a` for the fixture's
/// conversation.
async fn open_cut(f: &super::super::tests::Case, generation: i64) {
    let cohort = serde_json::json!([{
        "cohort": {
            "route": {"binding_id": "binding-a", "account_id": ACCOUNT,
                      "chat_id": "chat-a@g.us", "chat_kind": "group"},
            "legacy_thread": "thread-a",
            "producer_starts": {"core": 0, "legacy_outbox": 0, "legacy_rediscovery": 0}
        },
        "generation": 1,
        "owner": f.owner.to_string(),
        "conversation": f.conversation.to_string(),
        "after_send_sequence": 0
    }]);
    sqlx::query("INSERT INTO whatsapp_export_cuts VALUES(?,?,?,?)")
        .bind(ACCOUNT)
        .bind(generation)
        .bind("c".repeat(64))
        .bind(cohort.to_string())
        .execute(&f.store.pool)
        .await
        .unwrap();
}

async fn route_row(f: &super::super::tests::Case, route: Uuid) -> (i64, i64, bool) {
    sqlx::query_as(
        "SELECT generation,permission_revision,enabled FROM automatic_reply_routes WHERE id=?",
    )
    .bind(route.to_string())
    .fetch_one(&f.store.pool)
    .await
    .unwrap()
}

async fn input_generation(f: &super::super::tests::Case, input: Uuid) -> i64 {
    sqlx::query_scalar("SELECT route_generation FROM automatic_reply_inputs WHERE id=?")
        .bind(input.to_string())
        .fetch_one(&f.store.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn egress_context_is_reserved_and_replaces_only_an_expired_predecessor() {
    let f = super::super::tests::setup().await;
    let fence = whatsapp_egress_fence(&f.owner, ACCOUNT, &"a".repeat(64), 1);
    let egress = f
        .store
        .authorize_whatsapp_egress_supervisor(&f.token)
        .await
        .unwrap();
    assert!(matches!(
        f.store.authorize_whatsapp_egress_supervisor(&f.token).await,
        Err(RuntimeStoreError::Busy)
    ));
    assert!(matches!(
        egress.context().unwrap().require_provider_context(),
        Err(RuntimeStoreError::Fenced)
    ));
    let first = egress
        .bind_whatsapp_egress_route(&f.token, &f.conversation, "binding-a", ACCOUNT, &fence)
        .await
        .unwrap();
    assert_eq!(first.producer.route_generation(), 1);
    assert_eq!(
        first.producer.route_id(),
        whatsapp_egress_route_id(&f.owner, ACCOUNT, "binding-a")
    );
    assert!(matches!(
        f.handle.retire_whatsapp_egress_supervisor().await,
        Err(RuntimeStoreError::Fenced)
    ));
    egress.retire_whatsapp_egress_supervisor().await.unwrap();
    let successor = f
        .store
        .authorize_whatsapp_egress_supervisor(&f.token)
        .await
        .unwrap();
    assert!(egress
        .bind_whatsapp_egress_route(&f.token, &f.conversation, "binding-a", ACCOUNT, &fence)
        .await
        .is_err());
    // Never granted: the re-bind leaves the route disabled.
    let moved = successor
        .bind_whatsapp_egress_route(&f.token, &f.conversation, "binding-a", ACCOUNT, &fence)
        .await
        .unwrap();
    assert_eq!(moved.producer.route_generation(), 2);
    assert_eq!(
        route_row(&f, moved.producer.route_id()).await,
        (2, 1, false)
    );
    assert!(successor.renew_whatsapp_egress_credential().await.unwrap() > 0);
    assert!(matches!(
        f.handle.renew_whatsapp_egress_credential().await,
        Err(RuntimeStoreError::Fenced)
    ));
}

#[tokio::test]
async fn a_granted_route_carries_its_grant_and_inputs_under_the_same_fence_only() {
    let f = super::super::tests::setup().await;
    core_account(&f, "core").await;
    open_cut(&f, 1).await;
    let fence = whatsapp_egress_fence(&f.owner, ACCOUNT, &"a".repeat(64), 1);
    let other = whatsapp_egress_fence(&f.owner, ACCOUNT, &"b".repeat(64), 1);
    let egress = f
        .store
        .authorize_whatsapp_egress_supervisor(&f.token)
        .await
        .unwrap();
    let bound = egress
        .bind_whatsapp_egress_route(&f.token, &f.conversation, "binding-a", ACCOUNT, &fence)
        .await
        .unwrap();
    let route = bound.producer.route_id();
    // Only a member of the open cut is granted.
    assert!(matches!(
        egress
            .grant_whatsapp_egress_route(&f.token, &bound.producer, "binding-a", 2, &fence)
            .await,
        Err(RuntimeStoreError::Fenced)
    ));
    let granted = egress
        .grant_whatsapp_egress_route(&f.token, &bound.producer, "binding-a", 1, &fence)
        .await
        .unwrap();
    assert_eq!(granted, 1);
    // A repeat under the same fence is idempotent.
    assert_eq!(
        egress
            .grant_whatsapp_egress_route(&f.token, &bound.producer, "binding-a", 1, &fence)
            .await
            .unwrap(),
        1
    );
    let input = egress
        .register_automatic_reply_input(&f.token, &bound.producer, Uuid::from_u128(7), "output")
        .await
        .unwrap()
        .input_id;

    // Restart under the same fence: the grant and the input move along.
    egress.retire_whatsapp_egress_supervisor().await.unwrap();
    let second = f
        .store
        .authorize_whatsapp_egress_supervisor(&f.token)
        .await
        .unwrap();
    let carried = second
        .bind_whatsapp_egress_route(&f.token, &f.conversation, "binding-a", ACCOUNT, &fence)
        .await
        .unwrap();
    assert_eq!(route_row(&f, route).await, (2, 3, true));
    assert_eq!(input_generation(&f, input).await, 2);
    let replay = second
        .register_automatic_reply_input(&f.token, &carried.producer, Uuid::from_u128(7), "output")
        .await
        .unwrap();
    assert_eq!(replay.input_id, input);

    // Another manifest: the grant does not carry and the input stays behind.
    second.retire_whatsapp_egress_supervisor().await.unwrap();
    let third = f
        .store
        .authorize_whatsapp_egress_supervisor(&f.token)
        .await
        .unwrap();
    let refused = third
        .bind_whatsapp_egress_route(&f.token, &f.conversation, "binding-a", ACCOUNT, &other)
        .await
        .unwrap();
    assert_eq!(route_row(&f, route).await, (3, 4, false));
    assert_eq!(input_generation(&f, input).await, 2);
    assert!(third
        .register_automatic_reply_input(&f.token, &refused.producer, Uuid::from_u128(7), "output")
        .await
        .is_err());
    // A grant under the new fence does not carry once Legacy owns the
    // account, and Legacy refuses new grants.
    third
        .grant_whatsapp_egress_route(&f.token, &refused.producer, "binding-a", 1, &other)
        .await
        .unwrap();
    core_account(&f, "legacy").await;
    assert!(matches!(
        third
            .grant_whatsapp_egress_route(&f.token, &refused.producer, "binding-a", 1, &other)
            .await,
        Err(RuntimeStoreError::Fenced)
    ));
    third.retire_whatsapp_egress_supervisor().await.unwrap();
    let fourth = f
        .store
        .authorize_whatsapp_egress_supervisor(&f.token)
        .await
        .unwrap();
    fourth
        .bind_whatsapp_egress_route(&f.token, &f.conversation, "binding-a", ACCOUNT, &other)
        .await
        .unwrap();
    assert_eq!(route_row(&f, route).await, (4, 6, false));
}

#[tokio::test]
async fn a_revoked_route_is_not_granted_again_under_the_same_fence() {
    let f = super::super::tests::setup().await;
    core_account(&f, "core").await;
    open_cut(&f, 1).await;
    let fence = whatsapp_egress_fence(&f.owner, ACCOUNT, &"a".repeat(64), 1);
    let egress = f
        .store
        .authorize_whatsapp_egress_supervisor(&f.token)
        .await
        .unwrap();
    let bound = egress
        .bind_whatsapp_egress_route(&f.token, &f.conversation, "binding-a", ACCOUNT, &fence)
        .await
        .unwrap();
    egress
        .grant_whatsapp_egress_route(&f.token, &bound.producer, "binding-a", 1, &fence)
        .await
        .unwrap();
    // The owner revokes the route; a restart under the same cut keeps it off.
    sqlx::query("UPDATE automatic_reply_routes SET enabled=0 WHERE id=?")
        .bind(bound.producer.route_id().to_string())
        .execute(&f.store.pool)
        .await
        .unwrap();
    egress.retire_whatsapp_egress_supervisor().await.unwrap();
    let second = f
        .store
        .authorize_whatsapp_egress_supervisor(&f.token)
        .await
        .unwrap();
    let rebound = second
        .bind_whatsapp_egress_route(&f.token, &f.conversation, "binding-a", ACCOUNT, &fence)
        .await
        .unwrap();
    assert!(matches!(
        second
            .grant_whatsapp_egress_route(&f.token, &rebound.producer, "binding-a", 1, &fence)
            .await,
        Err(RuntimeStoreError::Fenced)
    ));
    assert!(!route_row(&f, bound.producer.route_id()).await.2);
    // A sealed cut grants nothing.
    let next = whatsapp_egress_fence(&f.owner, ACCOUNT, &"a".repeat(64), 2);
    sqlx::query("INSERT INTO whatsapp_reversal_inventories VALUES(?,1,1,?,'{}')")
        .bind(ACCOUNT)
        .bind("d".repeat(64))
        .execute(&f.store.pool)
        .await
        .unwrap();
    assert!(matches!(
        second
            .grant_whatsapp_egress_route(&f.token, &rebound.producer, "binding-a", 1, &next)
            .await,
        Err(RuntimeStoreError::Fenced)
    ));
}
