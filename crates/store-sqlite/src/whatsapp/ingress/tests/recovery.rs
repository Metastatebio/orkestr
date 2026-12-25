//! WhatsApp attempt lineage through Core admissions and retry links.

use super::*;
use orkestr_v2_contracts::{
    whatsapp_transport::{ingress::IngressDisposition, InboundChange},
    InputAuthor, MessageRequest, OwnerInputRetirementRequest,
};

#[tokio::test]
async fn retry_links_and_incomplete_readmission_are_visible_after_reopen() {
    let dir = crate::capability_registry::tests::Scratch::new();
    let path = dir.db();
    let store = Store::open(&path).await.unwrap();
    let conversation = store.setup("fixture", "fixture-hash").await.unwrap();
    let (owner, _) = store.credentials("fixture").await.unwrap().unwrap();
    let credential = "ab".repeat(32);
    store.save_session(&credential, &owner).await.unwrap();
    grant(&store, &owner, &conversation).await;
    store
        .set_whatsapp_intake(&owner, group().binding_id, BindingState::Enabled, false)
        .await
        .unwrap();
    let session = Session {
        account_id: "account-a",
        peer_id: "peer-a",
        epoch: store
            .begin_whatsapp_session("peer-a", "account-a")
            .await
            .unwrap(),
    };
    let scope = group();
    let observation = fixture_input("root-event", "root-message", "owner", EventKind::Message);
    let reserved = store
        .reserve_whatsapp_ingress(&session, &scope, &observation)
        .await
        .unwrap()
        .unwrap();
    let disposition = store
        .complete_whatsapp_ingress(
            &session,
            &scope,
            completion(
                &observation,
                reserved.sequence,
                InboundChange::Message {
                    skipped: vec![],
                    text: "Synthetic original".into(),
                    quote: None,
                    attachments: vec![],
                },
            )
            .request(),
        )
        .await
        .unwrap()
        .disposition;
    let IngressDisposition::Admitted {
        message_id: root,
        event_id,
    } = disposition
    else {
        panic!("unexpected ingress disposition {disposition:?}");
    };
    let original = root.to_string();
    let owner_text = owner.to_string();
    let conversation_text = conversation.to_string();
    let context = (&*owner_text, &*conversation_text);
    let evidence = store
        .whatsapp_recovery_evidence(&credential, context, scope.binding_id, &original)
        .await
        .unwrap();
    assert_eq!(evidence.attempts.len(), 1);
    let arrived_ms = evidence.attempts[0].admitted_ms;
    assert!(arrived_ms > i64::try_from(observation.observed_at_ms).unwrap());
    let queue_key: String =
        sqlx::query_scalar("SELECT request_key FROM execution_window_queue WHERE event_id=?")
            .bind(event_id.to_string())
            .fetch_one(&store.pool)
            .await
            .unwrap();
    store
        .withdraw_queued_execution_window_authenticated(
            &credential,
            &conversation,
            &queue_key,
            orkestr_v2_contracts::QueuedWindowWithdrawal::AdmissionRefused,
        )
        .await
        .unwrap();

    let mut previous = root;
    for index in 0..2 {
        store
            .retire_owner_input_for_browser(
                &credential,
                &conversation,
                &previous,
                &OwnerInputRetirementRequest {
                    request_key: format!("adapter-readmit:{previous}"),
                    reason: "adapter_readmit".into(),
                },
            )
            .await
            .unwrap();
        let request = MessageRequest {
            client_message_id: format!("{READMIT_REQUEST_PREFIX}{original}:{previous}"),
            text: "Synthetic retry".into(),
            reply_to: None,
            expected_provider_generation: None,
            continuation_source_run_id: None,
            author: Some(InputAuthor::Owner),
            owner_input_source: None,
            retry_of: Some(previous.clone()),
            local_origin: None,
            whatsapp_ledger_reply: None,
        };
        let next = store
            .admit_message_request(&credential, &owner, &conversation, request, None)
            .await
            .unwrap()
            .receipt
            .message_id;
        if index == 0 {
            assert!(store
                .link_message_retry(&owner, &conversation, &next, &previous)
                .await
                .unwrap());
        }
        previous = next;
    }
    store.close().await;

    let store = Store::open(&path).await.unwrap();
    let found = store
        .whatsapp_recovery_evidence(&credential, context, scope.binding_id, &original)
        .await
        .unwrap();
    assert_eq!(found.attempts.len(), 3);
    assert_eq!(found.attempts[0].admitted_ms, arrived_ms);
    assert_eq!(
        found.attempts[1].retry_of.as_deref(),
        Some(original.as_str())
    );
    assert_eq!(
        found.attempts[2].retry_of.as_deref(),
        Some(found.attempts[1].message_id.as_str())
    );
    assert_eq!(found.attempts[2].message_id, previous.to_string());
    assert!(found.attempts[2].queue_state.is_none());
    assert!(store
        .whatsapp_recovery_evidence(&credential, context, "another-binding", &original)
        .await
        .is_err());
    store.close().await;
}
