//! Synthetic conversations, inputs and Deep turns shared by the runtime tests.
use super::observation_tests::input;
use super::tests::Case;
use super::*;
use orkestr_v2_application::IntakeStore;
use orkestr_v2_contracts::{
    ConversationId, ExecutionAcceptanceRequest, MessageInput, ProjectInput,
};
use std::time::Duration;

pub(super) async fn conversation(f: &Case, name: &str) -> ConversationId {
    f.store
        .create_project(
            &f.owner,
            &ProjectInput {
                client_request_id: format!("project-{name}"),
                name: name.into(),
            },
        )
        .await
        .unwrap()
        .project
        .conversation_id
}
pub(super) async fn ready_in(f: &Case, c: &ConversationId) -> Binding {
    let roles = f.handle.ensure_role_bindings(&f.owner, c).await.unwrap();
    f.handle
        .confirm_native_session(NativeSessionConfirmation {
            session_id: roles.deep.session_id,
            expected_generation: roles.deep.generation,
            native_session_id: format!("synthetic-native-{c}"),
            protocol_version: "codex-rpc-1".into(),
            source_event_key: format!("thread-ready:{c}"),
        })
        .await
        .unwrap()
}
/// Claims the next queued input of `c` and drives its Deep run to running.
pub(super) async fn start(
    f: &Case,
    c: &ConversationId,
    b: &Binding,
    key: &str,
) -> ProviderAdmission {
    let claim = f
        .handle
        .claim_next(&f.owner, c, &b.session_id, Duration::from_secs(60))
        .await
        .unwrap()
        .unwrap();
    let run = f
        .handle
        .admit_run(&claim, &b.session_id, b.generation, &format!("run-{key}"))
        .await
        .unwrap();
    let DispatchClaimResult::Reserved(reservation) = f
        .handle
        .claim_provider_dispatch(&run, &format!("reserve-{key}"))
        .await
        .unwrap()
    else {
        panic!("reserved")
    };
    assert!(matches!(
        f.handle.consume_execution(&reservation).await.unwrap(),
        ExecutionConsumption::Dispatch(_)
    ));
    run.provider
}
pub(super) async fn input_by(
    f: &Case,
    c: &ConversationId,
    key: &str,
    author: Option<orkestr_v2_contracts::InputAuthor>,
) {
    f.store
        .admit_attributed(
            &f.owner,
            c,
            &MessageInput {
                client_message_id: key.into(),
                text: format!("synthetic input {key}"),
            },
            None,
            None,
            None,
            author,
        )
        .await
        .unwrap();
}
pub(super) async fn owner_input(f: &Case, c: &ConversationId, key: &str) {
    input_by(f, c, key, Some(orkestr_v2_contracts::InputAuthor::Owner)).await;
}
/// The next Deep turn of `c` (claims its next queued input), after earlier ones.
pub(super) async fn next_turn(f: &Case, c: &ConversationId, key: &str) -> ProviderAdmission {
    let deep = f
        .handle
        .ensure_role_bindings(&f.owner, c)
        .await
        .unwrap()
        .deep;
    let deep = if deep.native_session_id.is_some() {
        deep
    } else {
        ready_in(f, c).await
    };
    start(f, c, &deep, key).await
}
/// Running turn of `c` from a fresh owner input.
pub(super) async fn asking_turn(
    f: &Case,
    c: &ConversationId,
    key: &str,
) -> (Binding, ProviderAdmission) {
    owner_input(f, c, key).await;
    let b = ready_in(f, c).await;
    let p = start(f, c, &b, key).await;
    (b, p)
}
pub(super) async fn finish(
    f: &Case,
    c: &ConversationId,
    p: &ProviderAdmission,
    text: &str,
    key: &str,
) {
    finish_parts(f, c, p, &[text], key).await;
}

pub(super) async fn finish_parts(
    f: &Case,
    c: &ConversationId,
    p: &ProviderAdmission,
    parts: &[&str],
    key: &str,
) {
    let events = std::iter::once(ProviderEvent::Started).chain(
        parts
            .iter()
            .map(|text| ProviderEvent::Progress((*text).into())),
    );
    for (index, event) in events.enumerate() {
        let sequence = index as u64 + 1;
        f.handle
            .append_provider_event(&f.owner, p, &input(p, sequence, event))
            .await
            .unwrap();
    }
    let done = f
        .handle
        .append_provider_event(
            &f.owner,
            p,
            &input(
                p,
                parts.len() as u64 + 2,
                ProviderEvent::CompletedProposal { synthetic: false },
            ),
        )
        .await
        .unwrap();
    let revision = f
        .store
        .execution_status(&f.owner, c)
        .await
        .unwrap()
        .unwrap()
        .revision;
    f.store
        .accept_execution_authenticated(
            &f.token,
            c,
            &ExecutionAcceptanceRequest {
                run_id: p.run.run_id.clone(),
                completion_event_id: done.event_id.clone(),
                expected_revision: revision,
                request_key: format!("accept-{key}"),
            },
        )
        .await
        .unwrap();
}
