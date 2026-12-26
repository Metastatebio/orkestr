//! Controller queue, restart sweep and exactly-once dispatch. No manager runs:
//! a dispatched window's transport fails closed, which must never re-dispatch.
use super::*;
use crate::{
    beta_config::BetaConfig,
    window_runtime::{
        controller::WindowOutcome, handles::Handles, initial::InitialAuthority,
        manager_client::ManagerClient,
    },
};
use orkestr_v2_application::{
    runtime::{ProductionSupervisorConfig, ProductionTakeover, ProviderKind},
    IntakeStore,
};
use orkestr_v2_contracts::{
    ConversationId, ConversationInput, ExecutionWindowLimits, MessageInput, OwnerId,
    QueuedWindowState,
};
use orkestr_v2_store_sqlite::Store;
use sqlx::Connection;
use uuid::Uuid;

const BROWSER: &str = "synthetic-browser";

#[tokio::test]
async fn repeated_admission_refusals_keep_the_same_intent_across_restart() {
    let f = fixture().await;
    let waiting = f.conversation("refused").await;
    // An existing live pre-window supervisor makes a new bootstrap refuse.
    f.store
        .bootstrap_execution_window_authenticated(
            BROWSER,
            &waiting,
            ProductionSupervisorConfig {
                provider: ProviderKind::Codex,
                namespace: "existing-context".into(),
                supervisor_key: "existing-key".into(),
                takeover: ProductionTakeover::First,
            },
        )
        .await
        .unwrap();
    let request = f.request(&waiting, "retry-same-event").await;
    let original = f
        .store
        .enqueue_execution_window_authenticated(BROWSER, &waiting, &request)
        .await
        .unwrap();
    let controller = f.controller(8);
    let key = request.input_event_id.to_string();
    for attempt in 1..=5 {
        if let Some(retry) = controller.queue.failures.lock().unwrap().get_mut(&key) {
            retry.1 = Instant::now();
        }
        controller.drain_locked(BROWSER).await;
        let rows = f
            .store
            .execution_window_queue_authenticated(BROWSER, Some(&waiting))
            .await
            .unwrap();
        assert_eq!(
            rows,
            vec![original.clone()],
            "attempt {attempt} must retain exact durable intent"
        );
        assert!(!controller.queue.retry_due(&key), "a refusal must back off");
        assert_eq!(f.windows(&waiting).await, 0);
    }
    controller.queue.close().await;
    let reopened = Store::open(&f.root.join("core.sqlite3")).await.unwrap();
    assert_eq!(
        reopened
            .execution_window_queue_authenticated(BROWSER, Some(&waiting))
            .await
            .unwrap(),
        vec![original]
    );
}

#[tokio::test]
async fn an_unreadable_store_keeps_the_queued_input_and_its_order() {
    let f = fixture().await;
    let waiting = f.conversation("unreadable").await;
    let head = f.request(&waiting, "first").await;
    let next = f.request(&waiting, "second").await;
    let mut queued = Vec::new();
    for request in [&head, &next] {
        queued.push(
            f.store
                .enqueue_execution_window_authenticated(BROWSER, &waiting, request)
                .await
                .unwrap(),
        );
    }
    let mut db = sqlx::SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new().filename(f.root.join("core.sqlite3")),
    )
    .await
    .unwrap();
    sqlx::query("ALTER TABLE source_admission_fences RENAME TO unreadable_fences")
        .execute(&mut db)
        .await
        .unwrap();
    assert!(matches!(
        f.store
            .inspect_execution_window_request_authenticated(BROWSER, &waiting, &head)
            .await,
        Err(RuntimeStoreError::Unavailable)
    ));
    let controller = f.controller(8);
    for _ in 0..3 {
        controller.drain_locked(BROWSER).await;
        let rows = f
            .store
            .execution_window_queue_authenticated(BROWSER, Some(&waiting))
            .await
            .unwrap();
        assert_eq!(rows, queued);
        assert_eq!(f.windows(&waiting).await, 0);
    }
    sqlx::query("ALTER TABLE unreadable_fences RENAME TO source_admission_fences")
        .execute(&mut db)
        .await
        .unwrap();
    controller.drain_locked(BROWSER).await;
    let sent = f
        .store
        .queued_execution_window_authenticated(BROWSER, &waiting, &head)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sent.state, QueuedWindowState::Dispatched);
    assert_eq!(sent.request_key, queued[0].request_key);
    assert_eq!(f.windows(&waiting).await, 1);
}

#[test]
fn retry_is_bounded_and_another_event_does_not_inherit_backoff() {
    let queue = QueueState::default();
    for count in 1..=20 {
        assert_eq!(queue.failed("event-one"), count);
        let retry = queue.failures.lock().unwrap()["event-one"];
        assert!(retry.1.saturating_duration_since(Instant::now()) <= RETRY_MAX);
    }
    assert!(!queue.retry_due("event-one"));
    assert!(queue.retry_due("event-two"));
    queue.settled("event-one");
    assert!(queue.retry_due("event-one"));
}

#[test]
fn a_producer_wake_survives_an_older_empty_scan() {
    let queue = QueueState::default();
    let was_pending = queue.begin_scan();
    assert!(was_pending);
    assert!(!queue.pending.load(Ordering::Acquire));
    queue.wake();
    queue.keep_scanning(was_pending, false);
    assert!(queue.pending.load(Ordering::Acquire));
}

struct Fixture {
    root: std::path::PathBuf,
    store: Store,
    owner: OwnerId,
    home: ConversationId,
}

async fn fixture() -> Fixture {
    let root = std::path::PathBuf::from(std::env::var_os("ORKESTR_V2_HOME").unwrap())
        .join(format!("window-dispatch-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let store = Store::open(&root.join("core.sqlite3")).await.unwrap();
    let home = store.setup("owner", "synthetic-hash").await.unwrap();
    let owner = store.credentials("owner").await.unwrap().unwrap().0;
    store.save_session(BROWSER, &owner).await.unwrap();
    Fixture {
        root,
        store,
        owner,
        home,
    }
}

impl Fixture {
    fn controller(&self, capacity: u32) -> Controller {
        self.controller_at(capacity, self.root.join("absent-manager.sock"))
    }
    fn controller_at(&self, capacity: u32, manager_socket: std::path::PathBuf) -> Controller {
        let config: BetaConfig = serde_json::from_value(serde_json::json!({
            "schema_version":1,"owner_id":self.owner,"conversation_id":self.home,
            "manager_socket":manager_socket,"launcher":"/opt/synthetic/launcher",
            "launcher_sha256":"a".repeat(64),"workspace":"/srv/synthetic/workspace",
            "namespace":"synthetic-native","supervisor_key":"synthetic-supervisor",
            "max_active_windows":capacity
        }))
        .unwrap();
        let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
        let parent = stat.rsplit_once(')').unwrap().1.split_whitespace().nth(1);
        let manager = ManagerClient::new(
            config.manager_socket.clone(),
            self.owner.clone(),
            self.home.clone(),
            parent.unwrap().parse().unwrap(),
        )
        .unwrap();
        Controller::new(
            config.clone(),
            self.root.clone(),
            self.store.clone(),
            Arc::new(InitialAuthority::new(&config).unwrap()),
            Handles::new(self.owner.clone(), self.home.clone()).unwrap(),
            manager,
        )
        .unwrap()
    }
    async fn conversation(&self, name: &str) -> ConversationId {
        self.store
            .create_conversation_authenticated(
                BROWSER,
                &ConversationInput {
                    client_request_id: format!("create-{name}"),
                    name: name.into(),
                },
            )
            .await
            .unwrap()
            .0
            .conversation_id
    }
    async fn request(&self, conversation: &ConversationId, key: &str) -> ExecutionWindowRequest {
        let receipt = self
            .store
            .admit(
                &self.owner,
                conversation,
                &MessageInput {
                    client_message_id: key.into(),
                    text: "synthetic input".into(),
                },
            )
            .await
            .unwrap()
            .receipt;
        ExecutionWindowRequest {
            request_key: format!("window-{key}"),
            input_message_id: receipt.message_id,
            input_event_id: receipt.event_id,
            input_request_key: key.into(),
            expected_generation: 0,
            window_id: None,
            predecessor_window_id: None,
        }
    }
    /// A live window opened by "another process": Core rows only, no local task.
    async fn occupy(&self, conversation: &ConversationId, name: &str) -> ExecutionWindowStatus {
        self.store
            .bootstrap_execution_window_authenticated(
                BROWSER,
                conversation,
                ProductionSupervisorConfig {
                    provider: ProviderKind::Codex,
                    namespace: format!("synthetic-{name}"),
                    supervisor_key: format!("synthetic-{name}-supervisor"),
                    takeover: ProductionTakeover::First,
                },
            )
            .await
            .unwrap();
        let request = self.request(conversation, &format!("{name}-live")).await;
        self.store
            .admit_execution_window_capped_authenticated(BROWSER, conversation, &request, 8)
            .await
            .unwrap()
            .status
    }
    async fn windows(&self, conversation: &ConversationId) -> usize {
        let status = self
            .store
            .execution_window_status_authenticated(BROWSER, conversation)
            .await
            .unwrap();
        status.map_or(0, |status| status.generation as usize)
    }
}

#[cfg(target_os = "linux")]
#[path = "native_attach_admission_tests.rs"]
mod native_attach_admission_tests;
#[path = "provider_routing_admission_tests.rs"]
mod provider_routing_admission_tests;

const ACCOUNT: &str = "synthetic-account";

impl Fixture {
    /// Core's ownership of the WhatsApp account the session is lent for.
    async fn whatsapp_owner(&self, owner: &str) {
        let mut db = sqlx::SqliteConnection::connect_with(
            &sqlx::sqlite::SqliteConnectOptions::new()
                .filename(self.root.join("core.sqlite3"))
                .foreign_keys(false),
        )
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO whatsapp_sender_accounts(account_id,epoch,owner_kind,state)
             VALUES(?1,0,?2,'inactive')
             ON CONFLICT(account_id) DO UPDATE SET owner_kind=?2",
        )
        .bind(ACCOUNT)
        .bind(owner)
        .execute(&mut db)
        .await
        .unwrap();
    }
    /// A hook that hands the account back at its `nth` call.
    fn hands_back_at(&self, nth: usize) -> Box<dyn Fn() + Send> {
        let (path, calls) = (
            self.root.join("core.sqlite3"),
            std::sync::atomic::AtomicUsize::new(0),
        );
        Box::new(move || {
            if calls.fetch_add(1, Ordering::Relaxed) != nth {
                return;
            }
            let done = std::process::Command::new("python3")
                .args(["-I", "-S", "-B", "-c",
                    "import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); c.execute(\"UPDATE whatsapp_sender_accounts SET owner_kind='legacy'\"); c.commit()"])
                .arg(&path)
                .status()
                .unwrap();
            assert!(done.success());
        })
    }
    /// The input was retired after its intent was queued.
    async fn retired(&self, request: &ExecutionWindowRequest) {
        let mut db = sqlx::SqliteConnection::connect_with(
            &sqlx::sqlite::SqliteConnectOptions::new().filename(self.root.join("core.sqlite3")),
        )
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO owner_input_retirements(id,owner_id,conversation_id,message_id,event_id,
                 scope_sequence,request_key,reason,retired_at_ms,receipt_json)
             SELECT ?1,m.owner_id,i.conversation_id,i.message_id,i.event_id,i.sequence,
                 'synthetic-retirement','synthetic',1,'{}'
             FROM reasoning_inbox i JOIN messages m ON m.id=i.message_id WHERE i.event_id=?2",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(request.input_event_id.to_string())
        .execute(&mut db)
        .await
        .unwrap();
        let changed = sqlx::query("UPDATE reasoning_inbox SET state='retired' WHERE event_id=?")
            .bind(request.input_event_id.to_string())
            .execute(&mut db)
            .await
            .unwrap()
            .rows_affected();
        assert_eq!(changed, 1);
        db.close().await.unwrap();
    }
    /// A queued intent nobody announces to the dispatcher.
    async fn queue(&self, conversation: &ConversationId, key: &str) -> ExecutionWindowRequest {
        let request = self.request(conversation, key).await;
        self.store
            .enqueue_execution_window_authenticated(BROWSER, conversation, &request)
            .await
            .unwrap();
        request
    }
    async fn opens(&self, conversation: &ConversationId, within: Duration) -> bool {
        tokio::time::timeout(within, async {
            while self.windows(conversation).await == 0 {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .is_ok()
    }
}

/// Nobody is signed in and the producer wakes nobody: the credential lent to
/// the dispatcher and its pass without a wake still start the input.
#[tokio::test]
async fn a_lent_credential_starts_an_intent_nobody_announced() {
    let f = fixture().await;
    f.whatsapp_owner("core").await;
    let waiting = f.conversation("unannounced").await;
    let controller = Arc::new(f.controller(8));
    controller.start_dispatcher();
    controller.lend_dispatch_credential(BROWSER, ACCOUNT);
    tokio::time::timeout(Duration::from_secs(5), async {
        while controller.queue.pending.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the first pass finds an empty queue");
    f.queue(&waiting, "unannounced").await;
    assert!(f.opens(&waiting, IDLE_PASS + Duration::from_secs(4)).await);
    controller.queue.close().await;
    assert!(controller.dispatch_credential().await.is_none());
}

#[tokio::test]
async fn a_lent_session_is_never_a_fallback_and_never_lent_after_a_refusal() {
    let f = fixture().await;
    f.whatsapp_owner("core").await;
    let controller = f.controller(8);
    let current = || controller.dispatch_credential();
    controller.lend_dispatch_credential("machine", ACCOUNT);
    assert_eq!(current().await.as_deref(), Some("machine"));
    // The egress service's own calls carry the same session.
    controller.wake_source_continuation("machine");
    controller.take_back_dispatch_credential();
    assert_eq!(current().await, None, "taken back, and no fallback");
    controller.lend_dispatch_credential("machine", ACCOUNT);
    assert_eq!(current().await.as_deref(), Some("machine"));
    controller.refuse_dispatch_credential("machine");
    controller.lend_dispatch_credential("machine", ACCOUNT);
    controller.wake_source_continuation("machine");
    assert_eq!(current().await, None, "refused for good");
    controller.queue.remember("browser");
    assert_eq!(current().await.as_deref(), Some("browser"));
    controller.lend_dispatch_credential("replacement", ACCOUNT);
    assert_eq!(current().await.as_deref(), Some("replacement"));
    f.whatsapp_owner("legacy").await;
    assert_eq!(current().await.as_deref(), Some("browser"), "handed back");
}

/// Core refuses the lent session: the signed-in browser's session starts the
/// input instead.
#[tokio::test]
async fn a_refused_lent_credential_falls_back_to_the_browser_session() {
    let f = fixture().await;
    f.whatsapp_owner("core").await;
    let waiting = f.conversation("fallback").await;
    f.queue(&waiting, "fallback").await;
    let controller = Arc::new(f.controller(8));
    controller.queue.remember(BROWSER);
    controller.lend_dispatch_credential("revoked-machine-session", ACCOUNT);
    controller.start_dispatcher();
    assert!(f.opens(&waiting, Duration::from_secs(4)).await);
    controller.queue.close().await;
}

/// A handback committed during a pass stops the lent session's admissions.
#[tokio::test]
async fn a_handback_during_a_pass_admits_nothing_more() {
    let f = fixture().await;
    f.whatsapp_owner("core").await;
    let waiting = f.conversation("handed-back").await;
    f.queue(&waiting, "handed-back").await;
    let controller = f.controller(8);
    controller.lend_dispatch_credential(BROWSER, ACCOUNT);
    *controller.queue.before_write.lock().unwrap() = Some(f.hands_back_at(0));
    controller.dispatch_once().await;
    assert_eq!(f.windows(&waiting).await, 0);
    controller.queue.close().await;
}

/// A handback between two withdrawals keeps the second row.
#[tokio::test]
async fn a_handback_between_two_withdrawals_keeps_the_second_row() {
    let f = fixture().await;
    f.whatsapp_owner("core").await;
    let mut rows = Vec::new();
    for name in ["withdraw-first", "withdraw-second"] {
        let chat = f.conversation(name).await;
        let request = f.queue(&chat, name).await;
        f.retired(&request).await;
        rows.push((chat, request));
    }
    let controller = f.controller(8);
    controller.lend_dispatch_credential(BROWSER, ACCOUNT);
    *controller.queue.before_write.lock().unwrap() = Some(f.hands_back_at(1));
    controller.dispatch_once().await;
    let mut states = Vec::new();
    for (chat, request) in &rows {
        let row = f
            .store
            .queued_execution_window_authenticated(BROWSER, chat, request)
            .await
            .unwrap()
            .unwrap();
        states.push(row.state);
    }
    assert_eq!(
        states,
        [QueuedWindowState::Withdrawn, QueuedWindowState::Queued]
    );
    controller.queue.close().await;
}

/// A pass keeps the session it began with. Once another one is lent, the first
/// is still known as lent, and a refusal is remembered across the change.
#[tokio::test]
async fn a_replaced_loan_stays_lent_on_record_and_refused() {
    let f = fixture().await;
    f.whatsapp_owner("core").await;
    let controller = f.controller(8);
    controller.lend_dispatch_credential("first", ACCOUNT);
    assert!(controller.still_lent("first").await);
    controller.lend_dispatch_credential("second", ACCOUNT);
    assert!(!controller.still_lent("first").await);
    assert!(controller.still_lent("second").await);
    controller.queue.remember("first");
    controller.refuse_dispatch_credential("first");
    controller.lend_dispatch_credential("first", ACCOUNT);
    assert_eq!(controller.dispatch_credential().await, None);
    controller.lend_dispatch_credential("second", ACCOUNT);
    assert_eq!(
        controller.dispatch_credential().await.as_deref(),
        Some("second")
    );
    assert!(controller.still_lent("a-browser-session").await);
}

/// A drain that begins while a pass waits for `opening` stops that pass.
#[tokio::test]
async fn a_drain_that_begins_while_a_pass_waits_admits_nothing() {
    let f = fixture().await;
    let waiting = f.conversation("drain-lock").await;
    f.queue(&waiting, "drain-lock").await;
    let controller = Arc::new(f.controller(8));
    controller.queue.remember(BROWSER);
    let opening = controller.opening.lock().await;
    let pass = tokio::spawn({
        let controller = controller.clone();
        async move { controller.dispatch_once().await.is_some() }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    controller.drain.set(true);
    drop(opening);
    pass.await.unwrap();
    assert_eq!(controller.queue.dispatch_passes.load(Ordering::Relaxed), 0);
    assert_eq!(f.windows(&waiting).await, 0);
    controller.queue.close().await;
}

/// A drain that begins inside a pass stops it before its next admission.
#[tokio::test]
async fn a_drain_that_begins_inside_a_pass_stops_before_the_next_admission() {
    let f = fixture().await;
    let (first, second) = (
        f.conversation("drain-first").await,
        f.conversation("drain-second").await,
    );
    f.queue(&first, "drain-first").await;
    f.queue(&second, "drain-second").await;
    let controller = f.controller(8);
    controller.queue.remember(BROWSER);
    let (drain, admissions) = (
        controller.drain.clone(),
        std::sync::atomic::AtomicUsize::new(0),
    );
    *controller.queue.before_write.lock().unwrap() = Some(Box::new(move || {
        if admissions.fetch_add(1, Ordering::Relaxed) == 1 {
            drain.set(true);
        }
    }));
    controller.dispatch_once().await;
    assert_eq!(f.windows(&first).await, 1);
    assert_eq!(
        f.windows(&second).await,
        0,
        "still queued for the next process"
    );
    assert!(controller.queue.pending.load(Ordering::Acquire));
    controller.queue.close().await;
}

/// A wake and the pass without a wake coincide on two messages of one chat.
#[tokio::test]
async fn coinciding_passes_start_the_first_message_once() {
    let f = fixture().await;
    let chat = f.conversation("two-messages").await;
    let first = f.queue(&chat, "message-one").await;
    let second = f.queue(&chat, "message-two").await;
    let controller = f.controller(8);
    controller.queue.remember(BROWSER);
    assert!(controller.queue.idle_pass_due());
    tokio::join!(controller.dispatch_once(), controller.dispatch_once());
    let mut states = Vec::new();
    for request in [&first, &second] {
        let row = f
            .store
            .queued_execution_window_authenticated(BROWSER, &chat, request)
            .await
            .unwrap()
            .unwrap();
        states.push(row.state);
    }
    assert_eq!(states[0], QueuedWindowState::Dispatched);
    assert_ne!(states[1], QueuedWindowState::Dispatched);
    assert_eq!(f.windows(&chat).await, 1);
    controller.queue.close().await;
}

/// The pass without a wake opens no write transaction when nothing waits and
/// no window is left over.
#[tokio::test]
async fn a_pass_without_a_wake_only_reads_when_nothing_waits() {
    let f = fixture().await;
    let controller = f.controller(8);
    controller.queue.remember(BROWSER);
    controller.dispatch_once().await;
    assert!(!controller.queue.pending.load(Ordering::Acquire));
    let passes = || controller.queue.dispatch_passes.load(Ordering::Relaxed);
    let (before, count) = (f.store.changes().transactions(), passes());
    controller.dispatch_once().await;
    assert_eq!(passes(), count, "not due yet");
    *controller.queue.last_pass.lock().unwrap() = None;
    controller.dispatch_once().await;
    assert_eq!(passes(), count + 1);
    assert_eq!(
        f.store.changes().transactions().write_commits,
        before.write_commits
    );
    controller.queue.close().await;
}

/// Waiting chats cost a pass no read of their own, whether their window is
/// broken or no slot is free for them.
#[tokio::test]
async fn waiting_chats_do_not_add_reads_to_a_pass() {
    let f = fixture().await;
    let mut blocked = Vec::new();
    for n in 0..5 {
        let chat = f.conversation(&format!("blocked-{n}")).await;
        let live = f.occupy(&chat, &format!("blocked-{n}")).await;
        f.store
            .reconcile_execution_window_authenticated(
                BROWSER,
                &chat,
                live.window_id,
                live.generation,
            )
            .await
            .unwrap();
        blocked.push(chat);
    }
    let controller = f.controller(1);
    controller.queue.swept.store(true, Ordering::Release);
    for (n, chat) in blocked.iter().enumerate() {
        let mut request = f.request(chat, &format!("timer-{n}")).await;
        request.request_key = format!("timer-window:{}", request.input_event_id);
        f.store
            .enqueue_execution_window_authenticated(BROWSER, chat, &request)
            .await
            .unwrap();
    }
    let reads = || controller.queue.status_reads.load(Ordering::Relaxed);
    controller.drain_locked(BROWSER).await;
    assert_eq!(reads(), 0, "broken windows");
    let busy = f.conversation("busy").await;
    f.occupy(&busy, "busy").await;
    for n in 0..5 {
        let chat = f.conversation(&format!("waiting-{n}")).await;
        f.queue(&chat, &format!("waiting-{n}")).await;
    }
    controller.drain_locked(BROWSER).await;
    assert!(reads() <= 1, "no free slot: {}", reads());
    controller.queue.close().await;
}

#[test]
fn a_window_that_stays_broken_alerts_after_minutes_and_then_hourly() {
    let due: Vec<u32> = (1..=140).filter(|n| reconciliation_alert_due(*n)).collect();
    assert_eq!(due, [14, 74, 134]);
    let waited: Duration = (1..14).map(retry_delay).sum();
    assert!((Duration::from_secs(600)..Duration::from_secs(720)).contains(&waited));
}

/// Core's intake makes no window request, so the dispatcher itself has to try
/// the conversation's failed open when a WhatsApp message waits behind it.
#[tokio::test]
async fn a_whatsapp_message_waits_and_tries_the_failed_open_before_it() {
    let f = fixture().await;
    let waiting = f.conversation("behind-failed-open").await;
    let stuck = f.occupy(&waiting, "stuck").await;
    f.store
        .reconcile_execution_window_authenticated(
            BROWSER,
            &waiting,
            stuck.window_id,
            stuck.generation,
        )
        .await
        .unwrap();
    let mut request = f.request(&waiting, "next-message").await;
    request.request_key = format!("whatsapp-ingress:{}:window", "b".repeat(64));
    f.store
        .enqueue_execution_window_authenticated(BROWSER, &waiting, &request)
        .await
        .unwrap();
    let controller = f.controller(8);
    controller.queue.swept.store(true, Ordering::Release);
    controller.drain_locked(BROWSER).await;
    let row = f
        .store
        .queued_execution_window_authenticated(BROWSER, &waiting, &request)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.state, QueuedWindowState::Queued, "never withdrawn");
    let tried = reconciliation_key(&request.input_event_id.to_string());
    assert!(
        !controller.queue.retry_due(&tried),
        "tried once, then spaced"
    );
    assert!(controller
        .queue
        .retry_due(&request.input_event_id.to_string()));
    controller.queue.close().await;
}

#[test]
fn attempts_are_spaced_further_apart_and_never_end() {
    let waits: Vec<i64> = [1, 2, 3, 4, 5, 20, 21, 5_000]
        .map(|failed| next_opening_ms(failed, 0) / 1_000)
        .to_vec();
    assert_eq!(waits, [5, 10, 20, 40, 60, 60, 300, 300]);
}

#[tokio::test]
async fn saturated_capacity_queues_durably_then_dispatches_exactly_once() {
    let f = fixture().await;
    let (busy, waiting) = (
        f.conversation("busy").await,
        f.conversation("waiting").await,
    );
    let live = f.occupy(&busy, "busy").await;
    let controller = f.controller(1);
    // The busy window stands for live work in this same process, so the
    // cold-start orphan sweep (covered separately) must not reclaim it.
    controller.queue.swept.store(true, Ordering::Release);
    let request = f.request(&waiting, "queued").await;
    let WindowOutcome::Queued(queued) = controller
        .process(BROWSER, &f.owner, &waiting, &request)
        .await
        .unwrap()
    else {
        panic!("saturated capacity must queue, not start or refuse")
    };
    assert_eq!(
        (queued.state, queued.position),
        (QueuedWindowState::Queued, Some(1))
    );
    // Identical retry replays the queue receipt; a changed body conflicts.
    let WindowOutcome::Queued(replay) = controller
        .process(BROWSER, &f.owner, &waiting, &request)
        .await
        .unwrap()
    else {
        panic!("retry must replay the queue receipt")
    };
    assert_eq!(replay, queued);
    let mut changed = request.clone();
    changed.input_request_key = "changed".into();
    assert!(controller
        .process(BROWSER, &f.owner, &waiting, &changed)
        .await
        .is_err());
    let queue = controller.queue_status(BROWSER, &waiting).await.unwrap();
    assert_eq!(
        (queue.capacity, queue.active, queue.queued_total),
        (1, 1, 1)
    );
    assert_eq!(queue.entries, vec![queued.clone()]);
    assert_eq!(f.windows(&waiting).await, 0);
    // No conversation borrows another conversation's local handles.
    for conversation in [&busy, &waiting, &f.home] {
        assert!(controller.snapshot(&f.owner, conversation).is_none());
        assert!(controller.fast_snapshot(&f.owner, conversation).is_none());
    }
    // Still saturated: a dispatch pass leaves the intent queued.
    controller.dispatch_once().await;
    assert_eq!(f.windows(&waiting).await, 0);
    // The busy window becomes uncertain elsewhere: its slot frees.
    f.store
        .reconcile_execution_window_authenticated(BROWSER, &busy, live.window_id, live.generation)
        .await
        .unwrap();
    controller.queue.wake();
    controller.dispatch_once().await;
    let dispatched = f
        .store
        .queued_execution_window_authenticated(BROWSER, &waiting, &request)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(dispatched.state, QueuedWindowState::Dispatched);
    assert_eq!(f.windows(&waiting).await, 1);
    // The absent manager failed the transport; nothing is admitted again.
    for _ in 0..4 {
        controller.queue.wake();
        controller.dispatch_once().await;
    }
    assert_eq!(f.windows(&waiting).await, 1);
    assert!(controller
        .queue_status(BROWSER, &waiting)
        .await
        .unwrap()
        .entries
        .is_empty());
    let WindowOutcome::Queued(after) = controller
        .process(BROWSER, &f.owner, &waiting, &request)
        .await
        .unwrap()
    else {
        panic!("a dispatched intent replays its queue receipt")
    };
    assert_eq!(after.window_id, dispatched.window_id);
    controller.queue.close().await;
}

/// The held input is older than the newer one, and the cut turn goes on before both.
#[tokio::test]
async fn only_the_continuation_starts_before_the_inputs_a_cut_still_holds() {
    let f = fixture().await;
    let chat = f.conversation("parked").await;
    let parked = f.request(&chat, "parked").await;
    let newer = f.request(&chat, "newer").await;
    let resume = f.request(&chat, "timer:release-continue:synthetic").await;
    for request in [&parked, &newer, &resume] {
        f.store
            .enqueue_execution_window_authenticated(BROWSER, &chat, request)
            .await
            .unwrap();
    }
    let releases = Arc::new(crate::cut_release::CutReleases::default());
    releases.park_for_tests(&chat, &parked.input_event_id.to_string(), "cut");
    let controller = f.controller(8).with_cut_releases(releases);
    controller.queue.swept.store(true, Ordering::Release);
    // One sent now waits as well, instead of opening a window.
    let last = f.request(&chat, "last").await;
    assert!(matches!(
        controller
            .process(BROWSER, &f.owner, &chat, &last)
            .await
            .unwrap(),
        WindowOutcome::Queued(_)
    ));
    controller.drain_locked(BROWSER).await;
    let state = |request: ExecutionWindowRequest| {
        let (store, chat) = (f.store.clone(), chat.clone());
        async move {
            store
                .queued_execution_window_authenticated(BROWSER, &chat, &request)
                .await
                .unwrap()
                .unwrap()
                .state
        }
    };
    // Neither admitted nor withdrawn.
    for waits in [parked, newer, last] {
        assert_eq!(state(waits).await, QueuedWindowState::Queued);
    }
    assert_eq!(state(resume).await, QueuedWindowState::Dispatched);
    controller.queue.close().await;
}

/// A message sent during or right after an update stays behind the turn the
/// update cut: it would take the session its continuation needs.
#[tokio::test]
async fn nothing_starts_in_a_chat_whose_cut_turn_has_no_continuation_yet() {
    let f = fixture().await;
    let (cut, other) = (f.conversation("cut").await, f.conversation("other").await);
    let during = f.request(&cut, "during").await;
    f.store
        .enqueue_execution_window_authenticated(BROWSER, &cut, &during)
        .await
        .unwrap();
    let releases = Arc::new(crate::cut_release::CutReleases::default());
    releases.await_turn_for_tests(&cut, true);
    let controller = f.controller(8).with_cut_releases(releases.clone());
    controller.queue.swept.store(true, Ordering::Release);
    controller.drain_locked(BROWSER).await;
    let after = f.request(&cut, "after").await;
    assert!(matches!(
        controller
            .process(BROWSER, &f.owner, &cut, &after)
            .await
            .unwrap(),
        WindowOutcome::Queued(_)
    ));
    assert_eq!(f.windows(&cut).await, 0);
    // Other chats go on, and so does this one once the wait is over.
    let free = f.request(&other, "free").await;
    f.store
        .enqueue_execution_window_authenticated(BROWSER, &other, &free)
        .await
        .unwrap();
    controller.drain_locked(BROWSER).await;
    assert_eq!(f.windows(&other).await, 1);
    releases.await_turn_for_tests(&cut, false);
    controller.drain_locked(BROWSER).await;
    assert_eq!(f.windows(&cut).await, 1);
    controller.queue.close().await;
}

/// The wait of a chat ends while a round works on the queue it read before:
/// the older input that comes back in line then is not in it.
#[tokio::test]
async fn a_wait_that_ends_during_a_round_lets_no_newer_input_go_first() {
    let f = fixture().await;
    let (free, cut) = (f.conversation("free").await, f.conversation("cut").await);
    for (chat, key) in [(&free, "first"), (&cut, "newer")] {
        let request = f.request(chat, key).await;
        f.store
            .enqueue_execution_window_authenticated(BROWSER, chat, &request)
            .await
            .unwrap();
    }
    let releases = Arc::new(crate::cut_release::CutReleases::default());
    releases.await_turn_for_tests(&cut, true);
    let controller = f.controller(8).with_cut_releases(releases.clone());
    controller.queue.swept.store(true, Ordering::Release);
    let ended = cut.clone();
    *controller.queue.before_write.lock().unwrap() = Some(Box::new(move || {
        releases.await_turn_for_tests(&ended, false)
    }));
    controller.drain_round(BROWSER).await.unwrap();
    assert_eq!(f.windows(&free).await, 1);
    assert_eq!(f.windows(&cut).await, 0, "only with a fresh look");
    controller.drain_round(BROWSER).await.unwrap();
    assert_eq!(f.windows(&cut).await, 1);
    controller.queue.close().await;
}

#[tokio::test]
async fn restart_sweep_reconciles_every_orphaned_window_and_frees_capacity() {
    let f = fixture().await;
    let (a, b, c) = (
        f.conversation("first").await,
        f.conversation("second").await,
        f.conversation("third").await,
    );
    let first = f.occupy(&a, "first").await;
    let second = f.occupy(&b, "second").await;
    assert_eq!(
        f.store
            .live_execution_windows_authenticated(BROWSER)
            .await
            .unwrap(),
        2
    );
    // A fresh process owns neither window. Its first authenticated read arms
    // the sweep; each orphan blocks only its own conversation afterwards.
    let controller = f.controller(2);
    assert!(controller.status(BROWSER, &c).await.unwrap().is_none());
    controller.dispatch_once().await;
    for (conversation, window) in [(&a, &first), (&b, &second)] {
        let status = f
            .store
            .execution_window_status_authenticated(BROWSER, conversation)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status.window_id, window.window_id);
        assert_eq!(status.state, ExecutionWindowState::ReconciliationRequired);
    }
    assert_eq!(
        f.store
            .live_execution_windows_authenticated(BROWSER)
            .await
            .unwrap(),
        0
    );
    // An unaffected conversation still gets a full-capacity admission in Core.
    f.occupy(&c, "third").await;
    controller.queue.close().await;
}

#[test]
fn queued_intent_is_rebuilt_against_current_window_state() {
    let conversation = ConversationId(Uuid::new_v4());
    let row = ExecutionWindowQueued {
        conversation_id: conversation.clone(),
        request_key: "queued".into(),
        input_message_id: orkestr_v2_contracts::MessageId(Uuid::new_v4()),
        input_event_id: orkestr_v2_contracts::EventId(Uuid::new_v4()),
        input_request_key: "input".into(),
        state: QueuedWindowState::Queued,
        position: Some(1),
        queued_at_ms: 0,
        window_id: None,
        withdrawal: None,
    };
    let status = |state, deadline| ExecutionWindowStatus {
        window_id: Uuid::from_u128(9),
        conversation_id: conversation.clone(),
        generation: 4,
        state,
        input_message_id: row.input_message_id.clone(),
        input_event_id: row.input_event_id.clone(),
        predecessor_window_id: None,
        opened_at_ms: 0,
        work_deadline_ms: deadline,
        expires_at_ms: deadline + 30_000,
        limits: ExecutionWindowLimits::default(),
    };
    const HOUR: i64 = 3_600_000;
    let Plan::Admit(first) = plan(&row, None, 1_000, HOUR) else {
        panic!("no window starts generation one")
    };
    assert_eq!((first.expected_generation, first.window_id), (0, None));
    let Plan::Admit(next) = plan(
        &row,
        Some(&status(ExecutionWindowState::Closed, 0)),
        1_000,
        HOUR,
    ) else {
        panic!("closed predecessor starts a successor")
    };
    assert_eq!(next.expected_generation, 4);
    assert_eq!(next.predecessor_window_id, Some(Uuid::from_u128(9)));
    let Plan::Admit(follow) = plan(
        &row,
        Some(&status(ExecutionWindowState::Active, 100_000)),
        1_000,
        HOUR,
    ) else {
        panic!("a live window takes the follow-up")
    };
    assert_eq!(follow.window_id, Some(Uuid::from_u128(9)));
    assert_eq!(follow.request_key, row.request_key);
    for (state, deadline) in [
        (ExecutionWindowState::Active, 3_000),
        (ExecutionWindowState::Opening, 100_000),
        (ExecutionWindowState::Retiring, 100_000),
    ] {
        assert!(matches!(
            plan(&row, Some(&status(state, deadline)), 1_000, HOUR),
            Plan::Wait
        ));
    }
    // Less than ten minutes of work left: a follow-up joins only if the
    // window can still be extended that far, else it opens the successor.
    let short = status(ExecutionWindowState::Active, 870_000);
    assert!(matches!(
        plan(&row, Some(&short), 300_000, 900_000),
        Plan::Wait
    ));
    assert!(matches!(
        plan(&row, Some(&short), 300_000, HOUR),
        Plan::Admit(ExecutionWindowRequest {
            window_id: Some(_),
            ..
        })
    ));
    let capped = status(ExecutionWindowState::Active, HOUR - 30_000);
    assert!(matches!(
        plan(&row, Some(&capped), HOUR - 500_000, HOUR),
        Plan::Wait
    ));
    assert!(matches!(
        plan(&row, Some(&capped), HOUR - 700_000, HOUR),
        Plan::Admit(_)
    ));
    assert!(matches!(
        plan(
            &row,
            Some(&status(ExecutionWindowState::ReconciliationRequired, 0)),
            1_000,
            HOUR
        ),
        Plan::Wait
    ));
}

#[test]
fn every_intent_waits_for_a_reconciliation_instead_of_being_withdrawn() {
    // 2026-11-27: a timer firing's retry was withdrawn while its chat's window
    // awaited reconciliation; reopened under a fresh key, it never ran. The
    // same goes for an owner message or a note (2026-12-25).
    const HOUR: i64 = 3_600_000;
    let conversation = ConversationId(Uuid::new_v4());
    let event = Uuid::new_v4();
    let row = |request_key: &str| ExecutionWindowQueued {
        conversation_id: conversation.clone(),
        request_key: request_key.into(),
        input_message_id: orkestr_v2_contracts::MessageId(Uuid::new_v4()),
        input_event_id: orkestr_v2_contracts::EventId(event),
        input_request_key: "input".into(),
        state: QueuedWindowState::Queued,
        position: Some(1),
        queued_at_ms: 0,
        window_id: None,
        withdrawal: None,
    };
    let status = |state| ExecutionWindowStatus {
        window_id: Uuid::from_u128(9),
        conversation_id: conversation.clone(),
        generation: 4,
        state,
        input_message_id: orkestr_v2_contracts::MessageId(Uuid::new_v4()),
        input_event_id: orkestr_v2_contracts::EventId(Uuid::new_v4()),
        predecessor_window_id: None,
        opened_at_ms: 0,
        work_deadline_ms: 870_000,
        expires_at_ms: 900_000,
        limits: ExecutionWindowLimits::default(),
    };
    let blocked = status(ExecutionWindowState::ReconciliationRequired);
    for key in [
        format!("timer-window:{event}"),
        format!("timer-window:{event}:retry1"),
        format!("source-continuation:{event}"),
        format!("source-continuation:{event}:retry1"),
        format!("ledger-window:{event}"),
        format!("ledger-window:{event}:retry1"),
        Uuid::new_v4().to_string(),
        format!("adapter-readmit:{event}"),
        "peer-note-window-synthetic-1".to_owned(),
        format!("window-retry:{event}:retry12"),
    ] {
        assert!(
            matches!(
                plan(&row(key.as_str()), Some(&blocked), 1_000, HOUR),
                Plan::Wait
            ),
            "{key}"
        );
    }
    // Once reconciled, the intent opens the successor under its own key.
    let retry = format!("timer-window:{event}:retry1");
    let Plan::Admit(request) = plan(
        &row(retry.as_str()),
        Some(&status(ExecutionWindowState::Closed)),
        1_000,
        HOUR,
    ) else {
        panic!("a reconciled window lets the waiting intent open its successor")
    };
    assert_eq!(request.request_key, retry);
    assert_eq!(request.predecessor_window_id, Some(Uuid::from_u128(9)));
    assert_eq!(request.expected_generation, 4);
}

#[path = "expired_join_http_tests.rs"]
mod expired_join_http_tests;
#[path = "reconcile_backoff_tests.rs"]
mod reconcile_backoff_tests;
