//! A typed model rejection reuses the audited failed-window closure.
use super::*;

#[tokio::test]
async fn rejected_model_survives_settlement_and_the_window_closes_before_its_deadline() {
    use orkestr_v2_contracts::{ExecutionFailureClass, ExecutionPhase};

    let w = Window::open().await;
    let fast = w.ready_fast().await;
    w.activate().await;
    let fast_admission = w
        .bound
        .admit_fast(
            w.credential.credential(),
            &FastAdmissionInput {
                source_message_id: w.source.input_message_id.clone(),
                source_event_id: w.source.input_event_id.clone(),
                fast_binding_id: fast.session_id.clone(),
                expected_binding_generation: fast.generation,
                request_key: "fast-before-model-rejection".into(),
            },
        )
        .await
        .unwrap();
    let fast = w.consume(&fast_admission).await.provider().clone();
    propose(&w, &fast).await;
    let deep = deep_dispatch(&w, "rejected-model").await.provider().clone();
    let rejected = |model: &str| {
        observation(
            &deep,
            1,
            ProviderEvent::ModelRejected {
                requested_model: model.into(),
            },
        )
    };
    let first = w
        .bound
        .append_provider_event(&w.f.owner, &deep, &rejected("gpt-requested"))
        .await
        .unwrap();
    let replay = w
        .bound
        .append_provider_event(&w.f.owner, &deep, &rejected("gpt-requested"))
        .await
        .unwrap();
    assert!(replay.duplicate);
    assert_eq!(first.event_id, replay.event_id);
    assert_eq!(
        w.bound
            .append_provider_event(&w.f.owner, &deep, &rejected("gpt-other"))
            .await,
        Err(RuntimeStoreError::Conflict)
    );
    let window = w.status.window_id;
    let store = &w.f.store;
    assert_eq!(
        count(store, crate::model_rejection_rollback::ROLLBACK_0135_CHECK).await,
        1,
        "used model-rejection evidence blocks the inverse"
    );
    store
        .reconcile_execution_window_authenticated(
            &w.browser_credential,
            &w.f.conversation,
            window,
            1,
        )
        .await
        .unwrap();
    expire(store, &deep).await;
    assert_eq!(
        store
            .settle_lapsed_runs_authenticated(
                &w.browser_credential,
                &w.f.conversation,
                window,
                1,
                Actor::Server,
            )
            .await
            .unwrap(),
        vec![deep.run.run_id.clone()]
    );
    let receipt = reconcile(store, &w, Decision::AbandonUnaccepted, Actor::Server)
        .await
        .unwrap();
    assert_eq!(receipt.outcome, Outcome::Failed);
    assert_eq!(receipt.abandoned_run_ids, vec![fast.run.run_id]);
    assert_eq!(receipt.actor, Actor::Server);
    assert_eq!(window_state(store, window).await, "closed");
    let status = store
        .execution_status(&w.f.owner, &w.f.conversation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.phase, ExecutionPhase::Cancelled);
    assert!(status.is_valid());
    let failure = status.failure.unwrap();
    assert_eq!(failure.class, ExecutionFailureClass::ModelUnavailable);
    assert_eq!(failure.requested_model.as_deref(), Some("gpt-requested"));
    assert!(status.progress.is_none());
    assert!(status.models.unwrap().refused_model.is_none());
    store
        .recover_retired_execution_window_authenticated(
            &w.browser_credential,
            &w.f.conversation,
            fixtures::config(ProductionTakeover::First),
        )
        .await
        .unwrap();
}
