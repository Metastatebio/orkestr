//! 2026-12-23: a turn ended before its host tool result arrived, and the
//! answer of the turn that result started never reached the chat.
use super::*;
use orkestr_v2_application::runtime::{
    DispatchClaimResult, NativeSessionConfirmation, ProductionSupervisorConfig, ProductionTakeover,
    ProviderEvent, ProviderEventInput, ProviderKind, RuntimeStore,
};
use orkestr_v2_contracts::{
    ConversationPostAuthor, ConversationPostRequest, ExecutionAcceptanceRequest, InputAuthor,
    MessageInput, OwnerId, RunId,
};
use orkestr_v2_store_sqlite::ProductionSupervisorStore;

const SERVICE: &str = "browser:fixture-host-tools";
const RESULT: &str = "Host tool result for operation";

struct Deep<'a> {
    h: &'a Harness,
    store: ProductionSupervisorStore,
    owner: OwnerId,
    conversation: ConversationId,
}

impl<'a> Deep<'a> {
    async fn new(h: &'a Harness, owner: OwnerId, conversation: ConversationId) -> Self {
        let store = h
            .store
            .authorize_supervisor(
                &h.token,
                ProductionSupervisorConfig {
                    provider: ProviderKind::Codex,
                    namespace: "fixture-host-results".into(),
                    supervisor_key: "fixture-host-results".into(),
                    takeover: ProductionTakeover::First,
                },
            )
            .await
            .unwrap();
        let session = store
            .ensure_role_bindings(&owner, &conversation)
            .await
            .unwrap()
            .deep;
        store
            .confirm_native_session(NativeSessionConfirmation {
                session_id: session.session_id,
                expected_generation: session.generation,
                native_session_id: "synthetic-host-results".into(),
                protocol_version: "codex-rpc-1".into(),
                source_event_key: "ready:host-results".into(),
            })
            .await
            .unwrap();
        // The host tool broker's service session.
        let secret = "cd".repeat(32);
        h.store
            .save_session("browser:fixture-owner", &owner)
            .await
            .unwrap();
        h.store
            .create_service_credential(
                "browser:fixture-owner",
                "synthetic-hash",
                "fixture",
                &secret,
            )
            .await
            .unwrap()
            .expect("service credential");
        h.store
            .exchange_service_session(&secret, SERVICE)
            .await
            .unwrap()
            .expect("service session");
        Self {
            h,
            store,
            owner,
            conversation,
        }
    }

    /// Admit one input; `source` makes it the host result of that run.
    async fn admit(&self, source: Option<&RunId>) {
        let operation = Uuid::new_v4();
        let input = MessageInput {
            client_message_id: format!("automatic-host-result-{operation}"),
            text: format!("{RESULT} {operation}. Synthetic tool output."),
        };
        self.h
            .store
            .admit_authenticated_attributed(
                source.map_or(self.h.token.as_str(), |_| SERVICE),
                &self.owner,
                &self.conversation,
                &input,
                None,
                source.map(|_| 0),
                source,
                source.map(|_| InputAuthor::V1Agent),
                None,
            )
            .await
            .unwrap();
    }

    /// Run the next input to an accepted answer.
    async fn answer(&self, text: &str) -> RunId {
        let session = self
            .store
            .ensure_role_bindings(&self.owner, &self.conversation)
            .await
            .unwrap()
            .deep;
        let claim = self
            .store
            .claim_next(
                &self.owner,
                &self.conversation,
                &session.session_id,
                Duration::from_secs(60),
            )
            .await
            .unwrap()
            .expect("a claimable input");
        let key = claim.message_id.to_string();
        let run = self
            .store
            .admit_run(&claim, &session.session_id, session.generation, &key)
            .await
            .unwrap();
        let DispatchClaimResult::Reserved(dispatch) = self
            .store
            .claim_provider_dispatch(&run, &format!("reserve:{key}"))
            .await
            .unwrap()
        else {
            panic!("fresh dispatch");
        };
        self.store.consume_execution(&dispatch).await.unwrap();
        let run = run.provider.run.clone();
        let mut completion = None;
        for (sequence, event) in [
            (1, ProviderEvent::Started),
            (2, ProviderEvent::Progress(text.into())),
            (3, ProviderEvent::CompletedProposal { synthetic: false }),
        ] {
            completion = Some(
                self.store
                    .append_provider_event(
                        &self.owner,
                        &dispatch.provider,
                        &ProviderEventInput {
                            run_id: run.run_id.clone(),
                            session_id: run.session_id.clone(),
                            lease_generation: run.lease_generation,
                            dispatch_fence: run.dispatch_fence,
                            sequence,
                            event,
                        },
                    )
                    .await
                    .unwrap(),
            );
        }
        let revision = self
            .h
            .store
            .execution_status(&self.owner, &self.conversation)
            .await
            .unwrap()
            .unwrap()
            .revision;
        self.h
            .store
            .accept_execution(
                &self.owner,
                &self.conversation,
                &ExecutionAcceptanceRequest {
                    run_id: run.run_id.clone(),
                    completion_event_id: completion.unwrap().event_id,
                    expected_revision: revision,
                    request_key: format!("accept:{key}"),
                },
            )
            .await
            .unwrap();
        run.run_id
    }

    /// Wait for a post created now: a producer pass after everything
    /// admitted so far. Returns every send's text.
    async fn settled(&self, marker: &str) -> Vec<String> {
        self.h
            .store
            .create_conversation_post(
                &self.h.token,
                &self.owner,
                &self.conversation,
                &ConversationPostRequest {
                    request_key: marker.into(),
                    author: ConversationPostAuthor::Coordinator,
                    label: None,
                    text: marker.into(),
                    provider: None,
                    model: None,
                    reasoning_effort: None,
                    include_needs_you_footer: false,
                },
            )
            .await
            .unwrap();
        wait_send_text(self.h, marker).await;
        sqlx::query_scalar("SELECT json_extract(action_json,'$.text') FROM whatsapp_sends")
            .fetch_all(&mut self.h.db().await)
            .await
            .unwrap()
    }
}

fn count(texts: &[String], needle: &str) -> usize {
    texts.iter().filter(|text| text.contains(needle)).count()
}

/// Insert a copy of `table`'s fixture row for another chat of the same
/// conversation.
async fn second_chat(h: &Harness, table: &str) {
    let mut db = h.db().await;
    let columns: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info(?)")
        .bind(table)
        .fetch_all(&mut db)
        .await
        .unwrap();
    let values: Vec<&str> = columns
        .iter()
        .map(|column| match column.as_str() {
            "binding_id" => "'fixture-second'",
            "chat_id" => "'fixture-second@g.us'",
            other => other,
        })
        .collect();
    sqlx::query(&format!(
        "INSERT INTO {table}({}) SELECT {} FROM {table} WHERE binding_id='{BINDING}'",
        columns.join(","),
        values.join(",")
    ))
    .execute(&mut db)
    .await
    .unwrap();
}

/// Through the real route selector: one fresh answer is sent once, the tool
/// output never, and nothing old after the cut, a restart or the first start
/// of a release that has task updates; an ambiguous chat gets nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_result_answer_reaches_its_one_chat_once_and_nothing_old_does() {
    let h = Harness::with_manifest_policy(true).await;
    h.select("legacy");
    h.start().await.shutdown().await;
    assert!(!h.pki.path(since::FILE).exists(), "Legacy records no start");
    let (_, owner, conversation) = h
        .store
        .whatsapp_egress_route_scope(BINDING)
        .await
        .unwrap()
        .expect("binding");
    let deep = Deep::new(
        &h,
        OwnerId(owner.parse().unwrap()),
        ConversationId(conversation.parse().unwrap()),
    )
    .await;
    deep.admit(None).await;
    let mut run = deep.answer("Question answered.").await;
    deep.admit(Some(&run)).await;
    run = deep.answer("Answer before the cut.").await;

    // The cut.
    h.select("core");
    let route = h.start().await;
    wait_authority(&route).await;
    deep.admit(Some(&run)).await;
    run = deep.answer("Fresh task answer.").await;
    let (effect, _) = wait_send_text(&h, "Fresh task answer.").await;
    assert!(
        effect.starts_with("whatsapp-egress:task_update:"),
        "{effect}"
    );
    let texts = deep.settled("marker-one").await;
    assert_eq!(count(&texts, "Fresh task answer."), 1);
    assert_eq!(count(&texts, "Answer before the cut."), 0);
    route.shutdown().await;

    // A restart sends what arrived meanwhile, and repeats nothing.
    deep.admit(Some(&run)).await;
    run = deep.answer("Answer during the restart.").await;
    let route = h.start().await;
    wait_authority(&route).await;
    wait_send_text(&h, "Answer during the restart.").await;
    let texts = deep.settled("marker-two").await;
    assert_eq!(count(&texts, "Fresh task answer."), 1);
    assert_eq!(count(&texts, "Answer during the restart."), 1);
    route.shutdown().await;

    // An older release under the Core route missed an answer and recorded no
    // start; the first start with task updates does not send it.
    deep.admit(Some(&run)).await;
    run = deep.answer("Answer an older release missed.").await;
    std::fs::remove_file(h.pki.path(since::FILE)).unwrap();
    for marker in ["marker-three", "marker-four"] {
        let route = h.start().await;
        wait_authority(&route).await;
        let texts = deep.settled(marker).await;
        assert_eq!(count(&texts, "Answer an older release missed."), 0);
        route.shutdown().await;
    }

    // A second enabled chat joins the conversation after the run: neither is
    // picked. (With two chats Core starts no new run: `chat_rules`.)
    deep.admit(Some(&run)).await;
    deep.answer("Answer for an unclear chat.").await;
    second_chat(&h, "whatsapp_ingress_bindings").await;
    second_chat(&h, "whatsapp_egress_bindings").await;
    let route = h.start().await;
    wait_authority(&route).await;
    let texts = deep.settled("marker-five").await;
    assert_eq!(count(&texts, "Answer for an unclear chat."), 0);
    for (text, times) in [
        ("Fresh task answer.", 1),
        ("Answer during the restart.", 1),
        ("Answer before the cut.", 0),
        (RESULT, 0),
        ("Synthetic tool output", 0),
    ] {
        assert_eq!(count(&texts, text), times, "{text}");
    }
    route.shutdown().await;
}
