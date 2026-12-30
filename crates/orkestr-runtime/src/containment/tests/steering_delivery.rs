//! Actual sole-provider writer, real Core steering authority, synthetic byte reader.
use super::{delivery_reader::Reader, *};
use orkestr_v2_application::runtime::RuntimeStore;

async fn exercise(mode: u8) {
    let super::steering_fixture::Fixture {
        core,
        mut delivery,
        parent,
    } = super::steering_fixture::issued(&mode.to_string()).await;
    let original = delivery.provider().clone();
    let reader = Reader::spawn(&core, &parent).await;
    let lineage = reader.child.process.broker_lineage.clone();
    let mut bytes = serde_json::to_vec(&json!({
        "id":delivery.request_id().to_string(),"method":"turn/steer",
        "params":{"threadId":delivery.thread_id(),
        "expectedTurnId":delivery.expected_turn_id(),
        "input":[{"type":"text","text":delivery.text(),"text_elements":[]}]}
    }))
    .unwrap();
    bytes.push(b'\n');
    let mut write = |part: &[u8]| {
        reader.child.write_steering_suffix(
            &core.bound,
            &reader.scope,
            &original,
            &lineage,
            &mut delivery,
            part,
        )
    };
    let mut sent = 0;
    if mode == 3 {
        sent = write(&bytes[..7]).unwrap();
        assert_eq!(sent, 7);
        reader.received(sent).await;
    }
    if mode == 1 {
        core.bound
            .request_cancel(&core.owner, &original.run.run_id, "stop-before-steer")
            .await
            .unwrap();
    }
    if mode >= 2 {
        core.store.revoke_session(&core.token).await.unwrap();
    }
    let result = write(&bytes[sent..]);
    if mode == 0 {
        sent = result.unwrap();
        assert_eq!(sent, bytes.len());
        reader.received(sent).await;
    } else {
        assert!(result.is_err());
    }
    assert_eq!(reader.finish().await, &bytes[..sent]);
    fs::remove_dir_all(&core.root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steering_fence_writes_actual_child_and_stop_withholds_first_byte() {
    exercise(0).await;
    exercise(1).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steering_revocation_withholds_first_byte_and_stale_suffix_then_reaps() {
    exercise(2).await;
    exercise(3).await;
}
