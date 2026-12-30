use super::*;
use crate::production_runtime::{
    observation_tests::input,
    tests::{claim, ready, running, setup},
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopped_resume_checks_pending_descendants_at_issue_fence_and_confirm() {
    let f = setup().await;
    let binding = ready(&f).await;
    let claimed = claim(&f, &binding).await;
    let admitted = f
        .handle
        .admit_run(
            &claimed,
            &binding.session_id,
            binding.generation,
            "stopped-parent",
        )
        .await
        .unwrap();
    let DispatchClaimResult::Reserved(reserved) = f
        .handle
        .claim_provider_dispatch(&admitted, "stopped-reserve")
        .await
        .unwrap()
    else {
        panic!()
    };
    let ExecutionConsumption::Dispatch(cap) = f.handle.consume_execution(&reserved).await.unwrap()
    else {
        panic!()
    };
    let parent = cap.provider().clone();
    f.handle
        .append_provider_event(
            &f.owner,
            &parent,
            &input(&parent, 1, ProviderEvent::Started),
        )
        .await
        .unwrap();
    stored_workers::queued_task(&f.handle, &parent.run.run_id, "pending-stop-task")
        .await
        .unwrap();
    let cancel = f
        .handle
        .request_cancel(&f.owner, &parent.run.run_id, "parent-stop")
        .await
        .unwrap();
    let mut control = parent.clone();
    control.run = cancel.new_fenced_admission;
    f.handle
        .append_provider_event(
            &f.owner,
            &control,
            &input(&control, 2, ProviderEvent::Stopped),
        )
        .await
        .unwrap();
    let ready = f
        .handle
        .ensure_role_bindings(&f.owner, &f.conversation)
        .await
        .unwrap()
        .deep;
    // Adversarial persisted pending suffix: issuance must roll back its reservation.
    sqlx::query("UPDATE worker_tasks SET state='queued',claim_hash=NULL")
        .execute(&f.store.pool)
        .await
        .unwrap();
    assert!(matches!(
        f.handle
            .authorize_stopped_session_metadata(&f.token, &parent.run.run_id, &ready)
            .await,
        Err(RuntimeStoreError::Fenced)
    ));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM production_resume_metadata")
        .fetch_one(&f.store.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    sqlx::query("UPDATE worker_tasks SET state='held',claim_hash=NULL")
        .execute(&f.store.pool)
        .await
        .unwrap();
    let grant = f
        .handle
        .authorize_stopped_session_metadata(&f.token, &parent.run.run_id, &ready)
        .await
        .unwrap();
    assert_eq!(
        f.handle
            .with_metadata_fence(&grant, || Ok::<_, ()>(1))
            .unwrap(),
        Ok(1)
    );
    // A newly observed unresolved ledger suffix must fence an already issued grant.
    sqlx::query("UPDATE worker_tasks SET state='claimed',claim_hash='aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'")
        .execute(&f.store.pool)
        .await
        .unwrap();
    let mut calls = 0;
    assert!(matches!(
        f.handle.with_metadata_fence(&grant, || {
            calls += 1;
            Ok::<_, ()>(())
        }),
        Err(RuntimeStoreError::Fenced)
    ));
    assert_eq!(calls, 0);
    assert!(matches!(
        f.handle
            .confirm_metadata_session(
                grant,
                NativeSessionConfirmation {
                    session_id: ready.session_id,
                    expected_generation: ready.generation,
                    native_session_id: ready.native_session_id.unwrap(),
                    protocol_version: "codex-rpc-1".into(),
                    source_event_key: "stopped-descendant-confirm".into(),
                }
            )
            .await,
        Err(RuntimeStoreError::Fenced)
    ));
    let state: String = sqlx::query_scalar("SELECT state FROM production_resume_metadata")
        .fetch_one(&f.store.pool)
        .await
        .unwrap();
    assert_eq!(state, "issued");
}

#[tokio::test]
async fn stopped_parent_with_confirmed_unresolved_worker_setup_cannot_resume() {
    let f = setup().await;
    // A stored worker session that was confirmed but never got a run. A stopped
    // parent is insufficient to settle that setup.
    let parent = running(&f).await;
    stored_workers::confirmed(&f.handle, &parent.run.run_id, "unresolved")
        .await
        .unwrap();
    let cancel = f
        .handle
        .request_cancel(&f.owner, &parent.run.run_id, "stop-with-setup")
        .await
        .unwrap();
    let mut control = parent.clone();
    control.run = cancel.new_fenced_admission;
    f.handle
        .append_provider_event(
            &f.owner,
            &control,
            &input(&control, 2, ProviderEvent::Stopped),
        )
        .await
        .unwrap();
    let binding = f
        .handle
        .ensure_role_bindings(&f.owner, &f.conversation)
        .await
        .unwrap()
        .deep;
    let before = crate::production_runtime::tests::snapshot(&f.store).await;
    assert!(matches!(
        f.handle
            .authorize_stopped_session_metadata(&f.token, &parent.run.run_id, &binding)
            .await,
        Err(RuntimeStoreError::Fenced)
    ));
    assert_eq!(
        crate::production_runtime::tests::snapshot(&f.store).await,
        before
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_and_resume_go_on_beside_settled_stored_worker_rows() {
    let f = setup().await;
    let parent = running(&f).await;
    let run = &parent.run.run_id;
    let worker = stored_workers::confirmed(&f.handle, run, "finished")
        .await
        .unwrap();
    let child = stored_workers::admitted(&f.handle, run, &worker, "finished")
        .await
        .unwrap();
    let DispatchClaimResult::Reserved(reserved) = f
        .handle
        .claim_provider_dispatch(&child, "finished-reserve")
        .await
        .unwrap()
    else {
        panic!()
    };
    let ExecutionConsumption::Dispatch(cap) = f.handle.consume_execution(&reserved).await.unwrap()
    else {
        panic!()
    };
    let child = cap.provider().clone();
    f.handle
        .append_provider_event(&f.owner, &child, &input(&child, 1, ProviderEvent::Started))
        .await
        .unwrap();
    stored_workers::starting(&f.handle, run, "starting")
        .await
        .unwrap();
    stored_workers::queued_task(&f.handle, run, "waiting")
        .await
        .unwrap();
    // The stored open run stops first, then its parent, each by its own Stop.
    for (target, key) in [(&child, "child-stop"), (&parent, "parent-stop")] {
        let cancel = f
            .handle
            .request_cancel(&f.owner, &target.run.run_id, key)
            .await
            .unwrap();
        let mut control = target.clone();
        control.run = cancel.new_fenced_admission;
        f.handle
            .append_provider_event(
                &f.owner,
                &control,
                &input(&control, 2, ProviderEvent::Stopped),
            )
            .await
            .unwrap();
    }
    let task: String = sqlx::query_scalar("SELECT state FROM worker_tasks")
        .fetch_one(&f.store.pool)
        .await
        .unwrap();
    assert_eq!(task, "held");
    let deep = f
        .handle
        .ensure_role_bindings(&f.owner, &f.conversation)
        .await
        .unwrap()
        .deep;
    let grant = f
        .handle
        .authorize_stopped_session_metadata(&f.token, run, &deep)
        .await
        .unwrap();
    f.handle
        .confirm_metadata_session(
            grant,
            NativeSessionConfirmation {
                session_id: deep.session_id,
                expected_generation: deep.generation,
                native_session_id: deep.native_session_id.unwrap(),
                protocol_version: "codex-rpc-1".into(),
                source_event_key: "resume-beside-stored-workers".into(),
            },
        )
        .await
        .unwrap();
}
