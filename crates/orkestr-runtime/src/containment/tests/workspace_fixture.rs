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
    let binding = stored_workers::starting(handle, &run.run_id, "worker")
        .await
        .unwrap();
    handle
        .bind_workspace_session(token, &workspace, &binding)
        .await
        .unwrap();
    let binding = stored_workers::ready(handle, &binding, "synthetic-worker-native")
        .await
        .unwrap();
    let admitted = stored_workers::admitted(handle, &run.run_id, &binding, "worker")
        .await
        .unwrap();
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
