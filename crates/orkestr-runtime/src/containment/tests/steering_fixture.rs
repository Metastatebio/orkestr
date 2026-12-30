//! Actual Store issuance of one steering delivery for the owned-writer tests.
use super::delivery_fixture::Core;
use orkestr_v2_store_sqlite::*;

pub(super) struct Fixture {
    pub core: Core,
    pub delivery: Box<ConsumedSteering>,
    pub parent: Box<ConsumedProviderDispatch>,
}

pub(super) async fn issued(label: &str) -> Fixture {
    let core = Core::new(&format!("steering-{label}")).await;
    let parent = core.started_parent().await;
    let handle = &core.bound;
    let issuer = handle.authorize_codex_steering(&parent).await.unwrap();
    handle
        .bind_codex_steering_turn(&issuer, "native-turn:1")
        .await
        .unwrap();
    let run_id = &parent.provider().run.run_id;
    let status = handle
        .execution_run_status(&core.token, &core.owner, &core.conversation, run_id)
        .await
        .unwrap()
        .unwrap();
    let request = orkestr_v2_contracts::ExecutionSteeringRequest {
        control: orkestr_v2_contracts::ExecutionControlRequest {
            run_id: run_id.clone(),
            expected_revision: status.revision,
            expected_control_revision: status.control_revision,
            request_key: "steer:1".into(),
        },
        text: "synthetic changed requirement".into(),
    };
    let (_, reservation) = handle
        .steer_execution_authenticated(&core.token, &core.conversation, &request, Some(&issuer))
        .await
        .unwrap();
    let SteeringConsumption::Deliver(delivery) = handle
        .consume_codex_steering(reservation.unwrap())
        .await
        .unwrap()
    else {
        panic!("fresh steer")
    };
    Fixture {
        core,
        delivery,
        parent,
    }
}
