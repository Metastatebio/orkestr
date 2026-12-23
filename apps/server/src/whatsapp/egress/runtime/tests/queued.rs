//! A WhatsApp message that waits while the chat works on another task.
use super::*;
use orkestr_v2_application::runtime::{
    DispatchClaimResult, NativeSessionConfirmation, ProductionSupervisorConfig, ProductionTakeover,
    ProviderEvent, ProviderEventInput, ProviderKind, RuntimeStore,
};
use orkestr_v2_contracts::whatsapp_transport::ingress::IngressDisposition;
use orkestr_v2_contracts::whatsapp_transport::{InboundChange, WireId};
use orkestr_v2_contracts::{MessageInput, OwnerId};
use orkestr_v2_store_sqlite::whatsapp_ingress::{
    BindingScope, ChatKind, Completion, EventKind, Observation, Session,
};

/// Through the real producer, with the debug footer switched on: the task was
/// started by no WhatsApp message, and the waiting line is one line.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_behind_a_live_lease_gets_one_line_without_a_footer() {
    let h = Harness::with_manifest_policy(true).await;
    let route = h.start().await;
    wait_authority(&route).await;
    let (_, owner, conversation) = h
        .store
        .whatsapp_egress_route_scope(BINDING)
        .await
        .unwrap()
        .expect("egress binding");
    let owner = OwnerId(owner.parse().unwrap());
    let conversation = ConversationId(conversation.parse().unwrap());
    let leases = || async {
        let work = h.store.whatsapp_egress_work(ACCOUNT).await.unwrap();
        work[0].runs
    };
    assert!(!leases().await.alive);
    let task = MessageInput {
        client_message_id: "release-continuation".into(),
        text: "Continue the task.".into(),
    };
    h.store
        .admit_with_reply_to(&owner, &conversation, &task, None)
        .await
        .unwrap();
    let deep_store = h
        .store
        .authorize_supervisor(
            &h.token,
            ProductionSupervisorConfig {
                provider: ProviderKind::Codex,
                namespace: "fixture-cut-deep".into(),
                supervisor_key: "fixture-cut-supervisor".into(),
                takeover: ProductionTakeover::First,
            },
        )
        .await
        .unwrap();
    let deep = deep_store
        .ensure_role_bindings(&owner, &conversation)
        .await
        .unwrap()
        .deep;
    let deep = deep_store
        .confirm_native_session(NativeSessionConfirmation {
            session_id: deep.session_id,
            expected_generation: deep.generation,
            native_session_id: "synthetic-cut-deep".into(),
            protocol_version: "codex-rpc-1".into(),
            source_event_key: "ready:cut".into(),
        })
        .await
        .unwrap();
    let claim = deep_store
        .claim_next(
            &owner,
            &conversation,
            &deep.session_id,
            Duration::from_secs(60),
        )
        .await
        .unwrap()
        .expect("the task is claimable");
    let run = deep_store
        .admit_run(&claim, &deep.session_id, deep.generation, "run:cut")
        .await
        .unwrap();
    let DispatchClaimResult::Reserved(dispatch) = deep_store
        .claim_provider_dispatch(&run, "reserve:cut")
        .await
        .unwrap()
    else {
        panic!("fresh dispatch");
    };
    deep_store.consume_execution(&dispatch).await.unwrap();
    let provider = &run.provider;
    deep_store
        .append_provider_event(
            &owner,
            provider,
            &ProviderEventInput {
                run_id: provider.run.run_id.clone(),
                session_id: provider.run.session_id.clone(),
                lease_generation: provider.run.lease_generation,
                dispatch_fence: provider.run.dispatch_fence,
                sequence: 1,
                event: ProviderEvent::Started,
            },
        )
        .await
        .unwrap();
    assert!(leases().await.alive);

    let peer = h.pki.fingerprint("leaf");
    let epoch = h
        .store
        .begin_whatsapp_session(&peer, ACCOUNT)
        .await
        .unwrap();
    let session = Session {
        peer_id: &peer,
        account_id: ACCOUNT,
        epoch,
    };
    let binding = BindingScope {
        binding_id: BINDING,
        chat_id: CHAT,
        chat_kind: ChatKind::Group,
    };
    let reserved = h
        .store
        .reserve_whatsapp_ingress(
            &session,
            &binding,
            &Observation {
                event_id: "cut-event-1",
                provider_message_id: "cut-event-1",
                sender_id: "owner@c.us",
                from_me: false,
                expects_media: false,
                kind: EventKind::Message,
                observed_at_ms: 1,
                replay_only: false,
            },
        )
        .await
        .unwrap()
        .expect("capacity");
    let wire = |value: &str| WireId::try_from(value.to_owned()).unwrap();
    let (event, sender) = (wire("cut-event-1"), wire("owner@c.us"));
    let admitted = h
        .store
        .complete_whatsapp_ingress(
            &session,
            &binding,
            Completion {
                event_id: &event,
                provider_message_id: &event,
                sender_id: &sender,
                from_me: false,
                sequence: reserved.sequence,
                change: InboundChange::Message {
                    text: "What is the answer?".into(),
                    attachments: vec![],
                    quote: None,
                },
            },
        )
        .await
        .unwrap()
        .disposition;
    assert!(matches!(admitted, IngressDisposition::Admitted { .. }));
    let (effect, text) = wait_send_text(&h, "Still working on the previous task").await;
    assert!(
        effect.starts_with("whatsapp-egress:heartbeat_waiting:"),
        "{effect}"
    );
    assert_eq!(
        text,
        "fixture: \u{1f9e0} Still working on the previous task. Your message comes right after it."
    );

    // An expired lease is no proof of work, whatever the run's state says.
    sqlx::query("UPDATE production_runs SET lease_deadline_ms=1")
        .execute(&mut h.db().await)
        .await
        .unwrap();
    let ended = leases().await;
    assert!(!ended.alive);
    assert_eq!(ended.last_deadline_ms, Some(1));
    route.shutdown().await;
}
