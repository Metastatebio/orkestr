//! An owner input and its finished, accepted turn, for tests of the Deep loop.
use super::*;
use orkestr_v2_application::runtime::{
    ProviderAdmission, ProviderEvent, ProviderEventInput, RuntimeStore,
};
use orkestr_v2_application::IntakeStore;
use orkestr_v2_contracts::{ExecutionAcceptanceRequest, MessageInput};

pub(super) async fn accept(
    execution: &ConfiguredExecution,
    store: &Store,
    run: &ProviderAdmission,
) {
    let conversation = &execution.config.conversation_id;
    let mut completion = None;
    for (sequence, event) in [
        (1, ProviderEvent::Started),
        (2, ProviderEvent::CompletedProposal { synthetic: false }),
    ] {
        let input = ProviderEventInput {
            run_id: run.run.run_id.clone(),
            session_id: run.run.session_id.clone(),
            sequence,
            lease_generation: run.run.lease_generation,
            dispatch_fence: run.run.dispatch_fence,
            event,
        };
        completion = Some(
            execution
                .store
                .append_provider_event(&execution.owner, run, &input)
                .await
                .unwrap()
                .event_id,
        );
    }
    let revision = store
        .execution_status(&execution.owner, conversation)
        .await
        .unwrap()
        .unwrap()
        .revision;
    store
        .accept_execution(
            &execution.owner,
            conversation,
            &ExecutionAcceptanceRequest {
                run_id: run.run.run_id.clone(),
                completion_event_id: completion.unwrap(),
                expected_revision: revision,
                request_key: format!("accept-{}", run.run.run_id),
            },
        )
        .await
        .unwrap();
}

pub(super) async fn owner_input(
    store: &Store,
    execution: &ConfiguredExecution,
    key: &str,
) -> orkestr_v2_contracts::Receipt {
    store
        .admit(
            &execution.owner,
            &execution.config.conversation_id,
            &MessageInput {
                client_message_id: key.into(),
                text: format!("Synthetic owner input {key}"),
            },
        )
        .await
        .unwrap()
        .receipt
}
