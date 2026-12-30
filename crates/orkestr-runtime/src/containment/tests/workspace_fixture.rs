//! Actual Store issuance of one workspace command result for the owned-writer tests.
//! No command runs here: Core only needs the synthetic output of a finished one.
use super::delivery_fixture::Core;
use orkestr_v2_application::runtime::*;
use orkestr_v2_store_sqlite::*;
use std::{os::unix::fs::MetadataExt, path::PathBuf, sync::Arc};

pub(super) const COMMAND: &str = "printf synthetic";

pub(super) struct Fixture {
    pub core: Core,
    pub delivery: CompletedWorkspaceExecDelivery,
    pub worker: Box<ConsumedProviderDispatch>,
    pub project: PathBuf,
}

pub(super) async fn issued(label: &str) -> Fixture {
    let core = Core::new(&format!("workspace-{label}")).await;
    let (handle, token) = (&core.bound, &core.token);
    let project = core.root.with_extension("project");
    std::fs::create_dir_all(project.join(".git")).unwrap();
    let allowed = WorkspaceOperatorAllowlist::new(
        vec![project.clone()],
        vec![core.root.clone()],
        std::fs::metadata(&project).unwrap().uid(),
    )
    .unwrap();
    let workspace = Arc::new(
        handle
            .register_workspace(
                token,
                &core.conversation,
                uuid::Uuid::new_v4(),
                allowed.installation(&project).unwrap(),
            )
            .await
            .unwrap(),
    );
    let profile = Arc::new(
        handle
            .install_workspace_exec(token, &workspace)
            .await
            .unwrap(),
    );
    let deep = handle
        .ensure_role_bindings(&core.owner, &core.conversation)
        .await
        .unwrap()
        .deep;
    handle
        .bind_workspace_session(token, &workspace, &deep)
        .await
        .unwrap();
    let parent = core.started_parent().await;
    let run = &parent.provider().run;
    let binding = handle
        .create_worker_binding(
            &core.owner,
            &core.conversation,
            Some(&run.session_id),
            "worker",
        )
        .await
        .unwrap();
    handle
        .bind_workspace_session(token, &workspace, &binding)
        .await
        .unwrap();
    let metadata = handle
        .authorize_worker_metadata(token, &run.run_id, &binding)
        .await
        .unwrap();
    let binding = handle
        .confirm_metadata_session(
            metadata,
            NativeSessionConfirmation {
                session_id: binding.session_id,
                expected_generation: binding.generation,
                native_session_id: "synthetic-worker-native".into(),
                protocol_version: "codex-rpc-1".into(),
                source_event_key: "worker-ready".into(),
            },
        )
        .await
        .unwrap()
        .binding()
        .clone();
    let WorkerDelegationResult::Fresh(delegation) = handle
        .delegate_worker(
            token,
            &run.run_id,
            &WorkerAdmissionInput {
                worker_binding_id: binding.session_id,
                expected_binding_generation: binding.generation,
                source_message_id: parent.message_id().clone(),
                source_event_id: parent.source_event_id().clone(),
                request_key: "worker".into(),
                lifetime_ms: 30_000,
            },
        )
        .await
        .unwrap()
    else {
        panic!("worker delegation")
    };
    let admitted = handle.admit_worker(token, delegation).await.unwrap();
    let worker = core.dispatched(&admitted, "worker-dispatch").await;
    let issuer = handle
        .authorize_workspace_exec_parent(token, &worker, &profile)
        .await
        .unwrap();
    core.started(worker.provider()).await;
    let call = WorkspaceExecNativeCall {
        request_id: WorkspaceExecNativeRequestId::Text("native:1".into()),
        call_id: "call:1".into(),
        thread_id: "synthetic-worker-native".into(),
        turn_id: "turn:1".into(),
    };
    let WorkspaceExecAdmission::Fresh(grant) = handle
        .delegate_native_workspace_exec(token, &issuer, &call, COMMAND, 20_000)
        .await
        .unwrap()
    else {
        panic!("command delegation")
    };
    let WorkspaceExecConsumption::Launch(launch) =
        handle.consume_workspace_exec(token, grant).await.unwrap()
    else {
        panic!("command launch")
    };
    handle
        .with_workspace_exec_fence(token, &launch, |_| Ok::<_, ()>(()))
        .unwrap()
        .unwrap();
    let output = WorkspaceExecOutput {
        stdout: b"synthetic".to_vec(),
        stderr: Vec::new(),
        exit_code: Some(0),
        signal: None,
    };
    let WorkspaceExecResultPreparation::Reserved(reservation) = handle
        .prepare_workspace_exec_result(token, &launch, &output)
        .await
        .unwrap()
    else {
        panic!("result reservation")
    };
    let WorkspaceExecResultConsumption::Deliver(delivery) = handle
        .consume_workspace_exec_result(token, reservation)
        .await
        .unwrap()
    else {
        panic!("result delivery")
    };
    Fixture {
        core,
        delivery,
        worker,
        project,
    }
}
