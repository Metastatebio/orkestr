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

fn wire(value: &str) -> orkestr_v2_contracts::whatsapp_transport::WireId {
    value.to_owned().try_into().unwrap()
}

#[tokio::test]
async fn whatsapp_ingress_fifo_preserves_members_quotes_and_owner_edits_after_restart() {
    use orkestr_v2_contracts::whatsapp_transport::ingress::{IngressDisposition, RefusalReason};
    use orkestr_v2_contracts::whatsapp_transport::{InboundChange, Quote};
    let dir = crate::capability_registry::tests::Scratch::new();
    let path = dir.db();
    let store = Store::open(&path).await.unwrap();
    let conversation = store.setup("owner-a", "fixture-hash").await.unwrap();
    let (owner, _) = store.credentials("owner-a").await.unwrap().unwrap();
    let other_dir = crate::capability_registry::tests::Scratch::new();
    let other = Store::open(&other_dir.db()).await.unwrap();
    other.setup("owner-b", "fixture-hash").await.unwrap();
    let (other_owner, _) = other.credentials("owner-b").await.unwrap().unwrap();
    grant(&store, &owner, &conversation).await;
    assert!(matches!(
        store
            .set_whatsapp_intake(
                &other_owner,
                group().binding_id,
                BindingState::Enabled,
                false
            )
            .await,
        Err(StoreError::NotFound)
    ));
    assert!(matches!(
        store
            .grant_whatsapp_binding(&BindingGrant {
                scope: BindingScope {
                    binding_id: "ambiguous-owner",
                    ..group()
                },
                account_id: "account-a",
                owner: &other_owner,
                conversation: &conversation,
                pending_limit: 2,
                attachments_enabled: true,
                read_receipts_enabled: true,
            })
            .await,
        Err(StoreError::Conflict)
    ));
    store
        .grant_whatsapp_alias(
            &owner,
            group().binding_id,
            &AliasGrant {
                sender_id: "second-member",
                participant_id: "another-participant",
                role: AuthorRole::Member,
                label: "Second participant",
            },
        )
        .await
        .unwrap();
    let epoch = store
        .begin_whatsapp_session("peer-a", "account-a")
        .await
        .unwrap();
    let session = Session {
        account_id: "account-a",
        peer_id: "peer-a",
        epoch,
    };
    let scope = group();
    let first = fixture_input("event-first", "provider-first", "owner", EventKind::Message);
    let second = fixture_input(
        "event-second",
        "provider-second",
        "second-member",
        EventKind::Message,
    );
    for input in [&first, &second] {
        store
            .reserve_whatsapp_ingress(&session, &scope, input)
            .await
            .unwrap();
    }
    let quote = Some(Quote::Resolved {
        provider_message_id: wire("provider-first"),
    });
    let second_payload = InboundChange::Message {
        text: "Second input came back first.".into(),
        quote,
        attachments: vec![],
    };
    let first_payload = InboundChange::Message {
        text: "First input.".into(),
        quote: None,
        attachments: vec![],
    };
    for (input, sequence, payload) in [(&second, 2, second_payload), (&first, 1, first_payload)] {
        let held = store
            .complete_whatsapp_ingress(
                &session,
                &scope,
                completion(input, sequence, payload).request(),
            )
            .await
            .unwrap();
        assert!(matches!(held.disposition, IngressDisposition::Held { .. }));
    }
    store.close().await;

    let store = Store::open(&path).await.unwrap();
    assert!(store
        .drain_whatsapp_ingress(&owner, scope.binding_id)
        .await
        .unwrap()
        .is_empty());
    assert!(matches!(
        store
            .drain_whatsapp_ingress(&other_owner, scope.binding_id)
            .await,
        Err(StoreError::NotFound)
    ));
    store
        .set_whatsapp_intake(&owner, scope.binding_id, BindingState::Enabled, false)
        .await
        .unwrap();
    let results = store
        .drain_whatsapp_ingress(&owner, scope.binding_id)
        .await
        .unwrap();
    assert_eq!(
        results
            .iter()
            .map(|r| r.event_id.as_str())
            .collect::<Vec<_>>(),
        ["event-first", "event-second"]
    );
    assert!(store
        .drain_whatsapp_ingress(&owner, scope.binding_id)
        .await
        .unwrap()
        .is_empty());
    let admitted: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT a.author,e.participant_id,m.text,r.reply_to FROM whatsapp_ingress_events e
         JOIN messages m ON m.id=e.message_id JOIN message_authors a ON a.message_id=m.id
         JOIN execution_window_queue q ON q.message_id=m.id
         LEFT JOIN message_reply_to r ON r.message_id=m.id ORDER BY m.sequence",
    )
    .fetch_all(&store.pool)
    .await
    .unwrap();
    assert_eq!(admitted.len(), 2);
    assert_eq!((&admitted[0].0[..], &admitted[0].1[..]), ("owner", "owner"));
    assert_eq!(
        (&admitted[1].0[..], &admitted[1].1[..]),
        ("member", "another-participant")
    );
    assert!(admitted[1].2.contains("Second participant"));
    let quote: orkestr_v2_contracts::ReplyTo =
        serde_json::from_str(admitted[1].3.as_ref().unwrap()).unwrap();
    let IngressDisposition::Admitted {
        message_id,
        event_id,
    } = &results[0].disposition
    else {
        panic!("first input held")
    };
    assert_eq!(
        quote.message_id.as_deref(),
        Some(message_id.to_string().as_str())
    );
    assert!(!quote.unavailable);

    // Fixture-only consumed proof, with an enabled read grant and the global
    // policy disabled, as in the live P2 configuration.
    sqlx::query("UPDATE whatsapp_ingress_bindings SET read_receipts_enabled=1 WHERE binding_id=?")
        .bind(scope.binding_id)
        .execute(&store.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE reasoning_inbox SET state='consumed' WHERE event_id=?")
        .bind(event_id.to_string())
        .execute(&store.pool)
        .await
        .unwrap();
    assert!(store
        .whatsapp_read_eligible(true, scope.binding_id, "provider-first")
        .await
        .unwrap());
    assert!(!store
        .whatsapp_read_eligible(false, scope.binding_id, "provider-first")
        .await
        .unwrap());

    let forbidden = fixture_input(
        "event-forbidden",
        "provider-forbidden",
        "member@lid",
        EventKind::Message,
    );
    store
        .reserve_whatsapp_ingress(&session, &scope, &forbidden)
        .await
        .unwrap();
    let refused = store
        .complete_whatsapp_ingress(
            &session,
            &scope,
            completion(
                &forbidden,
                3,
                InboundChange::Message {
                    text: "Invite someone to the group.".into(),
                    attachments: vec![],
                    quote: None,
                },
            )
            .request(),
        )
        .await
        .unwrap();
    assert_eq!(
        refused.disposition,
        IngressDisposition::Refused {
            reason: RefusalReason::MemberAccessChange
        }
    );

    let edit = fixture_input("event-edit", "provider-first", "owner", EventKind::Edit);
    let delete = fixture_input("event-delete", "provider-first", "owner", EventKind::Delete);
    for (input, sequence, change) in [
        (
            edit,
            4,
            InboundChange::Edit {
                text: "Correction.".into(),
                attachments: vec![],
            },
        ),
        (delete, 5, InboundChange::Delete {}),
    ] {
        store
            .reserve_whatsapp_ingress(&session, &scope, &input)
            .await
            .unwrap();
        let receipt = store
            .complete_whatsapp_ingress(
                &session,
                &scope,
                completion(&input, sequence, change).request(),
            )
            .await
            .unwrap();
        assert!(
            matches!(receipt.disposition, IngressDisposition::Revised { .. }),
            "{receipt:?}"
        );
    }
    let history = store
        .message_revision_history(&owner, &conversation, message_id)
        .await
        .unwrap();
    assert_eq!(history.revisions.len(), 2);
    store.close().await;
    other.close().await;
}

fn fixture_input(
    event_id: &'static str,
    provider_message_id: &'static str,
    sender_id: &'static str,
    kind: EventKind,
) -> Observation<'static> {
    Observation {
        event_id,
        provider_message_id,
        sender_id,
        kind,
        from_me: false,
        expects_media: false,
        observed_at_ms: 20,
    }
}

struct FixtureCompletion {
    event_id: orkestr_v2_contracts::whatsapp_transport::WireId,
    provider_message_id: orkestr_v2_contracts::whatsapp_transport::WireId,
    sender_id: orkestr_v2_contracts::whatsapp_transport::WireId,
    sequence: u64,
    change: orkestr_v2_contracts::whatsapp_transport::InboundChange,
}

impl FixtureCompletion {
    fn request(&self) -> Completion<'_> {
        Completion {
            event_id: &self.event_id,
            provider_message_id: &self.provider_message_id,
            sender_id: &self.sender_id,
            sequence: self.sequence,
            from_me: false,
            change: self.change.clone(),
        }
    }
}

fn completion(
    input: &Observation<'_>,
    sequence: u64,
    change: orkestr_v2_contracts::whatsapp_transport::InboundChange,
) -> FixtureCompletion {
    FixtureCompletion {
        event_id: wire(input.event_id),
        provider_message_id: wire(input.provider_message_id),
        sender_id: wire(input.sender_id),
        sequence,
        change,
    }
}
