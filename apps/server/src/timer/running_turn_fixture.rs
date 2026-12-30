//! Disposable Core state and synthetic provider readiness; no provider process.
use crate::conversation_resources_http::tests::{case, send, Case};
use orkestr_v2_application::runtime::{
    DispatchClaimResult, NativeSessionConfirmation, ProductionSupervisorConfig, ProductionTakeover,
    ProviderKind, RuntimeStore,
};
use orkestr_v2_store_sqlite::ExecutionConsumption;
use std::time::Duration;

/// A conversation with a running Deep turn.
pub(crate) async fn running() -> Case {
    let case = case().await;
    let store = &case.state.store;
    let owner = store
        .credentials("synthetic-owner")
        .await
        .unwrap()
        .unwrap()
        .0;
    let handle = store
        .authorize_supervisor(
            &case.bearer,
            ProductionSupervisorConfig {
                provider: ProviderKind::Codex,
                namespace: "synthetic-timer-discovery".into(),
                supervisor_key: "synthetic-http".into(),
                takeover: ProductionTakeover::First,
            },
        )
        .await
        .unwrap();
    let binding = handle
        .ensure_role_bindings(&owner, &case.conversation)
        .await
        .unwrap()
        .deep;
    let binding = handle
        .confirm_native_session(NativeSessionConfirmation {
            session_id: binding.session_id,
            expected_generation: binding.generation,
            native_session_id: "synthetic-timer-native".into(),
            protocol_version: "codex-rpc-1".into(),
            source_event_key: "synthetic-timer-ready".into(),
        })
        .await
        .unwrap();
    let body = serde_json::json!({
        "client_message_id":"synthetic-discovery-input",
        "text":"Synthetic owner input", "author":"owner"
    });
    assert_eq!(
        send(
            &case.state,
            "POST",
            &case.path("/messages"),
            &[&case.auth()],
            &body.to_string()
        )
        .await
        .0,
        202
    );
    let claim = handle
        .claim_next(
            &owner,
            &case.conversation,
            &binding.session_id,
            Duration::from_secs(60),
        )
        .await
        .unwrap()
        .unwrap();
    let run = handle
        .admit_run(
            &claim,
            &binding.session_id,
            binding.generation,
            "synthetic-discovery-run",
        )
        .await
        .unwrap();
    let DispatchClaimResult::Reserved(reservation) = handle
        .claim_provider_dispatch(&run, "synthetic-discovery-dispatch")
        .await
        .unwrap()
    else {
        panic!("synthetic dispatch was not reserved");
    };
    assert!(matches!(
        handle.consume_execution(&reservation).await.unwrap(),
        ExecutionConsumption::Dispatch(_)
    ));
    case
}
