use super::*;
use orkestr_v2_application::IntakeStore;
use orkestr_v2_contracts::MessageInput;
use sha2::{Digest, Sha384};

const FORWARD: &[u8] = include_bytes!("../../../migrations/0142_whatsapp_ingress.sql");
const DOWN: &str = include_str!("../../../migrations-down/0142_whatsapp_ingress.down.sql");
const PIN: &str = include_str!("../../../migrations-down/0142_whatsapp_ingress.sha384");

fn group() -> BindingScope<'static> {
    BindingScope {
        binding_id: "group-binding",
        chat_id: "1000@g.us",
        chat_kind: ChatKind::Group,
    }
}

async fn grant(store: &Store, owner: &OwnerId, conversation: &ConversationId) {
    store
        .grant_whatsapp_account(&AccountGrant {
            account_id: "account-a",
            peer_id: "peer-a",
            enabled: true,
        })
        .await
        .unwrap();
    store
        .grant_whatsapp_binding(&BindingGrant {
            scope: group(),
            account_id: "account-a",
            owner,
            conversation,
            pending_limit: 2,
            attachments_enabled: true,
            read_receipts_enabled: false,
        })
        .await
        .unwrap();
    for (sender, participant, role, label) in [
        ("owner", "owner", AuthorRole::Owner, "Owner"),
        ("member@lid", "member", AuthorRole::Member, "Participant"),
        ("member@c.us", "member", AuthorRole::Member, "Participant"),
    ] {
        store
            .grant_whatsapp_alias(
                owner,
                group().binding_id,
                &AliasGrant {
                    sender_id: sender,
                    participant_id: participant,
                    role,
                    label,
                },
            )
            .await
            .unwrap();
    }
    store
        .set_whatsapp_intake(owner, group().binding_id, BindingState::Enabled, true)
        .await
        .unwrap();
}

#[tokio::test]
async fn whatsapp_ingress_reservation_dedupes_with_verified_author_and_survives_restart() {
    let dir = crate::capability_registry::tests::Scratch::new();
    let path = dir.db();
    let store = Store::open(&path).await.unwrap();
    let conversation = store.setup("fixture", "fixture-hash").await.unwrap();
    let (owner, _) = store.credentials("fixture").await.unwrap().unwrap();
    grant(&store, &owner, &conversation).await;
    assert!(matches!(
        store
            .begin_whatsapp_session("wrong-peer", "account-a")
            .await,
        Err(StoreError::NotFound)
    ));
    let mut session = Session {
        peer_id: "peer-a",
        account_id: "account-a",
        epoch: store
            .begin_whatsapp_session("peer-a", "account-a")
            .await
            .unwrap(),
    };
    let mut observation = Observation {
        event_id: "event-a",
        provider_message_id: "message-a",
        sender_id: "unknown",
        from_me: true,
        expects_media: false,
        kind: EventKind::Message,
        observed_at_ms: 9_100_000_000_000_000_000,
    };
    assert!(matches!(
        store
            .reserve_whatsapp_ingress(&session, &group(), &observation)
            .await,
        Err(StoreError::NotFound)
    ));
    observation.sender_id = "member@lid";
    let scope = group();
    let (first, retry) = tokio::join!(
        store.reserve_whatsapp_ingress(&session, &scope, &observation),
        store.reserve_whatsapp_ingress(&session, &scope, &observation),
    );
    let first = first.unwrap();
    assert_eq!(first, retry.unwrap());
    assert_eq!(first.sequence, 1);
    let author: (String, String, String, String) = sqlx::query_as(
        "SELECT participant_id,author_role,author_label,observed_at_ms FROM whatsapp_ingress_events",
    )
    .fetch_one(&store.pool)
    .await
    .unwrap();
    assert_eq!(
        author,
        (
            "member".into(),
            "member".into(),
            "Participant".into(),
            "9100000000000000000".into()
        )
    );
    observation.event_id = "second-event-for-message-a";
    assert!(matches!(
        store
            .reserve_whatsapp_ingress(&session, &group(), &observation)
            .await,
        Err(StoreError::Conflict)
    ));
    observation.event_id = "event-a";
    store.close().await;

    let store = Store::open(&path).await.unwrap();
    let next = store
        .begin_whatsapp_session("peer-a", "account-a")
        .await
        .unwrap();
    assert!(matches!(
        store
            .reserve_whatsapp_ingress(&session, &group(), &observation)
            .await,
        Err(StoreError::NotFound)
    ));
    session.epoch = next;
    assert_eq!(
        store
            .reserve_whatsapp_ingress(&session, &group(), &observation)
            .await
            .unwrap(),
        first
    );
    observation.sender_id = "member@c.us";
    assert!(matches!(
        store
            .reserve_whatsapp_ingress(&session, &group(), &observation)
            .await,
        Err(StoreError::Conflict)
    ));
    observation.event_id = "event-b";
    observation.provider_message_id = "message-b";
    assert_eq!(
        store
            .reserve_whatsapp_ingress(&session, &group(), &observation)
            .await
            .unwrap()
            .sequence,
        2
    );
    observation.event_id = "event-c";
    observation.provider_message_id = "message-c";
    assert!(matches!(
        store
            .reserve_whatsapp_ingress(&session, &group(), &observation)
            .await,
        Err(StoreError::Conflict)
    ));
    assert!(matches!(
        store
            .reserve_whatsapp_ingress(
                &session,
                &BindingScope {
                    chat_kind: ChatKind::Direct,
                    ..group()
                },
                &observation
            )
            .await,
        Err(StoreError::NotFound)
    ));
    let admitted: i64 = sqlx::query_scalar("SELECT count(*) FROM messages")
        .fetch_one(&store.pool)
        .await
        .unwrap();
    assert_eq!(admitted, 0);
}

#[tokio::test]
async fn whatsapp_ingress_0142_forward_and_inverse_preserve_retained_input() {
    assert_eq!(format!("{:x}\n", Sha384::digest(FORWARD)), PIN);
    let dir = crate::capability_registry::tests::Scratch::new();
    let path = dir.db();
    let store = Store::open(&path).await.unwrap();
    let conversation = store.setup("fixture", "fixture-hash").await.unwrap();
    let (owner, _) = store.credentials("fixture").await.unwrap().unwrap();
    let admitted = store
        .admit(
            &owner,
            &conversation,
            &MessageInput {
                client_message_id: "keep".into(),
                text: "retained input".into(),
            },
        )
        .await
        .unwrap();
    let mut tx = store.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    downgrade_empty_ingress(&mut tx).await;
    tx.commit().await.unwrap();
    store.close().await;

    let store = Store::open(&path).await.unwrap();
    let payload: String = sqlx::query_scalar("SELECT text FROM messages WHERE id=?")
        .bind(admitted.receipt.message_id.to_string())
        .fetch_one(&store.pool)
        .await
        .unwrap();
    assert_eq!(payload, "retained input");
    let events: i64 = sqlx::query_scalar("SELECT count(*) FROM whatsapp_ingress_events")
        .fetch_one(&store.pool)
        .await
        .unwrap();
    assert_eq!(events, 0);
}

pub(crate) async fn downgrade_empty_ingress(conn: &mut sqlx::SqliteConnection) {
    crate::whatsapp_egress::tests::downgrade_empty_egress(conn).await;
    let guards: serde_json::Value = serde_json::from_str(include_str!(
        "../../../migrations-down/0142_whatsapp_ingress.guards.json"
    ))
    .unwrap();
    for name in guards["must_be_empty"].as_array().unwrap() {
        let used: bool = sqlx::query_scalar(&format!(
            "SELECT EXISTS(SELECT 1 FROM {})",
            name.as_str().unwrap()
        ))
        .fetch_one(&mut *conn)
        .await
        .unwrap();
        assert!(!used);
    }
    sqlx::raw_sql(DOWN).execute(&mut *conn).await.unwrap();
    let removed = sqlx::query("DELETE FROM _sqlx_migrations WHERE version=142")
        .execute(&mut *conn)
        .await
        .unwrap();
    assert_eq!(removed.rows_affected(), 1);
}
