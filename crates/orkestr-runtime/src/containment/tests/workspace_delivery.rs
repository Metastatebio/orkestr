//! Actual sole-provider writer, real Core result authority, synthetic byte reader.
use super::{delivery_reader::Reader, workspace_fixture as fixture, *};
use crate::broker::workspace_tool::PendingWorkspaceExecCall;

/// Offers the result in parts of seven bytes. The session is revoked after
/// `revoke_after` parts; returns what the child received and what was offered.
async fn deliver(label: &str, command: &str, revoke_after: Option<usize>) -> (Vec<u8>, Vec<u8>) {
    let fixture::Fixture {
        core,
        mut delivery,
        worker,
        project,
    } = fixture::issued(label).await;
    let reader = Reader::spawn(&core, &worker).await;
    let pending = PendingWorkspaceExecCall::decode(
        &json!({"id":"native:1","method":"item/tool/call","params":{
            "callId":"call:1","threadId":"synthetic-worker-native","turnId":"turn:1",
            "tool":"orkestr_workspace_exec","arguments":{"command":command}}}),
        "synthetic-worker-native",
        "turn:1",
        reader.child.process.broker_lineage.clone(),
        false,
    )
    .unwrap();
    let bytes = b"synthetic-workspace-result\n".to_vec();
    let mut sent = 0;
    for (index, part) in bytes.chunks(7).enumerate() {
        if revoke_after == Some(index) {
            core.store.revoke_session(&core.token).await.unwrap();
        }
        let result = reader.child.write_workspace_exec_result_suffix(
            &core.bound,
            &core.token,
            &reader.scope,
            &pending,
            worker.provider(),
            &mut delivery,
            part,
        );
        if command != fixture::COMMAND || revoke_after.is_some_and(|after| index >= after) {
            assert!(result.is_err());
        } else {
            assert_eq!(result.unwrap(), part.len());
            sent += part.len();
            reader.received(sent).await;
        }
        assert_eq!(delivery.written_bytes(), sent);
    }
    let received = reader.finish().await;
    fs::remove_dir_all(&core.root).unwrap();
    fs::remove_dir_all(project).unwrap();
    (received, bytes)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_result_reaches_actual_child_in_parts_and_only_for_its_command() {
    let (received, offered) = deliver("parts", fixture::COMMAND, None).await;
    assert_eq!(received, offered);
    let (received, _) = deliver("foreign", "printf other", None).await;
    assert!(received.is_empty());
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_result_revocation_withholds_first_byte_and_stale_suffix_then_reaps() {
    let (received, _) = deliver("revoked", fixture::COMMAND, Some(0)).await;
    assert!(received.is_empty());
    let (received, offered) = deliver("suffix", fixture::COMMAND, Some(2)).await;
    assert_eq!(received, &offered[..14]);
}
