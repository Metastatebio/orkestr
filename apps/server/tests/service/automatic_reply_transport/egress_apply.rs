//! An awaiting proposal flows from Core acceptance to one queued WhatsApp answer.

use super::egress_answers::{binding, relay, sends};
use super::fixture::Case;
use super::ingress_commands::{admitted, Ingress, OWNER};
use orkestr_v2_application::runtime::{
    DispatchClaimResult, NativeSessionConfirmation, ProviderEvent, ProviderEventInput, RuntimeStore,
};
use orkestr_v2_server::whatsapp_egress::observer::{
    apply_core::CoreEffects, drive_and_apply, store_view::StoreView, BindingPolicy, CoreAction,
    CoreView, ObserverState,
};
use orkestr_v2_server::AppState;
use std::time::Duration;

#[tokio::test]
async fn awaiting_deep_proposal_is_accepted_and_queued_once() {
    let c = Case::new(true).await;
    let mut ingress = Ingress::new(&c).await;
    let message = admitted(
        &ingress
            .send(&c, OWNER, "What is the answer?")
            .await
            .unwrap(),
    );
    let bound = &c.bound;
    let deep = bound
        .ensure_role_bindings(&c.owner, &c.conversation)
        .await
        .unwrap()
        .deep;
    let deep = bound
        .confirm_native_session(NativeSessionConfirmation {
            session_id: deep.session_id,
            expected_generation: deep.generation,
            native_session_id: "synthetic-wa-accept".into(),
            protocol_version: "codex-rpc-1".into(),
            source_event_key: "ready:wa".into(),
        })
        .await
        .unwrap();
    let claim = bound
        .claim_next(
            &c.owner,
            &c.conversation,
            &deep.session_id,
            Duration::from_secs(60),
        )
        .await
        .unwrap()
        .expect("WhatsApp input is claimable");
    assert_eq!(claim.message_id, message);
    let run = bound
        .admit_run(&claim, &deep.session_id, deep.generation, "run:wa")
        .await
        .unwrap();
    let DispatchClaimResult::Reserved(dispatch) = bound
        .claim_provider_dispatch(&run, "reserve:wa")
        .await
        .unwrap()
    else {
        panic!("fresh dispatch");
    };
    bound.consume_execution(&dispatch).await.unwrap();
    let provider = &run.provider;
    for (sequence, event) in [
        (1, ProviderEvent::Started),
        (2, ProviderEvent::Progress("The answer is 42.".into())),
        (3, ProviderEvent::CompletedProposal { synthetic: false }),
    ] {
        bound
            .append_provider_event(
                &c.owner,
                provider,
                &ProviderEventInput {
                    run_id: provider.run.run_id.clone(),
                    session_id: provider.run.session_id.clone(),
                    lease_generation: provider.run.lease_generation,
                    dispatch_fence: provider.run.dispatch_fence,
                    sequence,
                    event,
                },
            )
            .await
            .unwrap();
    }

    let app = AppState::new(
        c.store.clone(),
        "synthetic-bootstrap-token-at-least-32-bytes".into(),
        "http://localhost".into(),
    )
    .unwrap();
    let effects = CoreEffects::new(&app);
    let view = StoreView {
        store: &c.store,
        credential: &c.token,
        owner: c.owner.clone(),
        conversation: c.conversation.clone(),
        binding_id: Some(ingress.scope.binding_id.clone()),
        apps: None,
        runs: Default::default(),
    };
    let driver = binding(&c, ingress.scope, BindingPolicy::new(relay(), 0), None);
    let run_id = provider.run.run_id.to_string();
    let phase =
        || async { view.execution(&run_id, false).await.unwrap().unwrap()["phase"].clone() };
    assert_eq!(phase().await, "awaiting_acceptance");

    let mut state = ObserverState::default();
    let first = drive_and_apply(&driver, &view, &mut state, &effects, 1_000, 0)
        .await
        .unwrap();
    assert!(
        matches!(first.core.as_slice(), [CoreAction::Accept { .. }]),
        "{first:?}"
    );
    assert!(first.errors.is_empty(), "{first:?}");
    assert_eq!(phase().await, "completed");
    assert!(sends(&c).await.is_empty());

    let second = drive_and_apply(&driver, &view, &mut state, &effects, 2_000, 1_000)
        .await
        .unwrap();
    assert!(second.core.is_empty(), "{second:?}");
    assert!(
        matches!(second.queued.as_slice(), [("reply_final", _)]),
        "{second:?}, {:?}",
        state.answers.errors
    );
    let mut fresh = ObserverState::default();
    let replay = drive_and_apply(&driver, &view, &mut fresh, &effects, 3_000, 2_000)
        .await
        .unwrap();
    assert!(
        replay.core.is_empty() && replay.queued.is_empty(),
        "{replay:?}"
    );
    let queued = sends(&c).await;
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].1, "fixture: The answer is 42.");
    drop(app);
    c.cleanup().await;
}
