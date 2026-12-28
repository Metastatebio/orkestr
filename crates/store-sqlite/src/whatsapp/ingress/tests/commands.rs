//! Commands captured at ingress are committed without a queue intent and
//! listed for the answerer; ordinary input keeps its queue intent.
use super::*;
use orkestr_v2_contracts::whatsapp_transport::ingress::IngressDisposition;
use orkestr_v2_contracts::whatsapp_transport::{InboundChange, Quote};

async fn setup(path: &std::path::Path) -> (Store, OwnerId, ConversationId, Session<'static>) {
    let store = Store::open(path).await.unwrap();
    let conversation = store.setup("owner-a", "fixture-hash").await.unwrap();
    let (owner, _) = store.credentials("owner-a").await.unwrap().unwrap();
    grant(&store, &owner, &conversation).await;
    store
        .set_whatsapp_intake(&owner, group().binding_id, BindingState::Enabled, false)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO whatsapp_sender_accounts(account_id,epoch,owner_kind,state)
            VALUES('account-a',0,'core','inactive');
         INSERT INTO whatsapp_egress_bindings(binding_id,owner_id,conversation_id,account_id,
                chat_id,chat_kind,generation,enabled)
            SELECT binding_id,owner_id,conversation_id,account_id,chat_id,chat_kind,grant_generation,1
              FROM whatsapp_ingress_bindings WHERE account_id='account-a'",
    )
    .execute(&store.pool).await.unwrap();
    let session = Session {
        peer_id: "peer-a",
        account_id: "account-a",
        epoch: store
            .begin_whatsapp_session("peer-a", "account-a")
            .await
            .unwrap(),
    };
    (store, owner, conversation, session)
}

async fn send(
    store: &Store,
    session: &Session<'_>,
    event: &str,
    sender: &str,
    text: &str,
    quote: Option<Quote>,
) -> IngressDisposition {
    let input = fixture_input(event, event, sender, EventKind::Message);
    let reserved = store
        .reserve_whatsapp_ingress(session, &group(), &input)
        .await
        .unwrap()
        .unwrap();
    let change = InboundChange::Message {
        skipped: vec![],
        text: text.into(),
        quote,
        attachments: vec![],
    };
    store
        .complete_whatsapp_ingress(
            session,
            &group(),
            completion(&input, reserved.sequence, change).request(),
        )
        .await
        .unwrap()
        .disposition
}

fn message(disposition: &IngressDisposition) -> orkestr_v2_contracts::MessageId {
    match disposition {
        IngressDisposition::Admitted { message_id, .. } => message_id.clone(),
        other => panic!("not admitted: {other:?}"),
    }
}

async fn queued(store: &Store, message: &orkestr_v2_contracts::MessageId) -> (bool, String) {
    let queue: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM execution_window_queue WHERE message_id=?)",
    )
    .bind(message.to_string())
    .fetch_one(&store.pool)
    .await
    .unwrap();
    let inbox: String = sqlx::query_scalar("SELECT state FROM reasoning_inbox WHERE message_id=?")
        .bind(message.to_string())
        .fetch_one(&store.pool)
        .await
        .unwrap();
    (queue, inbox)
}

#[tokio::test]
async fn captured_commands_never_reach_the_model_and_survive_restart() {
    let dir = crate::capability_registry::tests::Scratch::new();
    let path = dir.db();
    let (store, owner, conversation, session) = setup(&path).await;
    let rules = path.with_file_name("rules.md");
    std::fs::write(&rules, b"synthetic command test rules\n").unwrap();
    let manifest = serde_json::json!({
        "format": "orkestr-whatsapp-route-manifest-v1", "account_id": "account-a",
        "peer_id": "a".repeat(64), "owner_id": owner.to_string(),
        "bindings": [{"binding_id": group().binding_id, "chat_id": group().chat_id,
            "chat_kind": "group", "conversation_id": conversation.to_string(), "pending_limit": 2,
            "attachments_enabled": true, "instructions_path": rules,
            "aliases": [{"sender_id":"owner","participant_id":"owner","role":"owner","label":"Owner"}]}]
    });
    store
        .configure_whatsapp_route_rules(&serde_json::from_value(manifest).unwrap())
        .unwrap();
    let help = send(&store, &session, "help", "owner", "  /HELP \n", None).await;
    let help = message(&help);
    assert_eq!(queued(&store, &help).await, (false, "retired".into()));
    let stored: String = sqlx::query_scalar("SELECT text FROM messages WHERE id=?")
        .bind(help.to_string())
        .fetch_one(&store.pool)
        .await
        .unwrap();
    assert!(stored.starts_with("[Chat rules v"));
    assert!(stored.contains("\n\n[WhatsApp: Owner]\n\nOwner: "));
    let text = send(&store, &session, "text", "owner", "/help me", None).await;
    let text = message(&text);
    assert_eq!(queued(&store, &text).await, (true, "queued".into()));
    let caps = send(&store, &session, "caps", "member@lid", "/caps", None).await;
    let caps = message(&caps);
    assert_eq!(queued(&store, &caps).await, (false, "retired".into()));
    let quoted = send(
        &store,
        &session,
        "quoted",
        "owner",
        "/help",
        Some(Quote::Unavailable {}),
    )
    .await;
    assert!(queued(&store, &message(&quoted)).await.0);
    // `/lanes` is a command only where its capability is granted.
    let lanes = send(&store, &session, "lanes", "owner", "/lanes", None).await;
    assert!(queued(&store, &message(&lanes)).await.0);
    store.close().await;

    let store = Store::open(&path).await.unwrap();
    let commands = store
        .whatsapp_ingress_commands(&owner, group().binding_id, 0, 32)
        .await
        .unwrap();
    let listed: Vec<_> = commands
        .iter()
        .map(|c| {
            (
                c.message_id.clone(),
                c.author_role,
                c.command.kind,
                c.command.text.clone(),
                c.conversation.clone(),
            )
        })
        .collect();
    assert_eq!(
        listed,
        vec![
            (
                help.clone(),
                AuthorRole::Owner,
                CommandKind::Switch,
                "/HELP".to_owned(),
                conversation.clone()
            ),
            (
                caps.clone(),
                AuthorRole::Member,
                CommandKind::Caps,
                "/caps".to_owned(),
                conversation.clone()
            ),
        ]
    );
    assert!(store
        .whatsapp_ingress_commands(&owner, group().binding_id, commands[1].sequence, 32)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        store
            .whatsapp_command_reply(&owner, &conversation, uuid::Uuid::from_u128(1), "absent")
            .await
            .unwrap(),
        CommandReply::Pending
    );
    // Only the owner's own command carries in-process authority.
    assert_eq!(
        store
            .whatsapp_command_status(&owner, &conversation, help.0)
            .await
            .unwrap(),
        None
    );
    assert!(matches!(
        store
            .whatsapp_command_status(&owner, &conversation, caps.0)
            .await,
        Err(crate::conversation_resources::ResourceError::Unauthorized)
    ));
    assert!(matches!(
        store
            .whatsapp_command_goals(&owner, &conversation, text.0)
            .await,
        Err(crate::conversation_resources::ResourceError::Unauthorized)
    ));
}

#[test]
fn capture_follows_the_adapter_rule() {
    use super::super::command::{capture, capture_body, host_call_kind};
    use super::super::completion::content_digest_for;
    let switch = |text: &str| CapturedCommand {
        kind: CommandKind::Switch,
        text: text.into(),
    };
    assert_eq!(
        capture("[WhatsApp: G]\n\n/help", false, false),
        Some(switch("/help"))
    );
    assert_eq!(capture_body("[WhatsApp: G]\n\n/help", false, false), None);
    assert_eq!(capture_body("/help", true, false), None);
    assert_eq!(capture_body("/lanes", false, false), None);
    assert_eq!(
        capture_body("/LANES ", false, true).map(|c| c.kind),
        Some(CommandKind::Lanes)
    );
    assert_eq!(capture_body("/goals", false, false), None);
    assert_eq!(
        host_call_kind(
            "[WhatsApp: Owner]\n\n/lanes",
            "Owner",
            &content_digest_for("/lanes", &[]).unwrap()
        ),
        Some(LANES_CAPABILITY)
    );
    assert_eq!(
        host_call_kind(
            "[WhatsApp: Owner]\n\nOwner: /model",
            "Owner",
            &content_digest_for("/model", &[]).unwrap()
        ),
        Some("orkestr.whatsapp-model-switch")
    );
    assert_eq!(
        host_call_kind(
            "[WhatsApp: Owner]\n\nOther: /lanes",
            "Owner",
            &content_digest_for("/lanes", &[]).unwrap()
        ),
        None
    );
}

#[tokio::test]
async fn whatsapp_capture_distinguishes_identically_rendered_owner_commands() {
    let dir = crate::capability_registry::tests::Scratch::new();
    let path = dir.db();
    let (store, owner, _, session) = setup(&path).await;
    sqlx::query(
        "DELETE FROM whatsapp_ingress_aliases WHERE role='member';
         UPDATE whatsapp_ingress_aliases SET label='/model detail' WHERE role='owner'",
    )
    .execute(&store.pool)
    .await
    .unwrap();

    let unlabelled = "/model detail: /model history";
    let labelled = "/model history";
    let first = send(&store, &session, "first", "owner", unlabelled, None).await;
    store
        .grant_whatsapp_alias(
            &owner,
            group().binding_id,
            &AliasGrant {
                sender_id: "member@lid",
                participant_id: "member",
                role: AuthorRole::Member,
                label: "Participant",
            },
        )
        .await
        .unwrap();
    let second = send(&store, &session, "second", "owner", labelled, None).await;
    for disposition in [&first, &second] {
        let text: String = sqlx::query_scalar("SELECT text FROM messages WHERE id=?")
            .bind(message(disposition).to_string())
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(text, format!("[WhatsApp: /model detail]\n\n{unlabelled}"));
    }
    store.close().await;

    let store = Store::open(&path).await.unwrap();
    let commands = store
        .whatsapp_ingress_commands(&owner, group().binding_id, 0, 32)
        .await
        .unwrap();
    assert_eq!(
        commands
            .iter()
            .map(|command| (command.message_id.clone(), command.command.text.as_str()))
            .collect::<Vec<_>>(),
        [(message(&first), unlabelled), (message(&second), labelled)]
    );
}

#[tokio::test]
async fn a_revoked_sender_loses_access_and_the_chat_keeps_its_own() {
    let dir = crate::capability_registry::tests::Scratch::new();
    let (store, owner, conversation, session) = setup(&dir.db()).await;
    let sent = send(&store, &session, "first", "owner", "/status", None).await;
    let command = message(&sent).to_string().parse().unwrap();
    for (sender, still_owner) in [("member@c.us", true), ("owner", false)] {
        store
            .revoke_whatsapp_alias(&owner, group().binding_id, sender)
            .await
            .unwrap();
        let mut tx = store.pool.begin().await.unwrap();
        assert!(
            crate::whatsapp_ingress::command::core_owned(&mut tx, group().binding_id)
                .await
                .unwrap(),
            "{sender}"
        );
        assert_eq!(
            crate::whatsapp_ingress::command::owner_command(
                &mut tx,
                &owner,
                &conversation,
                command
            )
            .await
            .unwrap(),
            still_owner,
            "{sender}"
        );
    }
}
