use super::observation_tests::{consumed, input};
use super::tests::setup;
use super::*;
use orkestr_v2_contracts::{ConversationId, ExecutionAcceptanceRequest, InputAuthor};
use std::time::Duration;

#[tokio::test]
async fn accepted_history_is_scoped_removable_and_survives_reopen() {
    let f = setup().await;
    assert!(f
        .store
        .accepted_results_authenticated(&f.token, &f.conversation, 0, 20)
        .await
        .unwrap()
        .results
        .is_empty());
    let p = consumed(&f).await;
    for (sequence, event) in [
        (1, ProviderEvent::Started),
        (2, ProviderEvent::Progress("earlier output".into())),
        (3, ProviderEvent::Progress("exact accepted output".into())),
    ] {
        f.handle
            .append_provider_event(&f.owner, &p, &input(&p, sequence, event))
            .await
            .unwrap();
    }
    let done = f
        .handle
        .append_provider_event(
            &f.owner,
            &p,
            &input(&p, 4, ProviderEvent::CompletedProposal { synthetic: false }),
        )
        .await
        .unwrap();
    use crate::mcp_oauth::{
        agent_id_for_client, grant_id_for_agent, CommentError, CommentRequest, FilePermission,
        Grant, Permission, GRANT_TTL_MS,
    };
    let owner = f.owner.to_string();
    let conversation = f.conversation.to_string();
    sqlx::query(
        "INSERT INTO conversation_lineage
         (owner_id,conversation_id,source_instance,source_thread_id,recorded_at_ms)
         VALUES (?,?,'fixture-instance','fixture-thread',1)",
    )
    .bind(&owner)
    .bind(&conversation)
    .execute(&f.store.pool)
    .await
    .unwrap();
    let now = 1_797_638_400_000;
    let client = "mcp_fixture";
    let resource = "https://example.test/mcp";
    let agent = agent_id_for_client(client);
    let grant = Grant {
        grant_id: grant_id_for_agent(&agent),
        owner_id: owner,
        agent_id: agent,
        client_id: client.into(),
        client_name: "Fixture assistant".into(),
        observe: Permission::All,
        reply: Permission::All,
        message: Permission::All,
        files: FilePermission::None,
        whatsapp_read: vec![],
        created_at_ms: now,
        expires_at_ms: now + GRANT_TTL_MS,
    };
    f.store.mcp_upsert_grant(&grant).await.unwrap();
    let tokens = f
        .store
        .mcp_issue_tokens(
            client,
            &grant.grant_id,
            resource,
            &["threads:comment".into()],
            now,
        )
        .await
        .unwrap();
    let cause = done.event_id.to_string();
    let comment = |request_id| {
        f.store.mcp_bridge_comment(
            &tokens.access_token,
            resource,
            CommentRequest {
                thread_id: "fixture-thread",
                request_id,
                text: "Synthetic comment",
                caused_by_message_id: Some(&cause),
            },
            now + 1,
        )
    };
    assert!(matches!(
        comment("before-accept").await,
        Err(CommentError::CauseInvalid)
    ));
    let revision = f
        .store
        .execution_status(&f.owner, &f.conversation)
        .await
        .unwrap()
        .unwrap()
        .revision;
    let receipt = f
        .store
        .accept_execution_authenticated(
            &f.token,
            &f.conversation,
            &ExecutionAcceptanceRequest {
                run_id: p.run.run_id.clone(),
                completion_event_id: done.event_id.clone(),
                expected_revision: revision,
                request_key: "history-accept".into(),
            },
        )
        .await
        .unwrap();
    assert!(!comment("after-accept").await.unwrap().duplicate);
    assert!(comment("after-accept").await.unwrap().duplicate);
    let reopened = Store::open(&f.root.join("core.sqlite3")).await.unwrap();
    let page = reopened
        .accepted_results_authenticated(&f.token, &f.conversation, 0, 1)
        .await
        .unwrap();
    assert!(page.is_valid());
    assert_eq!(page.results.len(), 1);
    assert!(page.next_after_sequence.is_none());
    let row = &page.results[0];
    assert_eq!(row.run_id, p.run.run_id);
    assert_eq!(row.completion_event_id, done.event_id);
    assert_eq!(row.acceptance_event_id, receipt.acceptance_event_id);
    let payload = row.payload_id.as_ref().unwrap();
    assert_eq!(
        super::accepted_quote(
            &mut reopened.pool.acquire().await.unwrap(),
            &f.owner,
            &f.conversation,
            &done.event_id.to_string(),
        )
        .await
        .unwrap(),
        Some(Some("exact accepted output".into()))
    );
    assert_eq!(
        reopened
            .provider_payload(&f.owner, &f.conversation, payload)
            .await
            .unwrap()
            .text
            .as_deref(),
        Some("exact accepted output")
    );
    assert!(reopened
        .accepted_results_authenticated(&f.token, &f.conversation, row.acceptance_sequence, 1)
        .await
        .unwrap()
        .results
        .is_empty());
    assert!(reopened
        .accepted_results_authenticated(&f.token, &ConversationId(Uuid::new_v4()), 0, 1)
        .await
        .is_err());
    assert!(reopened
        .accepted_results_authenticated(&f.token, &f.conversation, -1, 1)
        .await
        .is_err());
    assert!(reopened
        .accepted_results_authenticated(&f.token, &f.conversation, 0, 51)
        .await
        .is_err());
    let reply = reopened
        .admit_message_request(
            &f.token,
            &f.owner,
            &f.conversation,
            serde_json::from_value(serde_json::json!({
                "client_message_id": "quote-accepted-output",
                "text": "My follow-up",
                "author": InputAuthor::Owner,
                "reply_to": {"message_id": done.event_id, "text": "Untrusted preview"}
            }))
            .unwrap(),
            None,
        )
        .await
        .unwrap();
    assert_reply_dispatch(&f, &reply.receipt, &done.event_id).await;
    reopened
        .remove_provider_payload(&f.owner, &f.conversation, payload)
        .await
        .unwrap();
    assert!(matches!(
        comment("after-removal").await,
        Err(CommentError::CauseInvalid)
    ));
    let removed = reopened
        .accepted_results_authenticated(&f.token, &f.conversation, 0, 1)
        .await
        .unwrap();
    assert_eq!(removed.results[0].payload_id, row.payload_id);
    assert!(removed.results[0].payload_removed);
    assert_eq!(
        super::accepted_quote(
            &mut reopened.pool.acquire().await.unwrap(),
            &f.owner,
            &f.conversation,
            &done.event_id.to_string(),
        )
        .await
        .unwrap(),
        Some(None)
    );
    assert!(reopened
        .provider_payload(&f.owner, &f.conversation, payload)
        .await
        .unwrap()
        .text
        .is_none());
    reopened.revoke_session(&f.token).await.unwrap();
    assert!(matches!(
        reopened
            .accepted_results_authenticated(&f.token, &f.conversation, 0, 1)
            .await,
        Err(RuntimeStoreError::Unauthorized)
    ));
}

async fn assert_reply_dispatch(
    f: &super::tests::Case,
    receipt: &orkestr_v2_contracts::Receipt,
    target: &orkestr_v2_contracts::EventId,
) {
    let binding = f
        .handle
        .ensure_role_bindings(&f.owner, &f.conversation)
        .await
        .unwrap()
        .deep;
    let claim = f
        .handle
        .claim_next(
            &f.owner,
            &f.conversation,
            &binding.session_id,
            Duration::from_secs(60),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.message_id, receipt.message_id);
    let run = f
        .handle
        .admit_run(&claim, &binding.session_id, binding.generation, "reply-run")
        .await
        .unwrap();
    let DispatchClaimResult::Reserved(reservation) = f
        .handle
        .claim_provider_dispatch(&run, "reply-reserve")
        .await
        .unwrap()
    else {
        panic!("reply should reserve a dispatch")
    };
    let ExecutionConsumption::Dispatch(dispatch) =
        f.handle.consume_execution(&reservation).await.unwrap()
    else {
        panic!("reply should reach the agent")
    };
    assert!(dispatch.text().ends_with(&format!(
        "[Replying to Orkestr message: \"exact accepted output\"] [quoted message id: {target}]\n\nMy follow-up"
    )));
}

#[tokio::test]
async fn accepted_without_progress_has_no_invented_payload() {
    let f = setup().await;
    let (_, request) = super::acceptance_tests::proposal(&f).await;
    f.store
        .accept_execution_authenticated(&f.token, &f.conversation, &request)
        .await
        .unwrap();
    let row = f
        .store
        .accepted_results_authenticated(&f.token, &f.conversation, 0, 20)
        .await
        .unwrap()
        .results
        .remove(0);
    assert!(row.payload_id.is_none());
    assert!(!row.payload_removed);
}
