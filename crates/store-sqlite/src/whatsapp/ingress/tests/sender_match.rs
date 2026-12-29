//! A private sender ID joins the listed participant that holds its number.
use super::*;

const PHONE: &str = "10000000001@c.us";
const PRIVATE: &str = "20000000000001@lid";

async fn alias(store: &Store, owner: &OwnerId, sender: &str, participant: &str, role: AuthorRole) {
    store
        .grant_whatsapp_alias(
            owner,
            group().binding_id,
            &AliasGrant {
                sender_id: sender,
                participant_id: participant,
                role,
                label: if role == AuthorRole::Owner {
                    "Owner"
                } else {
                    "Second"
                },
            },
        )
        .await
        .unwrap();
}

async fn session(store: &Store) -> Session<'static> {
    Session {
        peer_id: "peer-a",
        account_id: "account-a",
        epoch: store
            .begin_whatsapp_session("peer-a", "account-a")
            .await
            .unwrap(),
    }
}

async fn row(store: &Store, sender: &str) -> Option<(String, String, String, bool)> {
    sqlx::query_as(
        "SELECT participant_id,role,label,active FROM whatsapp_ingress_aliases
         WHERE binding_id=? AND sender_id=?",
    )
    .bind(group().binding_id)
    .bind(sender)
    .fetch_optional(&store.pool)
    .await
    .unwrap()
}

fn observation(event: &'static str, sender: &'static str) -> Observation<'static> {
    Observation {
        event_id: event,
        provider_message_id: event,
        sender_id: sender,
        from_me: false,
        expects_media: false,
        placeholder: false,
        kind: EventKind::Message,
        observed_at_ms: 1,
        replay_only: false,
    }
}

async fn enrolled(path: &std::path::Path) -> (Store, OwnerId) {
    let store = Store::open(path).await.unwrap();
    let conversation = store.setup("owner-a", "fixture-hash").await.unwrap();
    let (owner, _) = store.credentials("owner-a").await.unwrap().unwrap();
    grant(&store, &owner, &conversation).await;
    store
        .set_whatsapp_intake(&owner, group().binding_id, BindingState::Enabled, false)
        .await
        .unwrap();
    alias(&store, &owner, PHONE, "second", AuthorRole::Member).await;
    (store, owner)
}

#[tokio::test]
async fn a_private_id_joins_the_member_with_its_number_and_survives_a_restart() {
    let scratch = crate::capability_registry::tests::Scratch::new();
    let path = scratch.db();
    let (store, _) = enrolled(&path).await;
    let first = session(&store).await;
    let input = observation("event-1", PRIVATE);
    assert!(matches!(
        store
            .reserve_whatsapp_ingress(&first, &group(), &input)
            .await,
        Err(StoreError::NotFound)
    ));
    // Neither an unknown number nor a missing one lists anybody.
    for phone in [None, Some("10000000009@c.us"), Some(PRIVATE)] {
        assert!(!store
            .match_whatsapp_sender(&first, &group(), PRIVATE, phone)
            .await
            .unwrap());
    }
    assert_eq!(row(&store, PRIVATE).await, None);
    for _ in 0..2 {
        assert!(store
            .match_whatsapp_sender(&first, &group(), PRIVATE, Some(PHONE))
            .await
            .unwrap());
    }
    assert_eq!(
        row(&store, PRIVATE).await,
        Some(("second".into(), "member".into(), "Second".into(), true))
    );
    store.pool.close().await;
    drop(store);

    // Core restarts between the match and the message.
    let store = Store::open(&path).await.unwrap();
    let second = session(&store).await;
    for _ in 0..2 {
        let taken = store
            .reserve_whatsapp_ingress(&second, &group(), &input)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(taken.sequence, 1);
    }
    // The fenced session matches nobody.
    assert!(matches!(
        store
            .match_whatsapp_sender(&first, &group(), "20000000000002@lid", Some(PHONE))
            .await,
        Err(StoreError::NotFound)
    ));
}

#[tokio::test]
async fn a_match_adds_no_participant_and_restores_no_revoked_sender() {
    let scratch = crate::capability_registry::tests::Scratch::new();
    let (store, owner) = enrolled(&scratch.db()).await;
    let session = session(&store).await;
    // A revoked private ID stays revoked.
    alias(&store, &owner, PRIVATE, "second", AuthorRole::Member).await;
    store
        .revoke_whatsapp_alias(&owner, group().binding_id, PRIVATE)
        .await
        .unwrap();
    assert!(!store
        .match_whatsapp_sender(&session, &group(), PRIVATE, Some(PHONE))
        .await
        .unwrap());
    assert!(!row(&store, PRIVATE).await.unwrap().3);
    // A revoked number vouches for nobody.
    store
        .revoke_whatsapp_alias(&owner, group().binding_id, PHONE)
        .await
        .unwrap();
    assert!(!store
        .match_whatsapp_sender(&session, &group(), "20000000000002@lid", Some(PHONE))
        .await
        .unwrap());
    // Only a private ID is added, and never for another chat.
    alias(
        &store,
        &owner,
        "10000000002@c.us",
        "owner",
        AuthorRole::Owner,
    )
    .await;
    assert!(!store
        .match_whatsapp_sender(
            &session,
            &group(),
            "10000000003@c.us",
            Some("10000000002@c.us")
        )
        .await
        .unwrap());
    let other = BindingScope {
        chat_id: "3000@g.us",
        ..group()
    };
    assert!(!store
        .match_whatsapp_sender(
            &session,
            &other,
            "20000000000003@lid",
            Some("10000000002@c.us")
        )
        .await
        .unwrap());
    // The owner's own number keeps the owner's role.
    assert!(store
        .match_whatsapp_sender(
            &session,
            &group(),
            "20000000000003@lid",
            Some("10000000002@c.us")
        )
        .await
        .unwrap());
    assert_eq!(
        row(&store, "20000000000003@lid").await,
        Some(("owner".into(), "owner".into(), "Owner".into(), true))
    );
}
