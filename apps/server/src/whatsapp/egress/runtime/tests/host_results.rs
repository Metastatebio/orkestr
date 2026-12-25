//! 2026-12-23: a turn ended before its host tool result arrived, and the
//! answer of the turn that result started never reached the chat.
use super::*;
use orkestr_v2_application::runtime::{
    DispatchClaimResult, NativeSessionConfirmation, ProductionSupervisorConfig, ProductionTakeover,
    ProviderAdmission, ProviderEvent, ProviderEventInput, ProviderKind, RuntimeStore,
};
use orkestr_v2_contracts::{
    ConversationPostAuthor, ConversationPostRequest, EventId, ExecutionAcceptanceRequest,
    ExecutionControlRequest, InputAuthor, MessageInput, OwnerId, RunId,
};
use orkestr_v2_store_sqlite::history_import::timers::{
    input::TimerInputRequest, TimerClaimRequest, TimerEnableRequest, TimerImportRequest,
    TimerSchedule, TimerTarget,
};
use orkestr_v2_store_sqlite::{CutTurn, ProductionSupervisorStore, ReleasedContinuation};

/// The host tool broker's service session, and another service's.
const BROKER: &str = "browser:fixture-host-tools";
const OTHER: &str = "browser:fixture-other-service";
const RESULT: &str = "Host tool result for operation";
/// What the note tool sends: the chat rules line, the header and the note.
pub(super) const NOTE: &str =
    "[Chat rules v0123456789ab: before answering, read /synthetic.md]\n\n\
    [Note from thread Example (0123abcd), not typed by the owner]\n\nSynthetic note body.";

pub(super) struct Deep<'a> {
    h: &'a Harness,
    store: ProductionSupervisorStore,
    pub(super) owner: OwnerId,
    pub(super) conversation: ConversationId,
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
        h.store
            .save_session("browser:fixture-owner", &owner)
            .await
            .unwrap();
        for (session, label, secret) in [
            (BROKER, "orkestr-service/root-source/20261219", "cd"),
            (OTHER, "orkestr-service/v2-canary/20261217", "ef"),
        ] {
            let secret = secret.repeat(32);
            h.store
                .create_service_credential(
                    "browser:fixture-owner",
                    "synthetic-hash",
                    label,
                    &secret,
                )
                .await
                .unwrap()
                .expect("service credential");
            h.store
                .exchange_service_session(&secret, session)
                .await
                .unwrap()
                .expect("service session");
        }
        Self {
            h,
            store,
            owner,
            conversation,
        }
    }

    /// The owner's own question.
    pub(super) async fn ask(&self) {
        self.admit(&self.h.token, None, Uuid::new_v4()).await;
    }

    /// The broker's result of an operation that `source` asked for.
    pub(super) async fn result(&self, source: &RunId) {
        let operation = Uuid::new_v4();
        self.record(operation, source).await;
        self.admit(BROKER, Some(source), operation).await;
    }

    /// A note from another thread, sent through the owner's session.
    pub(super) async fn note(&self, text: &str) {
        let key = format!("peer-note-{}", Uuid::new_v4());
        self.agent_input(&key, text).await;
    }

    /// An occurrence of a timer of this conversation.
    async fn timer(&self) {
        let namespace = Uuid::new_v4();
        let schedule = TimerSchedule::Once {
            due_ms: 4_000_000_000_000,
        };
        let imported = self
            .h
            .store
            .import_dormant_timer_for(
                &self.h.token,
                &self.owner,
                &TimerImportRequest {
                    namespace,
                    source_namespace: "synthetic-timer-source".into(),
                    source_timer_id: "synthetic-once".into(),
                    source_enabled: true,
                    schedule,
                },
                &TimerTarget {
                    conversation_id: self.conversation.clone(),
                    label: "Synthetic check".into(),
                    source_thread_id: "synthetic-source".into(),
                },
            )
            .await
            .unwrap();
        let enable = TimerEnableRequest {
            namespace,
            expected_revision: imported.revision,
            request_key: "synthetic-enable".into(),
            conversation_id: self.conversation.clone(),
        };
        let enabled = self
            .h
            .store
            .enable_timer_input(&self.h.token, &self.owner, &enable, 1_000_000_000)
            .await
            .unwrap();
        let due_ms = enabled.next_due_ms.unwrap();
        let occurrence = TimerInputRequest {
            claim: TimerClaimRequest {
                namespace,
                generation: enabled.generation,
                request_key: "synthetic-occurrence".into(),
                due_ms,
            },
            text: "Synthetic timer input".into(),
        };
        self.h
            .store
            .admit_timer_input(&self.h.token, &self.owner, &occurrence, due_ms)
            .await
            .unwrap();
    }

    /// The owner's reply in the web UI to the newest input.
    async fn reply_to_newest(&self, text: &str) {
        let newest: String =
            sqlx::query_scalar("SELECT id FROM messages ORDER BY sequence DESC LIMIT 1")
                .fetch_one(&mut self.h.db().await)
                .await
                .unwrap();
        let request = serde_json::from_value(json!({
            "client_message_id": Uuid::new_v4(), "text": text,
            "reply_to": {"message_id": newest}, "author": "owner", "owner_input_source": "web_composer",
        }))
        .unwrap();
        self.h
            .store
            .admit_message_request(
                "browser:fixture-owner",
                &self.owner,
                &self.conversation,
                request,
                None,
            )
            .await
            .unwrap();
        let stored: String =
            sqlx::query_scalar("SELECT text FROM messages ORDER BY sequence DESC LIMIT 1")
                .fetch_one(&mut self.h.db().await)
                .await
                .unwrap();
        assert!(stored.starts_with("[Replying to "), "{stored}");
    }

    async fn agent_input(&self, key: &str, text: &str) {
        self.agent_input_from(&self.h.token, key, text).await;
    }

    async fn agent_input_from(&self, session: &str, key: &str, text: &str) {
        let input = MessageInput {
            client_message_id: key.into(),
            text: text.into(),
        };
        self.h
            .store
            .admit_authenticated_attributed(
                session,
                &self.owner,
                &self.conversation,
                &input,
                None,
                None,
                None,
                Some(InputAuthor::V1Agent),
                None,
            )
            .await
            .unwrap();
    }

    async fn admit(&self, session: &str, source: Option<&RunId>, operation: Uuid) {
        let input = MessageInput {
            client_message_id: format!("automatic-host-result-{operation}"),
            text: format!("{RESULT} {operation}. Synthetic tool output."),
        };
        self.h
            .store
            .admit_authenticated_attributed(
                session,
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

    /// Core's record of the operation; its execution window is left out.
    async fn record(&self, operation: Uuid, source: &RunId) {
        let mut db = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(self.h.pki.path("core.sqlite3"))
                .foreign_keys(false),
        )
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO managed_operations VALUES(?,?,?,'window',?,'session','context','incarnation',
             1,1,1,'evidence','root_request_submit','{}',1,'submitted',1)",
        )
        .bind(operation.to_string())
        .bind(self.owner.to_string())
        .bind(self.conversation.to_string())
        .bind(source.to_string())
        .execute(&mut db)
        .await
        .unwrap();
    }

    /// Dispatch the next input to its provider.
    async fn begin(&self) -> ProviderAdmission {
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
        self.report(&dispatch.provider, 1, ProviderEvent::Started)
            .await;
        dispatch.provider
    }

    async fn report(
        &self,
        provider: &ProviderAdmission,
        sequence: u64,
        event: ProviderEvent,
    ) -> EventId {
        let run = &provider.run;
        self.store
            .append_provider_event(
                &self.owner,
                provider,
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
            .unwrap()
            .event_id
    }

    /// A release stops the running turn.
    async fn cut_by_a_release(&self, provider: &ProviderAdmission) {
        self.stop(provider, "release-0123456789ab", true).await;
    }

    async fn stop(&self, provider: &ProviderAdmission, key: &str, holding: bool) {
        let run = &provider.run.run_id;
        let status = self
            .store
            .execution_run_status_authenticated(&self.h.token, &self.conversation, run)
            .await
            .unwrap()
            .unwrap();
        let (_, cancel) = self
            .store
            .stop_execution_control_authenticated_holding(
                &self.h.token,
                &self.conversation,
                &ExecutionControlRequest {
                    run_id: run.clone(),
                    expected_revision: status.revision,
                    expected_control_revision: status.control_revision,
                    request_key: format!("{key}-{run}"),
                },
                holding,
            )
            .await
            .unwrap();
        let mut stopped = provider.clone();
        stopped.run = cancel.new_fenced_admission;
        self.report(&stopped, 2, ProviderEvent::Stopped).await;
    }

    /// The process of the running turn went away and Core settled its run, as
    /// `settle_lapsed_runs_authenticated` leaves it.
    async fn lose(&self, provider: &ProviderAdmission) {
        let run = provider.run.run_id.to_string();
        let mut db = self.h.db().await;
        for statement in [
            "PRAGMA foreign_keys=OFF",
            "UPDATE production_runs SET state='cancelled',lease_deadline_ms=1 WHERE id=?1",
            "UPDATE session_bindings SET state='ready',generation=generation+1 WHERE id=(SELECT session_id FROM production_runs WHERE id=?1)",
            "INSERT INTO production_run_lapses SELECT id,'window',owner_id,conversation_id,'server','lease_expired_process_gone','running',event_id,lease_generation,dispatch_fence,1,binding_generation+1,2 FROM production_runs WHERE id=?1",
        ] {
            sqlx::query(statement)
                .bind(&run)
                .execute(&mut db)
                .await
                .unwrap();
        }
    }

    /// Run the next input to an accepted answer.
    pub(super) async fn answer(&self, text: &str) -> RunId {
        let provider = self.begin().await;
        let run = provider.run.clone();
        let key = run.run_id.to_string();
        self.report(&provider, 2, ProviderEvent::Progress(text.into()))
            .await;
        let done = ProviderEvent::CompletedProposal { synthetic: false };
        let completion = self.report(&provider, 3, done).await;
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
                    completion_event_id: completion,
                    expected_revision: revision,
                    request_key: format!("accept:{key}"),
                },
            )
            .await
            .unwrap();
        run.run_id
    }

    /// Wait for two posts, one after the other: a producer pass after
    /// everything admitted so far. The pass that sends the first may have read
    /// the messages before the last one was admitted; it reads the posts only
    /// once, so the second needs a pass of its own. Returns every send's text.
    async fn settled(&self, marker: &str) -> Vec<String> {
        self.post(&Uuid::new_v4().to_string()).await;
        self.post(marker).await;
        sqlx::query_scalar("SELECT json_extract(action_json,'$.text') FROM whatsapp_sends")
            .fetch_all(&mut self.h.db().await)
            .await
            .unwrap()
    }

    /// Wait for the send of a post created now.
    async fn post(&self, marker: &str) {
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

pub(super) async fn deep(h: &Harness) -> Deep<'_> {
    let (_, owner, conversation) = h
        .store
        .whatsapp_egress_route_scope(BINDING)
        .await
        .unwrap()
        .expect("binding");
    Deep::new(
        h,
        OwnerId(owner.parse().unwrap()),
        ConversationId(conversation.parse().unwrap()),
    )
    .await
}

/// A binding that was enrolled under Legacy and cut over to Core, with one
/// answered question.
async fn cut(h: &Harness) -> (WhatsAppRoute, Deep<'_>, RunId) {
    h.select("legacy");
    h.start().await.shutdown().await;
    let deep = deep(h).await;
    deep.ask().await;
    let run = deep.answer("Question answered.").await;
    h.select("core");
    let route = h.start().await;
    wait_authority(&route).await;
    (route, deep, run)
}

/// One fresh answer is sent once, the tool output never, and nothing old
/// after the cut, a restart or the first start of a release with these
/// answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_result_answer_is_sent_once_and_nothing_old_is() {
    let h = Harness::with_manifest_policy(true).await;
    h.select("legacy");
    let route = h.start().await;
    let deep = deep(&h).await;
    deep.ask().await;
    let mut run = deep.answer("Question answered.").await;
    deep.result(&run).await;
    run = deep.answer("Answer before the cut.").await;
    assert!(route.egress().is_none(), "Core sends nothing under Legacy");
    route.shutdown().await;
    assert!(!h.pki.path(since::FILE).exists());

    h.select("core");
    let route = h.start().await;
    wait_authority(&route).await;
    deep.result(&run).await;
    run = deep.answer("Fresh task answer.").await;
    let (effect, _) = wait_send_text(&h, "Fresh task answer.").await;
    assert!(
        effect.starts_with("whatsapp-egress:host_result_answer:"),
        "{effect}"
    );
    route.shutdown().await;

    // A restart sends what arrived meanwhile, and repeats nothing.
    deep.result(&run).await;
    run = deep.answer("Answer during the restart.").await;
    let route = h.start().await;
    wait_authority(&route).await;
    wait_send_text(&h, "Answer during the restart.").await;
    route.shutdown().await;

    // An older release under the Core route recorded no start. Starts that
    // fail before Core serves record none either, so the first one that
    // serves sends nothing it finds.
    std::fs::remove_file(h.pki.path(since::FILE)).unwrap();
    let options = || EgressOptions {
        credential: None,
        export_root: h.pki.path("exports"),
        home: h.pki.dir.clone(),
        app: None,
    };
    let path = h.pki.path("route.json");
    let started =
        WhatsAppRoute::start_with_egress(h.store.clone(), &path, LeafHandle::default(), options())
            .await;
    assert!(started.egress().is_none(), "no egress credential");
    started.shutdown().await;
    std::fs::rename(h.pki.path("core.key"), h.pki.path("away.key")).unwrap();
    let started = h.start().await;
    assert!(!started.listening(), "no listener key");
    started.shutdown().await;
    std::fs::rename(h.pki.path("away.key"), h.pki.path("core.key")).unwrap();
    assert!(!h.pki.path(since::FILE).exists());
    deep.result(&run).await;
    deep.answer("Answer an older release missed.").await;
    for marker in ["marker-one", "marker-two"] {
        let route = h.start().await;
        wait_authority(&route).await;
        let texts = deep.settled(marker).await;
        for (text, times) in [
            ("Fresh task answer.", 1),
            ("Answer during the restart.", 1),
            ("Answer before the cut.", 0),
            ("Answer an older release missed.", 0),
            (RESULT, 0),
            ("Synthetic tool output", 0),
        ] {
            assert_eq!(count(&texts, text), times, "{text}");
        }
        route.shutdown().await;
    }
}

/// A release cuts the turn of a host result. The chat keeps awaiting its
/// answer while nothing runs, and gets the answer of Core's continuation once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_answer_of_a_release_cut_turn_arrives_once_from_its_continuation() {
    let h = Harness::with_manifest_policy(true).await;
    let (route, deep, run) = cut(&h).await;
    deep.result(&run).await;
    let turn = deep.begin().await;
    deep.settled("marker-running").await;
    deep.cut_by_a_release(&turn).await;
    deep.settled("marker-cut").await;
    route.shutdown().await;
    let route = h.start().await;
    wait_authority(&route).await;
    deep.settled("marker-restarted").await;
    let grant = ReleasedContinuation {
        source_run_id: turn.run.run_id.clone(),
        provider_generation: 0,
    };
    let continued = h.store.continue_cut_turn(&grant).await.unwrap();
    assert!(matches!(continued, CutTurn::Continued(_)), "{continued:?}");
    deep.settled("marker-queued").await;
    deep.answer("Continued and done.").await;
    let (effect, _) = wait_send_text(&h, "Continued and done.").await;
    assert!(
        effect.starts_with("whatsapp-egress:host_result_answer:"),
        "{effect}"
    );
    let texts = deep.settled("marker-after").await;
    assert_eq!(count(&texts, "Continued and done."), 1);
    assert_eq!(count(&texts, "An Orkestr update stopped"), 0, "{texts:?}");
    route.shutdown().await;
}

/// The turn of a host result, a note or a timer lost its process. The chat
/// reads that once; until 2026-12-25 it read nothing. A Stop says nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_turn_that_no_person_asked_for_is_reported_once() {
    const NOTICE: &str = "The task was interrupted before it finished.";
    let h = Harness::with_manifest_policy(true).await;
    let (route, deep, run) = cut(&h).await;
    for (lost, (name, effect)) in [
        ("result", "whatsapp-egress:host_result_answer:"),
        ("note", "whatsapp-egress:host_result_answer:"),
        ("timer", "whatsapp-egress:timer_final:"),
    ]
    .into_iter()
    .enumerate()
    {
        match name {
            "result" => deep.result(&run).await,
            "note" => deep.note(NOTE).await,
            _ => deep.timer().await,
        }
        let turn = deep.begin().await;
        deep.lose(&turn).await;
        let texts = deep.settled(&format!("marker-{name}")).await;
        assert_eq!(count(&texts, NOTICE), lost + 1, "{name}: {texts:?}");
        let effects: Vec<String> = sqlx::query_scalar(
            "SELECT source_effect_id FROM whatsapp_sends WHERE instr(json_extract(action_json,'$.text'),?)>0 ORDER BY sequence",
        )
        .bind(NOTICE)
        .fetch_all(&mut h.db().await)
        .await
        .unwrap();
        assert!(effects[lost].starts_with(effect), "{name}: {effects:?}");
    }
    deep.note(NOTE).await;
    let stopped = deep.begin().await;
    deep.cut_by_a_release(&stopped).await;
    deep.settled("marker-stopped").await;
    route.shutdown().await;
    let route = h.start().await;
    wait_authority(&route).await;
    let texts = deep.settled("marker-restarted").await;
    assert_eq!(count(&texts, NOTICE), 3, "{texts:?}");
    route.shutdown().await;
}

/// The time limit stopped the turn of a person's message. The chat read that
/// it goes on, Core refused the continuation on every pass, and nothing more
/// came. Now the chat reads that it was interrupted, once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_whose_continuation_core_refuses_is_reported_once() {
    const NOTICE: &str = "The task was interrupted before it finished";
    let h = Harness::with_manifest_policy(true).await;
    let (route, deep, _) = cut(&h).await;
    super::queued::receive(&h, "time-limit-event-1", "A long task, please.").await;
    let turn = deep.begin().await;
    sqlx::query(
        "INSERT INTO execution_windows(id,owner_id,conversation_id,generation,state,
           input_message_id,input_event_id,opened_at_ms,work_deadline_ms,expires_at_ms)
         SELECT 'window',owner_id,conversation_id,1,'closed',message_id,event_id,
           unixepoch()*1000-900000,unixepoch()*1000-1000,unixepoch()*1000+29000
         FROM production_runs WHERE id=?",
    )
    .bind(turn.run.run_id.to_string())
    .execute(&mut h.db().await)
    .await
    .unwrap();
    deep.stop(&turn, "execution-window-work-deadline", false)
        .await;
    wait_send_text(&h, "reached its time limit").await;
    wait_send_text(&h, NOTICE).await;
    route.shutdown().await;
    let route = h.start().await;
    wait_authority(&route).await;
    let texts = deep.settled("marker-restarted").await;
    assert_eq!(count(&texts, NOTICE), 1, "{texts:?}");
    assert_eq!(count(&texts, "reached its time limit"), 1, "{texts:?}");
    route.shutdown().await;
}

/// Only the broker's own service and an operation Core recorded qualify, and
/// only for the conversation's one enabled chat.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_service_or_an_unclear_chat_gets_no_host_result_answer() {
    let h = Harness::with_manifest_policy(true).await;
    let (route, deep, mut run) = cut(&h).await;
    let operation = Uuid::new_v4();
    deep.record(operation, &run).await;
    deep.admit(OTHER, Some(&run), operation).await;
    run = deep.answer("Answer to another service.").await;
    deep.admit(BROKER, Some(&run), Uuid::new_v4()).await;
    run = deep.answer("Answer without an operation.").await;
    let texts = deep.settled("marker-one").await;
    assert_eq!(count(&texts, "Answer "), 0, "{texts:?}");
    route.shutdown().await;

    // A second enabled chat joins after the run: neither is picked. (With
    // two chats Core starts no new run: `chat_rules`.)
    deep.result(&run).await;
    deep.answer("Answer for an unclear chat.").await;
    second_chat(&h, "whatsapp_ingress_bindings").await;
    second_chat(&h, "whatsapp_egress_bindings").await;
    let route = h.start().await;
    wait_authority(&route).await;
    let texts = deep.settled("marker-two").await;
    assert_eq!(count(&texts, "Answer "), 0, "{texts:?}");
    route.shutdown().await;
}

/// The answer to a note is sent once, the note itself never, and nothing for
/// a silent answer, an input that is no note or a note from before the start.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_note_answer_is_sent_once_and_nothing_else_is() {
    let h = Harness::with_manifest_policy(true).await;
    let (route, deep, _) = cut(&h).await;
    deep.note(NOTE).await;
    deep.answer("Answer to the first note.").await;
    let (effect, _) = wait_send_text(&h, "Answer to the first note.").await;
    assert!(
        effect.starts_with("whatsapp-egress:host_result_answer:"),
        "{effect}"
    );
    deep.note("[Peer note pn-example]\n\nSynthetic note body.")
        .await;
    deep.answer("Answer to the second note.").await;
    wait_send_text(&h, "Answer to the second note.").await;
    deep.note(NOTE).await;
    deep.answer("NO_REPLY").await;
    deep.agent_input("canary:1", NOTE).await;
    deep.answer("Answer to another agent.").await;
    deep.note("No header. [Note from thread Example] Synthetic note body.")
        .await;
    deep.answer("Answer without a header.").await;
    // A local input comes through a service's session.
    deep.agent_input_from(OTHER, "peer-note-local", NOTE).await;
    deep.answer("Answer to a local input.").await;
    // A participant can write the header. It stays an ordinary message.
    super::queued::receive(&h, "faked-event-1", NOTE).await;
    deep.answer("Answer to a person.").await;
    let (effect, _) = wait_send_text(&h, "Answer to a person.").await;
    assert!(
        effect.starts_with("whatsapp-egress:reply_final:"),
        "{effect}"
    );
    deep.settled("before-the-restart").await;
    route.shutdown().await;

    // What arrived while Core was away is sent; an earlier release's is not.
    deep.note(NOTE).await;
    deep.answer("Answer during the restart.").await;
    let route = h.start().await;
    wait_authority(&route).await;
    wait_send_text(&h, "Answer during the restart.").await;
    route.shutdown().await;
    std::fs::remove_file(h.pki.path(since::NOTES)).unwrap();
    deep.note(NOTE).await;
    deep.answer("Answer an older release missed.").await;
    let route = h.start().await;
    wait_authority(&route).await;
    let texts = deep.settled("after-the-restart").await;
    for (text, times) in [
        ("Answer to the first note.", 1),
        ("Answer to the second note.", 1),
        ("Answer to a person.", 1),
        ("Answer during the restart.", 1),
        ("Answer to another agent.", 0),
        ("Answer without a header.", 0),
        ("Answer to a local input.", 0),
        ("Answer an older release missed.", 0),
        ("Synthetic note body", 0),
        ("Noted", 0),
        ("NO_REPLY", 0),
    ] {
        assert_eq!(count(&texts, text), times, "{text}: {texts:?}");
    }
    route.shutdown().await;
}

/// The owner's reply to a message the chat never saw goes out without its
/// excerpt; a reply to an own question keeps it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_to_an_internal_message_keeps_its_excerpt_out() {
    let h = Harness::with_manifest_policy(true).await;
    let (route, deep, run) = cut(&h).await;
    deep.note(NOTE).await;
    deep.reply_to_newest("Reply to the note.").await;
    deep.result(&run).await;
    deep.reply_to_newest("Reply to the result.").await;
    deep.reply_to_newest("Reply to my reply.").await;
    let texts = deep.settled("after-the-replies").await;
    for (text, times) in [
        ("Reply to the note.", 1),
        // The mirror, and the excerpt of the reply to it.
        ("Reply to the result.", 2),
        ("Reply to my reply.", 1),
        ("[Replying to ", 1),
        ("Synthetic note body", 0),
        ("Note from thread", 0),
        ("Synthetic tool output", 0),
        (RESULT, 0),
    ] {
        assert_eq!(count(&texts, text), times, "{text}: {texts:?}");
    }
    route.shutdown().await;
}

/// A queued answer is checked again right before it would leave.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_queued_host_result_answer_is_refused_once_it_no_longer_qualifies() {
    for lapse in ["damaged", "too_early", "too_old", "second_chat", "none"] {
        let h = Harness::with_manifest_policy(true).await;
        let (route, deep, run) = cut(&h).await;
        deep.result(&run).await;
        deep.answer("Queued task answer.").await;
        wait_send_text(&h, "Queued task answer.").await;
        route.shutdown().await;
        let since = h.pki.path(since::FILE);
        match lapse {
            "damaged" => std::fs::write(&since, "orkestr").unwrap(),
            "too_early" => std::fs::remove_file(&since).unwrap(),
            "too_old" => {
                sqlx::query(
                    "UPDATE events SET occurred_at=strftime('%Y-%m-%dT%H:%M:%fZ','now','-301 minutes')
                     WHERE message_id=(SELECT id FROM messages WHERE request_key LIKE 'automatic-host-result-%'
                                       ORDER BY sequence DESC LIMIT 1)",
                )
                .execute(&mut h.db().await)
                .await
                .unwrap();
                std::fs::remove_file(&since).unwrap();
                since::read_or_record(&h.pki.dir, since::FILE, CUT, 1).unwrap();
            }
            "second_chat" => {
                second_chat(&h, "whatsapp_ingress_bindings").await;
                second_chat(&h, "whatsapp_egress_bindings").await;
            }
            _ => {}
        }
        let route = h.start().await;
        wait_authority(&route).await;
        let (mut leaf, _) = h.connect().await;
        // The age of the result is no reason: its task may have taken hours.
        if matches!(lapse, "none" | "too_old") {
            let send = next_send(&mut leaf).await;
            assert!(send.to_string().contains("Queued task answer."), "{send}");
        } else {
            until(&h, "refused", 1).await;
            quiet(&mut leaf, 600).await;
        }
        drop(leaf);
        route.shutdown().await;
    }
}

/// Tasks that end more than five hours after their message, with Core
/// restarted in between: a person's message, a web question and a host tool
/// result. Each answer still reaches the chat, once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_after_more_than_five_hours_still_arrives() {
    let h = Harness::with_manifest_policy(true).await;
    let (route, deep, _) = cut(&h).await;
    super::queued::receive(&h, "late-event-1", "How long does it take?").await;
    // The runs below are admitted by hand, without an execution window.
    sqlx::query("DELETE FROM execution_window_queue")
        .execute(&mut h.db().await)
        .await
        .unwrap();
    deep.ask().await;
    deep.settled("both-awaited").await;
    let age = || async {
        for sql in [
            "UPDATE events SET occurred_at=strftime('%Y-%m-%dT%H:%M:%fZ','now','-361 minutes')
             WHERE kind='message_accepted' OR id IN (SELECT event_id FROM production_acceptances)",
            "UPDATE whatsapp_sends SET created_ms=created_ms-21660000",
        ] {
            sqlx::query(sql).execute(&mut h.db().await).await.unwrap();
        }
    };
    age().await;
    route.shutdown().await;
    std::fs::remove_file(h.pki.path(since::FILE)).unwrap();
    since::read_or_record(&h.pki.dir, since::FILE, CUT, 1).unwrap();
    // An answer accepted right before Core went down for hours was never queued.
    deep.answer("Late answer 1.").await;
    age().await;
    let route = h.start().await;
    wait_authority(&route).await;
    wait_send_text(&h, "Late answer 1.").await;
    deep.settled("restarted").await;
    let run = deep.answer("Late answer 2.").await;
    wait_send_text(&h, "Late answer 2.").await;
    deep.result(&run).await;
    age().await;
    route.shutdown().await;
    let route = h.start().await;
    wait_authority(&route).await;
    deep.settled("restarted-again").await;
    // The same for the answer to a host tool result.
    route.shutdown().await;
    deep.answer("Late answer 3.").await;
    age().await;
    let route = h.start().await;
    wait_authority(&route).await;
    wait_send_text(&h, "Late answer 3.").await;
    // Nothing is sent again by the next start.
    route.shutdown().await;
    let route = h.start().await;
    wait_authority(&route).await;
    let texts = deep.settled("all-answered").await;
    for n in 1..=3 {
        assert_eq!(count(&texts, &format!("Late answer {n}.")), 1, "{texts:?}");
    }
    route.shutdown().await;
}

/// 2026-12-25: 119 results that had joined other turns were awaited while the
/// chat's window stayed open, and an answer behind them waited four hours.
/// Neither messages without a turn of their own nor silent answers hold back
/// the answer that comes after them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_behind_many_joined_or_silent_ones_arrives_at_once() {
    let h = Harness::with_manifest_policy(true).await;
    let (route, deep, mut run) = cut(&h).await;
    sqlx::query(
        "INSERT INTO execution_windows(id,owner_id,conversation_id,generation,state,
           input_message_id,input_event_id,opened_at_ms,work_deadline_ms,expires_at_ms)
         SELECT 'window',owner_id,conversation_id,1,'active',message_id,id,unixepoch()*1000,
           unixepoch()*1000+900000,unixepoch()*1000+930000
         FROM events WHERE kind='message_accepted' LIMIT 1",
    )
    .execute(&mut h.db().await)
    .await
    .unwrap();
    for _ in 0..12 {
        deep.result(&run).await;
    }
    sqlx::query("UPDATE reasoning_inbox SET state='consumed' WHERE state='queued'")
        .execute(&mut h.db().await)
        .await
        .unwrap();
    deep.settled("joined").await;
    deep.result(&run).await;
    run = deep.answer("Answer behind the joined.").await;
    wait_send_text(&h, "Answer behind the joined.").await;
    route.shutdown().await;
    // An open window alone would bring the next pass soon.
    sqlx::query("UPDATE execution_windows SET state='closed'")
        .execute(&mut h.db().await)
        .await
        .unwrap();

    for _ in 0..12 {
        deep.result(&run).await;
        run = deep.answer("NO_REPLY").await;
    }
    deep.result(&run).await;
    deep.answer("Answer behind the silent.").await;
    let route = h.start().await;
    wait_authority(&route).await;
    wait_send_text(&h, "Answer behind the silent.").await;
    let texts = deep.settled("all-sent").await;
    for text in ["Answer behind the joined.", "Answer behind the silent."] {
        assert_eq!(count(&texts, text), 1, "{texts:?}");
    }
    assert_eq!(count(&texts, "NO_REPLY"), 0, "{texts:?}");
    route.shutdown().await;
}

/// Back to Legacy: the sent answer is sealed as sent, the queued one as
/// suppressed, and the seal is complete.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handback_seals_host_result_answers_without_leaving_one_pending() {
    let h = Harness::with_manifest_policy(true).await;
    let (route, deep, mut run) = cut(&h).await;
    let (mut leaf, _) = h.connect().await;
    deep.result(&run).await;
    run = deep.answer("Sent task answer.").await;
    let send = next_send(&mut leaf).await;
    report(&mut leaf, accepted(&send, "true_fixture_H1")).await;
    until(&h, "accepted", 1).await;
    drop(leaf);
    deep.result(&run).await;
    deep.answer("Queued task answer.").await;
    wait_send_text(&h, "Queued task answer.").await;
    route.shutdown().await;

    assert!(h.pki.path(since::FILE).exists());
    h.select("legacy");
    let legacy = h.start().await;
    assert!(
        !h.pki.path(since::FILE).exists(),
        "the next cut records its own start"
    );
    let inventory = sealed(&h).await.expect("sealed");
    assert_eq!(inventory.receipts.len(), 2);
    let mut dispositions: Vec<_> = inventory.receipts.iter().map(|r| &r.disposition).collect();
    dispositions.sort_by_key(|d| matches!(d, ExportDisposition::Silent { .. }));
    assert!(
        matches!(dispositions[0], ExportDisposition::Sent { provider_ids, .. }
            if provider_ids == &["true_fixture_H1"]),
        "{dispositions:?}"
    );
    assert!(
        matches!(dispositions[1], ExportDisposition::Silent { cause, .. }
            if cause == "core_only_answer"),
        "{dispositions:?}"
    );
    legacy.shutdown().await;
}

/// An authority without a granted route serves nothing and records no start;
/// the first granted route does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_without_a_granted_route_records_no_start() {
    let h = Harness::with_manifest_policy(true).await;
    let route = h.start().await;
    let shared = route.egress().expect("egress").shared().clone();
    wait_authority(&route).await;
    let bindings = shared.bindings();
    route.shutdown().await;
    std::fs::remove_file(h.pki.path(since::FILE)).unwrap();

    let conversation = bindings[BINDING].clone();
    let restarted = EgressShared::new(
        ACCOUNT,
        shared.fence().to_owned(),
        CUT,
        h.pki.path("exports"),
        h.pki.dir.clone(),
        BTreeMap::from([("not-enrolled".to_owned(), conversation.clone())]),
    );
    let bound = h
        .store
        .authorize_whatsapp_egress_supervisor(&h.token)
        .await
        .unwrap();
    let authority = Arc::new(EgressAuthority::bind(bound, h.token.clone(), &restarted).await);
    assert_eq!(authority.route_count(), 0);
    restarted.install(Some(authority));
    assert_eq!(restarted.answers_since(), Default::default());
    assert!(!h.pki.path(since::FILE).exists());

    restarted.add_binding(BINDING, conversation).await.unwrap();
    let since = restarted.answers_since();
    assert!(since.host_results.is_some() && since.notes.is_some());
    assert!(h.pki.path(since::FILE).exists());
}
