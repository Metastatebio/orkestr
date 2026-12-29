use super::descendant_tests::{accept, child, refusal};
use crate::production_runtime::tests::setup;

#[tokio::test]
async fn residual_pending_task_or_live_grant_refuses_without_rewriting_history() {
    let f = setup().await;
    let (parent, cap) = child(&f).await;
    let control: i64 =
        sqlx::query_scalar("SELECT revision FROM production_control_revisions WHERE run_id=?")
            .bind(parent.run.run_id.to_string())
            .fetch_one(&f.store.pool)
            .await
            .unwrap();
    f.handle
        .create_worker_task_authenticated(
            &f.token,
            &f.conversation,
            &orkestr_v2_contracts::WorkerTaskCreateRequest {
                parent_run_id: parent.run.run_id.clone(),
                expected_control_revision: control,
                request_key: "held-task".into(),
                title: "Synthetic".into(),
                instructions: "Retain inertly".into(),
                lifetime_ms: 30_000,
                execution_budget_ms: None,
            },
        )
        .await
        .unwrap();
    accept(&f, cap.provider()).await;
    accept(&f, &parent).await;
    // Issuing-crate drift probes: the canonical parent writer already held this
    // task. Neither read discovery nor retirement may repair/reissue it silently.
    for claimed in [false, true] {
        sqlx::query("UPDATE worker_tasks SET state=?,claim_hash=?")
            .bind(if claimed { "claimed" } else { "queued" })
            .bind(if claimed { Some("cd".repeat(32)) } else { None })
            .execute(&f.store.pool)
            .await
            .unwrap();
        refusal(&f, &parent).await;
    }
    sqlx::query("UPDATE worker_tasks SET state='held',claim_hash=NULL")
        .execute(&f.store.pool)
        .await
        .unwrap();
    // An admitted child does not excuse a remaining delegated locator.
    sqlx::query("UPDATE worker_provider_delegations SET state='delegated',admitted_run_id=NULL,grant_hash=?")
        .bind("ef".repeat(32)).execute(&f.store.pool).await.unwrap();
    refusal(&f, &parent).await;
}

/// Nothing writes these two tables any more; a row restored from an old backup
/// still decides whether its supervisor may retire.
#[tokio::test]
async fn a_recorded_tool_call_blocks_retirement_until_its_result_was_delivered() {
    for (state, result, retires) in [
        ("delegated", None, false),
        ("delivery_unknown", None, false),
        ("completed", Some("delivery_unknown"), false),
        ("completed", Some("delivered"), true),
        ("failed", None, true),
    ] {
        let f = setup().await;
        let (parent, cap) = child(&f).await;
        let digest = "ab".repeat(32);
        sqlx::query("INSERT INTO worker_tool_delegations(id,owner_id,conversation_id,parent_run_id,parent_session_id,context_id,incarnation_id,parent_binding_generation,parent_lease_generation,parent_dispatch_fence,parent_deadline_ms,operation,request_key,source_digest,source_text,requested_lifetime_ms,expires_at_ms,state,revision,grant_hash,outcome_digest) SELECT 'synthetic-tool',owner_id,conversation_id,id,session_id,context_id,'synthetic-incarnation',1,1,1,lease_deadline_ms,'python_offline_v1','synthetic-key',?1,'print(1)',1000,lease_deadline_ms,?2,1,CASE WHEN ?2='delegated' THEN ?1 END,CASE WHEN ?2 IN ('completed','failed') THEN ?1 END FROM production_runs WHERE id=?3")
            .bind(&digest)
            .bind(state)
            .bind(cap.provider().run.run_id.to_string())
            .execute(&f.store.pool)
            .await
            .unwrap();
        if let Some(result) = result {
            sqlx::query("INSERT INTO worker_tool_results(delegation_id,parent_run_id,request_kind,request_id,call_id,native_thread,native_turn,call_digest,state,output_digest,response_text,response_digest,success,delivery_hash,written_bytes) VALUES('synthetic-tool',?1,'integer','1','call','thread','turn',?2,?3,?2,'text',?2,1,?2,1)")
                .bind(cap.provider().run.run_id.to_string())
                .bind(&digest)
                .bind(result)
                .execute(&f.store.pool)
                .await
                .unwrap();
        }
        accept(&f, cap.provider()).await;
        accept(&f, &parent).await;
        if retires {
            f.handle
                .retire_terminal_supervisor(&f.token, &parent.run.run_id)
                .await
                .unwrap();
        } else {
            refusal(&f, &parent).await;
        }
    }
}
