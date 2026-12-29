//! Actual consumption first; lookup never promotes summary or author to intent.
use super::*;
use orkestr_v2_contracts::{ConversationId, InputAuthor, RootIntakeQuery};

async fn intake_fixture() -> (
    Case,
    Store,
    String,
    ManagedOperationParent,
    ManagedCallerEvidence,
) {
    let (mut f, bound, token, parent, source) = fixture().await;
    // Binding a window intentionally revoked its bootstrap token. Lookup uses
    // a separate current reviewer session, never the retired bootstrap credential.
    f.token = "browser:synthetic-intake-reviewer".into();
    f.store.save_session(&f.token, &f.owner).await.unwrap();
    (f, bound, token, parent, source)
}

#[tokio::test]
async fn root_intake_resolves_exact_consumed_operation_and_preserves_original_text() {
    let (f, bound, token, parent, source) = intake_fixture().await;
    let id = Uuid::new_v4();
    let ManagedOperationConsumption::Operation(operation) = bound
        .consume_managed_operation(&token, &parent, id, &source, &request())
        .await
        .unwrap()
    else {
        panic!()
    };
    let query = RootIntakeQuery { operation_id: id };
    let before = fixtures::snapshot(&f.store).await;
    let proof = f
        .store
        .root_intake(&f.token, &f.owner, &f.conversation, &query)
        .await
        .unwrap();
    assert_eq!(proof.operation_id, id);
    assert_eq!(proof.source_run_id, parent.parent.run.run_id);
    assert_eq!(proof.source_session_id, parent.parent.run.session_id);
    assert_eq!(proof.operation_state, "delivery_unknown");
    assert_eq!(proof.agent_request.summary, "Agent-requested summary");
    assert_eq!(proof.consumed_inputs.len(), 1);
    let input = &proof.consumed_inputs[0];
    assert_eq!(input.original_text, "Synthetic owner input");
    assert_eq!(
        input.original_text_sha256,
        crate::digest(&input.original_text)
    );
    assert!(
        input.authentication_kind.is_none(),
        "legacy is never backfilled as owner authentication"
    );
    assert_eq!(fixtures::snapshot(&f.store).await, before);
    bound
        .complete_managed_operation(&token, operation, ManagedOperationOutcome::Submitted)
        .await
        .unwrap();
    assert_eq!(
        f.store
            .root_intake(&f.token, &f.owner, &f.conversation, &query)
            .await
            .unwrap()
            .operation_state,
        "submitted"
    );
    for (credential, conversation, operation_id) in [
        ("revoked", f.conversation.clone(), id),
        (f.token.as_str(), ConversationId(Uuid::new_v4()), id),
        (f.token.as_str(), f.conversation.clone(), Uuid::new_v4()),
    ] {
        assert!(f
            .store
            .root_intake(
                credential,
                &f.owner,
                &conversation,
                &RootIntakeQuery { operation_id }
            )
            .await
            .is_err());
    }
    f.store.close().await;
    std::fs::remove_dir_all(f.root).unwrap();
}

#[tokio::test]
async fn root_intake_projects_each_group_member_with_its_own_actual_authentication() {
    let (f, bound, token, parent, source) = intake_fixture().await;
    let id = Uuid::new_v4();
    bound
        .consume_managed_operation(&token, &parent, id, &source, &request())
        .await
        .unwrap();
    f.store
        .save_session("browser:synthetic-intake", &f.owner)
        .await
        .unwrap();
    let second = f
        .store
        .admit_authenticated_attributed(
            "browser:synthetic-intake",
            &f.owner,
            &f.conversation,
            &MessageInput {
                client_message_id: "group-correction".into(),
                text: "Synthetic correction: read only".into(),
            },
            None,
            None,
            None,
            Some(InputAuthor::Owner),
            None,
        )
        .await
        .unwrap();
    // A controlled projection fixture for the grouping already qualified by
    // deep_groups tests. No lookup command is allowed to form such a group.
    sqlx::query("UPDATE reasoning_inbox SET state='consumed',admitted_run_id=? WHERE message_id=?")
        .bind(parent.parent.run.run_id.to_string())
        .bind(second.receipt.message_id.to_string())
        .execute(&f.store.pool)
        .await
        .unwrap();
    let proof = f
        .store
        .root_intake(
            &f.token,
            &f.owner,
            &f.conversation,
            &RootIntakeQuery { operation_id: id },
        )
        .await
        .unwrap();
    assert_eq!(proof.consumed_inputs.len(), 2);
    assert!(proof.consumed_inputs[0].authentication_kind.is_none());
    assert_eq!(
        proof.consumed_inputs[1].authentication_kind.as_deref(),
        Some("browser")
    );
    assert_eq!(proof.consumed_inputs[1].author, Some(InputAuthor::Owner));
    assert_eq!(
        proof.consumed_inputs[1].message_id,
        second.receipt.message_id
    );
    assert_eq!(
        proof.consumed_inputs[1].original_text,
        "Synthetic correction: read only"
    );
    assert_ne!(
        proof.agent_request.summary,
        proof.consumed_inputs[1].original_text
    );
    for index in 2..13 {
        let input = f
            .store
            .admit_attributed(
                &f.owner,
                &f.conversation,
                &MessageInput {
                    client_message_id: format!("synthetic-group-{index}"),
                    text: format!("Synthetic group member {index}"),
                },
                None,
                None,
                None,
                Some(InputAuthor::Owner),
            )
            .await
            .unwrap();
        sqlx::query(
            "UPDATE reasoning_inbox SET state='consumed',admitted_run_id=? WHERE message_id=?",
        )
        .bind(parent.parent.run.run_id.to_string())
        .bind(input.receipt.message_id.to_string())
        .execute(&f.store.pool)
        .await
        .unwrap();
    }
    assert!(matches!(
        f.store
            .root_intake(
                &f.token,
                &f.owner,
                &f.conversation,
                &RootIntakeQuery { operation_id: id }
            )
            .await,
        Err(crate::StoreError::Conflict)
    ));
    // The same refusal is the answer of a new call, before anything is stored.
    let operations = "SELECT group_concat(id||state) FROM managed_operations";
    let stored: String = sqlx::query_scalar(operations)
        .fetch_one(&f.store.pool)
        .await
        .unwrap();
    let before = fixtures::snapshot(&f.store).await;
    let refused = Uuid::new_v4();
    assert!(matches!(
        bound
            .consume_managed_operation(&token, &parent, refused, &source, &request())
            .await
            .unwrap(),
        ManagedOperationConsumption::Refused("managed_submit_inputs_unproven")
    ));
    assert_eq!(fixtures::snapshot(&f.store).await, before);
    let after: String = sqlx::query_scalar(operations)
        .fetch_one(&f.store.pool)
        .await
        .unwrap();
    assert_eq!(after, stored);
    f.store.close().await;
    std::fs::remove_dir_all(f.root).unwrap();
}

#[tokio::test]
async fn root_intake_rejects_changed_captured_evidence_without_any_write() {
    let (f, bound, token, parent, source) = intake_fixture().await;
    let id = Uuid::new_v4();
    bound
        .consume_managed_operation(&token, &parent, id, &source, &request())
        .await
        .unwrap();
    sqlx::query("UPDATE managed_operations SET request_json=json_set(request_json,'$.evidence.request.arguments.summary','forged owner instruction') WHERE id=?")
        .bind(id.to_string()).execute(&f.store.pool).await.unwrap();
    let before = fixtures::snapshot(&f.store).await;
    assert!(f
        .store
        .root_intake(
            &f.token,
            &f.owner,
            &f.conversation,
            &RootIntakeQuery { operation_id: id }
        )
        .await
        .is_err());
    assert_eq!(fixtures::snapshot(&f.store).await, before);
    f.store.close().await;
    std::fs::remove_dir_all(f.root).unwrap();
}

/// 2026-12-26: a turn that took up 29 inputs, host results of its predecessor,
/// could not use the host tool. Core refused the proof of each request, after
/// the call had been answered. The owner's ledger answer to the same turn has a
/// source fence like the results, and must stay in the proof.
#[tokio::test]
async fn a_turn_with_29_inputs_can_use_the_host_tool() {
    const RESULTS: usize = 28;
    let (f, bound, token, parent, source) = intake_fixture().await;
    // The first turn files the requests.
    let mut operations = Vec::new();
    for _ in 0..RESULTS {
        let id = Uuid::new_v4();
        assert!(matches!(
            bound
                .consume_managed_operation(&token, &parent, id, &source, &request())
                .await
                .unwrap(),
            ManagedOperationConsumption::Operation(_)
        ));
        operations.push(id);
    }
    // The broker hands their results back, and the owner answers in the ledger.
    let broker = "browser:synthetic-root-source";
    f.store.save_session(broker, &f.owner).await.unwrap();
    sqlx::query("INSERT INTO service_credentials(id,owner_id,label,token_hash,expires_at) VALUES('root-source',?,'orkestr-service/root-source/synthetic',?,unixepoch()+600)")
        .bind(f.owner.to_string())
        .bind(crate::digest("synthetic-root-source-secret"))
        .execute(&f.store.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE auth_sessions SET kind='service_browser',service_credential_id='root-source' WHERE token_hash=?")
        .bind(crate::digest(broker))
        .execute(&f.store.pool)
        .await
        .unwrap();
    let run = &parent.parent.run.run_id;
    let mut receipts = Vec::new();
    for (index, id) in operations.iter().enumerate() {
        receipts.push(
            fenced(
                &f,
                broker,
                InputAuthor::V1Agent,
                run,
                format!("automatic-host-result-{id}"),
                format!("Host tool result for operation {id}. Synthetic {index}"),
            )
            .await,
        );
    }
    let answer = fenced(
        &f,
        &f.token,
        InputAuthor::Owner,
        run,
        "ledger:synthetic-answer".into(),
        "Synthetic owner answer".into(),
    )
    .await;
    receipts.push(answer.clone());
    finish(&f, &bound, &parent.parent).await;

    // The next turn takes up all 29 and files a request of its own.
    for (index, receipt) in receipts.iter().enumerate() {
        f.store
            .admit_execution_window_authenticated(
                &f.token,
                &f.conversation,
                &ExecutionWindowRequest {
                    request_key: format!("join-{index}"),
                    input_message_id: receipt.message_id.clone(),
                    input_event_id: receipt.event_id.clone(),
                    input_request_key: operations.get(index).map_or_else(
                        || "ledger:synthetic-answer".into(),
                        |id| format!("automatic-host-result-{id}"),
                    ),
                    expected_generation: 1,
                    window_id: Some(source.window_id),
                    predecessor_window_id: None,
                },
            )
            .await
            .unwrap();
    }
    let (parent, source) = next_turn(&f, &bound, &token, &parent, &source).await;
    let inputs: i64 =
        sqlx::query_scalar("SELECT count(*) FROM reasoning_inbox WHERE admitted_run_id=?")
            .bind(&source.run_id)
            .fetch_one(&f.store.pool)
            .await
            .unwrap();
    assert_eq!(inputs, 29);
    let id = Uuid::new_v4();
    assert!(matches!(
        bound
            .consume_managed_operation(&token, &parent, id, &source, &request())
            .await
            .unwrap(),
        ManagedOperationConsumption::Operation(_)
    ));
    let proof = f
        .store
        .root_intake(
            &f.token,
            &f.owner,
            &f.conversation,
            &RootIntakeQuery { operation_id: id },
        )
        .await
        .unwrap();
    // The head, and the owner's words.
    assert_eq!(proof.consumed_inputs.len(), 2);
    assert_eq!(proof.consumed_inputs[0].message_id, receipts[0].message_id);
    assert_eq!(proof.consumed_inputs[0].message_id, proof.source_message_id);
    assert_eq!(proof.consumed_inputs[1].message_id, answer.message_id);
    assert_eq!(
        proof.consumed_inputs[1].original_text,
        "Synthetic owner answer"
    );
    f.store.close().await;
    std::fs::remove_dir_all(f.root).unwrap();
}

/// Admit an input fenced to `run`, as the broker and the Task Ledger do.
async fn fenced(
    f: &Case,
    credential: &str,
    author: InputAuthor,
    run: &orkestr_v2_contracts::RunId,
    key: String,
    text: String,
) -> orkestr_v2_contracts::Receipt {
    f.store
        .admit_authenticated_attributed(
            credential,
            &f.owner,
            &f.conversation,
            &MessageInput {
                client_message_id: key,
                text,
            },
            None,
            Some(0),
            Some(run),
            Some(author),
            None,
        )
        .await
        .unwrap()
        .receipt
}

/// The running turn completes and its answer is accepted.
async fn finish(f: &Case, bound: &Store, run: &ProviderAdmission) {
    use crate::production_runtime::observation_tests::input;
    bound
        .append_provider_event(&f.owner, run, &input(run, 1, ProviderEvent::Started))
        .await
        .unwrap();
    let done = bound
        .append_provider_event(
            &f.owner,
            run,
            &input(
                run,
                2,
                ProviderEvent::CompletedProposal { synthetic: false },
            ),
        )
        .await
        .unwrap();
    let status = f
        .store
        .execution_status(&f.owner, &f.conversation)
        .await
        .unwrap()
        .unwrap();
    f.store
        .accept_execution(
            &f.owner,
            &f.conversation,
            &orkestr_v2_contracts::ExecutionAcceptanceRequest {
                run_id: run.run.run_id.clone(),
                completion_event_id: done.event_id,
                expected_revision: status.revision,
                request_key: "accept-source".into(),
            },
        )
        .await
        .unwrap();
}

/// The next queued input runs in the same window and native session.
async fn next_turn(
    f: &Case,
    bound: &Store,
    token: &str,
    previous: &ManagedOperationParent,
    source: &ManagedCallerEvidence,
) -> (ManagedOperationParent, ManagedCallerEvidence) {
    let deep = bound
        .ensure_role_bindings(&f.owner, &f.conversation)
        .await
        .unwrap()
        .deep;
    let claim = bound
        .claim_next(
            &f.owner,
            &f.conversation,
            &deep.session_id,
            Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    let run = bound
        .admit_run(&claim, &deep.session_id, deep.generation, "next-run")
        .await
        .unwrap();
    let DispatchClaimResult::Reserved(reservation) = bound
        .claim_provider_dispatch(&run, "next-dispatch")
        .await
        .unwrap()
    else {
        panic!()
    };
    let ExecutionConsumption::Dispatch(consumed) =
        bound.consume_execution(&reservation).await.unwrap()
    else {
        panic!()
    };
    let parent = bound
        .authorize_managed_operation_parent(token, &consumed, &previous.setup)
        .await
        .unwrap();
    let source = ManagedCallerEvidence {
        run_id: parent.parent.run.run_id.to_string(),
        ..source.clone()
    };
    (parent, source)
}

/// The owner's last word before a request is the text he sent into the running
/// turn. The proof showed only the message that started the turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_steered_into_the_turn_before_a_request_is_in_its_proof() {
    use crate::production_runtime::observation_tests::input;
    use orkestr_v2_contracts::{ExecutionControlRequest, ExecutionSteeringRequest};
    let (f, bound, token, parent, source, consumed) = fixture_with_dispatch().await;
    let reviewer = "browser:synthetic-intake-reviewer";
    f.store.save_session(reviewer, &f.owner).await.unwrap();
    let steering = bound.authorize_codex_steering(&consumed).await.unwrap();
    bound
        .append_provider_event(
            &f.owner,
            &parent.parent,
            &input(&parent.parent, 1, ProviderEvent::Started),
        )
        .await
        .unwrap();
    bound
        .bind_codex_steering_turn(&steering, "native-turn:1")
        .await
        .unwrap();
    let mut proofs = Vec::new();
    for step in ["before", "reserved", "delivered"] {
        if step == "reserved" {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let status = bound
                .execution_run_status_authenticated(
                    reviewer,
                    &f.conversation,
                    &parent.parent.run.run_id,
                )
                .await
                .unwrap()
                .unwrap();
            let (_, reservation) = bound
                .steer_execution_authenticated(
                    reviewer,
                    &f.conversation,
                    &ExecutionSteeringRequest {
                        control: ExecutionControlRequest {
                            run_id: parent.parent.run.run_id.clone(),
                            expected_revision: status.revision,
                            expected_control_revision: status.control_revision,
                            request_key: "steer".into(),
                        },
                        text: "Synthetic correction".into(),
                    },
                    Some(&steering),
                )
                .await
                .unwrap();
            proofs.push(proof_of_new_request(&f, &bound, &token, &parent, &source, reviewer).await);
            assert!(matches!(
                bound
                    .consume_codex_steering(reservation.unwrap())
                    .await
                    .unwrap(),
                SteeringConsumption::Deliver(_)
            ));
            continue;
        }
        proofs.push(proof_of_new_request(&f, &bound, &token, &parent, &source, reviewer).await);
    }
    let texts = |proof: &orkestr_v2_contracts::RootIntakeProof| {
        proof
            .consumed_inputs
            .iter()
            .map(|input| input.original_text.clone())
            .collect::<Vec<_>>()
    };
    // Not sent to the turn yet: it cannot be what the request came from.
    assert_eq!(texts(&proofs[0]), ["Synthetic owner input"]);
    assert_eq!(texts(&proofs[1]), ["Synthetic owner input"]);
    assert_eq!(
        texts(&proofs[2]),
        ["Synthetic owner input", "Synthetic correction"]
    );
    // Core did not record who sent it, so the proof does not claim to know.
    assert!(proofs[2].consumed_inputs[1].author.is_none());
    assert!(proofs[2].consumed_inputs[1].authentication_kind.is_none());
    // A request filed before the text keeps its proof.
    let first = f
        .store
        .root_intake(
            reviewer,
            &f.owner,
            &f.conversation,
            &RootIntakeQuery {
                operation_id: proofs[0].operation_id,
            },
        )
        .await
        .unwrap();
    assert_eq!(texts(&first), ["Synthetic owner input"]);
    // A text that waited in the queue first counts from when the turn took it,
    // however early it came in.
    let filed = proofs[2].recorded_at_ms;
    for (taken, seen) in [(filed + 1, 1), (filed - 1, 2)] {
        sqlx::query(
            "UPDATE production_steering SET written_bytes=1,browser_token_hash='core-queue:'||?",
        )
        .bind(taken)
        .execute(&f.store.pool)
        .await
        .unwrap();
        sqlx::query("UPDATE reasoning_inbox SET admitted_run_id=?1 WHERE event_id=(SELECT event_id FROM production_steering)")
            .bind(parent.parent.run.run_id.to_string())
            .execute(&f.store.pool)
            .await
            .unwrap();
        let proof = f
            .store
            .root_intake(
                reviewer,
                &f.owner,
                &f.conversation,
                &RootIntakeQuery {
                    operation_id: proofs[2].operation_id,
                },
            )
            .await
            .unwrap();
        assert_eq!(texts(&proof).len(), seen);
    }
    // It got no answer there and waits for a turn of its own: the request still
    // came from it.
    sqlx::query("UPDATE reasoning_inbox SET state='queued',admitted_run_id=NULL WHERE event_id=(SELECT event_id FROM production_steering)")
        .execute(&f.store.pool)
        .await
        .unwrap();
    let proof = f
        .store
        .root_intake(
            reviewer,
            &f.owner,
            &f.conversation,
            &RootIntakeQuery {
                operation_id: proofs[2].operation_id,
            },
        )
        .await
        .unwrap();
    assert_eq!(texts(&proof).len(), 2);
    f.store.close().await;
    std::fs::remove_dir_all(f.root).unwrap();
}

async fn proof_of_new_request(
    f: &Case,
    bound: &Store,
    token: &str,
    parent: &ManagedOperationParent,
    source: &ManagedCallerEvidence,
    reviewer: &str,
) -> orkestr_v2_contracts::RootIntakeProof {
    let id = Uuid::new_v4();
    assert!(matches!(
        bound
            .consume_managed_operation(token, parent, id, source, &request())
            .await
            .unwrap(),
        ManagedOperationConsumption::Operation(_)
    ));
    f.store
        .root_intake(
            reviewer,
            &f.owner,
            &f.conversation,
            &RootIntakeQuery { operation_id: id },
        )
        .await
        .unwrap()
}
