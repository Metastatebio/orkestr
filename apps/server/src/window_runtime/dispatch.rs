//! Durable window-intent dispatch. Core's queue rows are the only record of
//! pending intent; this task holds no authority beyond the session it was
//! given, which Core re-authenticates on every call.
//!
//! While Core owns WhatsApp, the egress service lends its own machine
//! credential (`lend_dispatch_credential`), so an input that arrived with
//! nobody signed in starts, also right after a restart. Otherwise the latest
//! authenticated browser credential is retained in memory only so queued
//! intents can start without another request. Core rejects either once its
//! session expires or is revoked; queued rows then wait for the next one.
mod backoff;
mod deploy_drain_step;
mod task;
use self::backoff::{PolicyBackoff, PolicySleep};
use super::controller::{operator_provider_policy::PolicyRoute, Controller};
use orkestr_v2_application::runtime::RuntimeStoreError;
use orkestr_v2_contracts::{
    ExecutionWindowQueued, ExecutionWindowRequest, ExecutionWindowState, ExecutionWindowStatus,
    QueuedWindowWithdrawal,
};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::sync::{watch, Notify};

const POLL: Duration = Duration::from_secs(1);
/// A pass without a wake: it reconciles expired windows and finds an intent
/// whose producer did not wake the dispatcher.
const IDLE_PASS: Duration = Duration::from_secs(5);
/// Admission errors never consume intent; retry without a busy loop.
const RETRY_BASE: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(60);

fn retry_delay(attempt: u32) -> Duration {
    RETRY_BASE
        .saturating_mul(1 << attempt.saturating_sub(1).min(4))
        .min(RETRY_MAX)
}

/// How often the dispatcher looks for accepted inputs nobody opens a window for.
const INPUT_SCAN: Duration = Duration::from_secs(30);
/// Failed openings after which the wait between two attempts grows to
/// `LONG_WAIT`. There is no last attempt.
const MANY_FAILURES: u32 = 20;
const LONG_WAIT: Duration = Duration::from_secs(300);

/// When an input whose window failed to open `failed` times, the last time at
/// `at_ms`, may open its next one. Both come from Core's durable rows.
fn next_opening_ms(failed: u32, at_ms: i64) -> i64 {
    let wait = if failed > MANY_FAILURES {
        LONG_WAIT
    } else {
        retry_delay(failed)
    };
    at_ms.saturating_add(i64::try_from(wait.as_millis()).unwrap_or(i64::MAX))
}

#[derive(Default)]
struct InputScan {
    last: Option<Instant>,
    /// Events already reported as left alone.
    reported: HashSet<String>,
}

/// Bounded work per dispatch pass; later rows wait for the next pass.
const MAX_ROUNDS: usize = 32;
/// A follow-up needs this much remaining work time, else it waits for close.
const FOLLOW_UP_MARGIN_MS: i64 = 5_000;
/// A follow-up joins a live window only if it can still get this much work
/// time there (now, or by extension within the window's lifetime ceiling).
/// Otherwise it waits and opens the successor window, which resumes the same
/// native session.
pub(super) const FOLLOW_UP_MIN_WORK_MS: i64 = 600_000;

/// Whether a follow-up may join this live window rather than its successor.
pub(super) fn joinable(status: &ExecutionWindowStatus, now_ms: i64, max_lifetime_ms: i64) -> bool {
    let ceiling = status
        .opened_at_ms
        .saturating_add(max_lifetime_ms)
        .saturating_sub(orkestr_v2_store_sqlite::EXECUTION_WINDOW_CLEANUP_MS);
    status.state == ExecutionWindowState::Active
        && status.work_deadline_ms > now_ms.saturating_add(FOLLOW_UP_MARGIN_MS)
        && status.work_deadline_ms.max(ceiling) >= now_ms.saturating_add(FOLLOW_UP_MIN_WORK_MS)
}

/// A machine credential of the egress service. Every session lent in this
/// process stays on record, so none ever counts as a browser session, and one
/// Core refused is never lent again.
struct Loan {
    token: String,
    account: String,
    state: LoanState,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LoanState {
    Lent,
    TakenBack,
    Refused,
}

pub(crate) struct QueueState {
    credential: Mutex<Option<String>>,
    loans: Mutex<Vec<Loan>>,
    last_pass: Mutex<Option<Instant>>,
    failures: Mutex<HashMap<String, (u32, Instant)>>,
    policy_backoff: Mutex<PolicyBackoff>,
    input_scan: Mutex<InputScan>,
    #[cfg(test)]
    dispatch_passes: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    status_reads: std::sync::atomic::AtomicUsize,
    /// Runs right before the checks of an admission or a withdrawal.
    #[cfg(test)]
    before_write: Mutex<Option<Box<dyn Fn() + Send>>>,
    wake: Arc<Notify>,
    pending: AtomicBool,
    swept: AtomicBool,
    closed: AtomicBool,
    stop: watch::Sender<bool>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    changes: orkestr_v2_store_sqlite::ChangeFeed,
}
impl Default for QueueState {
    fn default() -> Self {
        Self {
            credential: Mutex::new(None),
            loans: Mutex::default(),
            last_pass: Mutex::new(None),
            failures: Mutex::new(HashMap::new()),
            policy_backoff: Mutex::default(),
            input_scan: Mutex::default(),
            #[cfg(test)]
            dispatch_passes: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            status_reads: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            before_write: Mutex::new(None),
            wake: Arc::default(),
            // Rows may survive a restart; the first pass discovers them.
            pending: AtomicBool::new(true),
            swept: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            stop: watch::channel(false).0,
            task: Mutex::new(None),
            changes: Default::default(),
        }
    }
}
impl QueueState {
    pub(super) fn with_changes(changes: orkestr_v2_store_sqlite::ChangeFeed) -> Self {
        Self {
            changes,
            ..Self::default()
        }
    }

    pub(super) fn remember(&self, browser: &str) {
        // The egress service calls the controller with its own session too.
        if self.was_lent(browser) {
            return;
        }
        if let Ok(mut credential) = self.credential.lock() {
            if credential.as_deref() != Some(browser) {
                *credential = Some(browser.to_owned());
                self.pending.store(true, Ordering::Release);
                self.wake.notify_one();
            }
        }
    }
    /// Drop a credential Core refused, wherever it came from.
    fn forget(&self, refused: &str) {
        if let Ok(mut credential) = self.credential.lock() {
            if credential.as_deref() == Some(refused) {
                *credential = None;
            }
        }
        if let Ok(mut loans) = self.loans.lock() {
            for loan in loans.iter_mut().filter(|loan| loan.token == refused) {
                if loan.state != LoanState::Refused {
                    eprintln!(
                        "ALERT window_dispatch_credential_refused: the egress session is not lent again"
                    );
                }
                loan.state = LoanState::Refused;
            }
        }
    }
    /// Lend this session and no other.
    fn lend(&self, token: &str, account: &str) {
        let Ok(mut loans) = self.loans.lock() else {
            return;
        };
        let mut state = LoanState::Lent;
        if let Some(at) = loans.iter().position(|loan| loan.token == token) {
            if loans[at].state == LoanState::Lent {
                return;
            }
            state = loans.remove(at).state;
        }
        for loan in loans.iter_mut().filter(|l| l.state == LoanState::Lent) {
            loan.state = LoanState::TakenBack;
        }
        if state != LoanState::Refused {
            state = LoanState::Lent;
        }
        loans.push(Loan {
            token: token.to_owned(),
            account: account.to_owned(),
            state,
        });
        drop(loans);
        if state == LoanState::Lent {
            self.pending.store(true, Ordering::Release);
            self.wake.notify_one();
        }
    }
    fn take_back(&self) {
        if let Ok(mut loans) = self.loans.lock() {
            for loan in loans.iter_mut().filter(|l| l.state == LoanState::Lent) {
                loan.state = LoanState::TakenBack;
            }
        }
    }
    fn was_lent(&self, credential: &str) -> bool {
        self.loans.lock().map_or(true, |loans| {
            loans.iter().any(|loan| loan.token == credential)
        })
    }
    /// The lent session and the WhatsApp account it is lent for.
    fn loan(&self) -> Option<(String, String)> {
        let loans = self.loans.lock().ok()?;
        loans
            .iter()
            .find(|loan| loan.state == LoanState::Lent)
            .map(|loan| (loan.token.clone(), loan.account.clone()))
    }
    /// Whether the last pass is long enough ago for one without a wake.
    fn idle_pass_due(&self) -> bool {
        self.last_pass
            .lock()
            .is_ok_and(|last| last.is_none_or(|at| at.elapsed() >= IDLE_PASS))
    }
    fn begin_scan(&self) -> bool {
        self.pending.swap(false, Ordering::AcqRel)
    }

    fn keep_scanning(&self, was_pending: bool, found_pending: bool) {
        if was_pending && found_pending {
            self.pending.store(true, Ordering::Release);
        }
    }

    fn browser(&self) -> Option<String> {
        self.credential.lock().ok()?.clone()
    }
    pub(super) fn wake(&self) {
        self.pending.store(true, Ordering::Release);
        self.wake.notify_one();
        self.changes.wake_acceptance();
    }
    pub(super) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }
    fn retry_due(&self, key: &str) -> bool {
        self.failures.lock().is_ok_and(|failures| {
            failures
                .get(key)
                .is_none_or(|(_, next)| Instant::now() >= *next)
        })
    }
    fn failed(&self, key: &str) -> u32 {
        let Ok(mut failures) = self.failures.lock() else {
            return 0;
        };
        let retry = failures
            .entry(key.to_owned())
            .or_insert((0, Instant::now()));
        retry.0 = retry.0.saturating_add(1);
        retry.1 = Instant::now() + retry_delay(retry.0);
        retry.0
    }
    /// Whether to try now to close a window without a task in this process
    /// that may have failed to open; tries are spaced like admissions.
    pub(super) fn failed_open_due(&self, window: &ExecutionWindowStatus) -> bool {
        let key = format!("failed-open:{}", window.window_id);
        let due = self.retry_due(&key);
        if due {
            self.failed(&key);
        }
        due
    }
    fn settled(&self, key: &str) {
        if let Ok(mut failures) = self.failures.lock() {
            failures.remove(key);
        }
    }
    pub(super) async fn close(&self) {
        self.closed.store(true, Ordering::Release);
        let _ = self.stop.send(true);
        let task = self.task.lock().ok().and_then(|mut task| task.take());
        if let Some(task) = task {
            let _ = task.await;
        }
        if let Ok(mut credential) = self.credential.lock() {
            *credential = None;
        }
        self.take_back();
    }
}

enum Plan {
    Admit(ExecutionWindowRequest),
    Wait,
}

/// Rebuild the request against the conversation's current durable window. An
/// intent whose window awaits reconciliation waits for it, whoever sent it: a
/// withdrawn one had nothing left that would open a window for it.
fn plan(
    row: &ExecutionWindowQueued,
    status: Option<&ExecutionWindowStatus>,
    now_ms: i64,
    max_lifetime_ms: i64,
) -> Plan {
    let mut request = ExecutionWindowRequest {
        request_key: row.request_key.clone(),
        input_message_id: row.input_message_id.clone(),
        input_event_id: row.input_event_id.clone(),
        input_request_key: row.input_request_key.clone(),
        expected_generation: 0,
        window_id: None,
        predecessor_window_id: None,
    };
    match status {
        None => {}
        Some(status) => {
            request.expected_generation = status.generation;
            match status.state {
                ExecutionWindowState::Closed => {
                    request.predecessor_window_id = Some(status.window_id)
                }
                ExecutionWindowState::Active if joinable(status, now_ms, max_lifetime_ms) => {
                    request.window_id = Some(status.window_id)
                }
                _ => return Plan::Wait,
            }
        }
    }
    Plan::Admit(request)
}

/// The retry record of an intent that waits for a reconciliation, apart from
/// the record of its refused admissions.
fn reconciliation_key(event: &str) -> String {
    format!("reconciliation:{event}")
}

/// Attempts are 5, 10, 20, 40 and then 60 s apart: the 14th comes after about
/// ten minutes, and every 60th after it an hour later.
fn reconciliation_alert_due(attempt: u32) -> bool {
    attempt >= 14 && (attempt - 14).is_multiple_of(60)
}

/// Operator alert for an intent that keeps waiting; it is never withdrawn.
fn deferred_alert(row: &ExecutionWindowQueued, cause: &str) -> String {
    format!(
        "ALERT orkestr-v2-server window_queue_deferred conversation={} event={} cause={cause}",
        row.conversation_id, row.input_event_id
    )
}

pub(super) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(i64::MAX)
}

impl Controller {
    /// Another trusted producer (the timer scheduler) queued durable intents.
    pub(crate) fn wake_dispatcher(&self) {
        self.queue.wake();
    }

    /// A freshly authenticated source continuation already has durable intent.
    /// Re-authentication still happens at every normal window admission.
    pub(crate) fn wake_source_continuation(&self, credential: &str) {
        self.queue.remember(credential);
        self.queue.wake();
    }

    /// The egress service lends its machine credential for `account`. It
    /// stays inside the dispatcher and works only while Core owns the account.
    pub(crate) fn lend_dispatch_credential(&self, machine: &str, account: &str) {
        self.queue.lend(machine, account);
    }

    /// The egress service stopped.
    pub(crate) fn take_back_dispatch_credential(&self) {
        self.queue.take_back();
    }

    /// Core refused this session: it is never used or lent again.
    pub(crate) fn refuse_dispatch_credential(&self, machine: &str) {
        self.queue.forget(machine);
    }

    /// The lent session while Core owns its account, else the browser's. The
    /// route is read each time: a handback can commit while this process runs.
    pub(super) async fn dispatch_credential(&self) -> Option<String> {
        if let Some((machine, account)) = self.queue.loan() {
            if self.owns_whatsapp(&account).await {
                return Some(machine);
            }
        }
        self.queue.browser()
    }

    #[cfg(test)]
    pub(crate) async fn has_dispatch_credential(&self) -> bool {
        self.dispatch_credential().await.is_some()
    }

    async fn owns_whatsapp(&self, account: &str) -> bool {
        self.store
            .core_owns_whatsapp_account(account)
            .await
            .unwrap_or(false)
    }

    /// Checked before each write of a pass: the route may have been handed back,
    /// or the loan replaced, since the pass began. A browser session was never
    /// lent and is left to Core.
    pub(super) async fn still_lent(&self, credential: &str) -> bool {
        match self.queue.loan() {
            Some((machine, account)) if machine == credential => self.owns_whatsapp(&account).await,
            _ => !self.queue.was_lent(credential),
        }
    }

    #[cfg(test)]
    fn before_write(&self) {
        if let Some(hook) = self.queue.before_write.lock().unwrap().as_ref() {
            hook();
        }
    }

    pub(super) async fn dispatch_once(&self) -> Option<PolicySleep> {
        if !self.queue.pending.load(Ordering::Acquire) && !self.queue.idle_pass_due() {
            return None;
        }
        let _opening = self.opening.lock().await;
        // The wait for `opening` can be long: a drain may have begun in it, or
        // the lent session may have been taken back.
        if self.queue.is_closed() || self.drain.is_draining() {
            return None;
        }
        let browser = self.dispatch_credential().await?;
        if let Ok(mut last) = self.queue.last_pass.lock() {
            *last = Some(Instant::now());
        }
        #[cfg(test)]
        self.queue.dispatch_passes.fetch_add(1, Ordering::Relaxed);
        self.sweep(&browser).await;
        self.reconcile_expired_locked(&browser).await;
        self.requeue_waiting_inputs(&browser).await;
        self.drain_locked(&browser).await
    }

    /// Accepted inputs that have neither a window nor a place in the queue:
    /// the durable state is the only record, so this also finds what an
    /// earlier process left. Each input that must not start is reported once.
    async fn requeue_waiting_inputs(&self, browser: &str) {
        {
            let Ok(mut scan) = self.queue.input_scan.lock() else {
                return;
            };
            if scan.last.is_some_and(|at| at.elapsed() < INPUT_SCAN) {
                return;
            }
            scan.last = Some(Instant::now());
        }
        if !self.still_lent(browser).await {
            return;
        }
        let Ok(found) = self
            .store
            .requeue_waiting_inputs_authenticated(browser)
            .await
        else {
            eprintln!("window dispatch deferred: waiting inputs unavailable");
            return;
        };
        for (conversation, event) in &found.requeued {
            eprintln!(
                "orkestr-v2-server window_input_requeued conversation={conversation} event={event}"
            );
        }
        let Ok(mut scan) = self.queue.input_scan.lock() else {
            return;
        };
        let left: HashSet<String> = found.left.iter().map(|input| input.event.clone()).collect();
        for input in &found.left {
            if !scan.reported.contains(&input.event) {
                eprintln!(
                    "ALERT orkestr-v2-server window_input_left conversation={} event={} cause={}",
                    input.conversation, input.event, input.cause
                );
            }
        }
        scan.reported = left;
        if !found.requeued.is_empty() {
            self.queue.pending.store(true, Ordering::Release);
        }
    }

    /// Keep custody maintenance on its own cadence while dispatch is parked.
    async fn reconcile_while_dispatch_deferred(&self) {
        let Some(browser) = self.dispatch_credential().await else {
            return;
        };
        let _opening = self.opening.lock().await;
        if !self.queue.is_closed() {
            self.reconcile_expired_locked(&browser).await;
        }
    }

    /// Once per process: windows left unfinished by a previous process have no
    /// local owner. Mark each uncertain so it blocks only its own conversation
    /// and stops consuming capacity. Caller holds `opening`.
    pub(super) async fn sweep(&self, browser: &str) {
        if self.queue.swept.load(Ordering::Acquire) {
            return;
        }
        let Ok(unresolved) = self
            .store
            .unresolved_execution_windows_authenticated(browser)
            .await
        else {
            return;
        };
        let mut complete = true;
        for status in unresolved {
            if !self.still_lent(browser).await {
                return;
            }
            let local = match self.existing(&status.conversation_id) {
                Some(entry) => entry.has_local_task().await,
                None => false,
            };
            if !local
                && self
                    .store
                    .reconcile_execution_window_authenticated(
                        browser,
                        &status.conversation_id,
                        status.window_id,
                        status.generation,
                    )
                    .await
                    .is_err()
            {
                complete = false;
            }
        }
        self.queue.swept.store(complete, Ordering::Release);
    }

    /// Admit queued intents in FIFO order while live capacity allows. Only the
    /// earliest row of each conversation is eligible, preserving its order.
    /// Caller holds `opening`, so no other fresh window can race the count.
    pub(super) async fn drain_locked(&self, browser: &str) -> Option<PolicySleep> {
        for _ in 0..MAX_ROUNDS {
            match self.drain_round(browser).await {
                Ok((true, _)) => continue,
                Ok((false, sleep)) => return sleep,
                Err(RuntimeStoreError::Unauthorized) => {
                    self.queue.forget(browser);
                    return None;
                }
                Err(_) => {
                    eprintln!("window dispatch deferred: store unavailable");
                    return None;
                }
            }
        }
        None
    }

    async fn window_status(
        &self,
        browser: &str,
        conversation: &orkestr_v2_contracts::ConversationId,
    ) -> Result<Option<ExecutionWindowStatus>, RuntimeStoreError> {
        #[cfg(test)]
        self.queue.status_reads.fetch_add(1, Ordering::Relaxed);
        self.store
            .execution_window_status_authenticated(browser, conversation)
            .await
    }

    async fn drain_round(
        &self,
        browser: &str,
    ) -> Result<(bool, Option<PolicySleep>), RuntimeStoreError> {
        self.recover_policy_steering(browser).await?;
        // Consume the wake before taking the snapshot. A producer racing an
        // empty read then leaves its newer wake armed.
        let was_pending = self.queue.begin_scan();
        // Read before the snapshot too: an input released in between is not
        // in it, and a newer one of its chat must not start first.
        let waited = self.cut_releases.waiting_chats();
        let snapshot = self
            .store
            .execution_window_dispatch_queue_authenticated(browser)
            .await;
        self.queue.keep_scanning(
            was_pending,
            !matches!(&snapshot, Ok((rows, _)) if rows.is_empty()),
        );
        let (rows, truncated) = snapshot?;
        if let Some(sleep) = self
            .queue
            .policy_backoff
            .lock()
            .unwrap()
            .schedule(&rows, truncated)
        {
            return Ok((false, Some(sleep)));
        }
        if rows.is_empty() {
            return Ok((false, None));
        }
        let mut live = self
            .store
            .live_execution_windows_authenticated(browser)
            .await?;
        let queued: HashSet<_> = rows.iter().map(|row| row.conversation_id.clone()).collect();
        // Held by the owner's terminal: neither open nor join (`native_attach_gate`).
        let held = self.native_attach_held_rows(&rows);
        let unfinished: HashMap<_, _> = self
            .store
            .unfinished_execution_windows_authenticated(browser)
            .await?
            .into_iter()
            .map(|status| (status.conversation_id.clone(), status))
            .collect();
        let retries = self
            .store
            .window_open_retries_authenticated(browser)
            .await?;
        let mut full = false;
        let mut seen = HashSet::new();
        let mut progressed = false;
        for row in &rows {
            // ORK-902: after a release cut its turn goes on first, then the
            // inputs it held, then the newer ones. Their intents wait,
            // neither admitted nor withdrawn.
            if self.cut_releases.holds_back(
                &row.conversation_id,
                &row.input_event_id.to_string(),
                &row.input_request_key,
            ) || (waited.contains(&row.conversation_id.to_string())
                && !orkestr_v2_store_sqlite::continues_a_turn(&row.input_request_key))
            {
                continue;
            }
            if !seen.insert(row.conversation_id.clone()) {
                continue;
            }
            let conversation = &row.conversation_id;
            // Do not run even status/source SQL for a deferred policy head.
            let retry_key = row.input_event_id.to_string();
            if self
                .queue
                .policy_backoff
                .lock()
                .unwrap()
                .is_waiting(&retry_key)
                || held.contains(conversation)
            {
                continue;
            }
            // A window that can take nothing now answers without a read of its
            // own, and so does a chat that needs a slot nobody can free.
            let status = match unfinished.get(conversation) {
                Some(status) if status.state != ExecutionWindowState::Active => {
                    if status.state != ExecutionWindowState::ReconciliationRequired {
                        continue;
                    }
                    self.wait_for_reconciliation(browser, row, status).await;
                    continue;
                }
                None if full => continue,
                _ => self.window_status(browser, conversation).await?,
            };
            let lifetime = self.config.window_max_lifetime_ms_for(conversation);
            let request = match plan(row, status.as_ref(), now_ms(), lifetime) {
                Plan::Wait => continue,
                Plan::Admit(request) => request,
            };
            let fresh = request.window_id.is_none();
            // Its last window failed to open: the next one follows after a
            // growing wait. On a loaded host a fresh window waits its turn.
            // Decided before an idle window would give up its slot for it.
            let later = fresh
                && (retries
                    .get(&row.input_event_id)
                    .is_some_and(|(failed, at)| now_ms() < next_opening_ms(*failed, *at))
                    || !self.opening_has_room().await);
            if fresh && !later && live >= self.capacity {
                if full || !self.reclaim_idle(browser, &queued).await {
                    full = true;
                    continue;
                }
                live = live.saturating_sub(1);
            }
            // Source still eligible (not held, consumed or admitted elsewhere)?
            match self
                .store
                .inspect_execution_window_request_authenticated(browser, conversation, &request)
                .await
            {
                Ok(_) => {}
                Err(RuntimeStoreError::Unauthorized) => {
                    return Err(RuntimeStoreError::Unauthorized)
                }
                Err(RuntimeStoreError::Fenced | RuntimeStoreError::Conflict) => {
                    #[cfg(test)]
                    self.before_write();
                    if !self.still_lent(browser).await {
                        self.queue.pending.store(true, Ordering::Release);
                        return Ok((false, None));
                    }
                    self.withdraw(browser, row, QueuedWindowWithdrawal::InputUnavailable)
                        .await?;
                    progressed = true;
                    continue;
                }
                Err(error) => return Err(error),
            }
            // Event identity is owner-wide; request keys may repeat across conversations.
            if !self.queue.retry_due(&retry_key) {
                continue;
            }
            if later {
                self.queue.pending.store(true, Ordering::Release);
                continue;
            }
            let changes = self
                .config
                .provider_routing
                .as_ref()
                .map(|_| self.queue.changes.subscribe_inbox(conversation));
            let route = self
                .route_operator_policy(browser, &self.config.owner_id, conversation, &request)
                .await;
            let request = match route {
                Ok(PolicyRoute::Admit(request)) => {
                    self.queue.policy_backoff.lock().unwrap().clear(&retry_key);
                    request
                }
                Ok(PolicyRoute::Changed) => {
                    self.queue.policy_backoff.lock().unwrap().clear(&retry_key);
                    continue;
                }
                Ok(PolicyRoute::Waiting) | Err(_) => {
                    let reason = route.err();
                    let alert = self.queue.policy_backoff.lock().unwrap().defer(
                        retry_key,
                        changes.expect("policy routes without configuration admit"),
                        reason.is_some(),
                    );
                    if let Some(reason) = reason {
                        eprintln!("window dispatch deferred: {reason}");
                        if alert {
                            eprintln!("{}", deferred_alert(row, "provider_policy_refused"));
                        }
                    }
                    continue;
                }
            };
            let Some(entry) = self.entry_unless_held(conversation) else {
                continue;
            };
            #[cfg(test)]
            self.before_write();
            // The guard keeps a drain that begins now from being acknowledged
            // before this admission is durable.
            let admitting = self.drain.admitting();
            if admitting.is_none() || self.queue.is_closed() || !self.still_lent(browser).await {
                self.queue.pending.store(true, Ordering::Release);
                return Ok((false, None));
            }
            let owner = self.config.owner_id.clone();
            let result = entry.process(browser, &owner, conversation, &request).await;
            drop(admitting);
            if let Err(reason) = &result {
                // Static local diagnostics only; never provider text or tokens.
                eprintln!("window dispatch refused: {reason}");
                self.close_refused_admission(browser, conversation, &entry)
                    .await;
            }
            match result {
                Ok(_) => {
                    self.queue.settled(&retry_key);
                    self.queue.settled(&reconciliation_key(&retry_key));
                    live += u32::from(fresh);
                    if fresh {
                        self.opening_started(conversation);
                    }
                    progressed = true;
                }
                Err(_) if self.queue.failed(&retry_key) == 3 => {
                    // The occurrence already advanced its timer. Withdrawing it
                    // here silently loses the only durable execution intent.
                    eprintln!("{}", deferred_alert(row, "admission_refused"));
                }
                Err(_) => {}
            }
        }
        Ok((
            progressed,
            self.queue
                .policy_backoff
                .lock()
                .unwrap()
                .schedule(&rows, truncated),
        ))
    }

    /// An intent waits for its conversation's window to be reconciled. It
    /// first tries to close a failed open, as a window request (`process`)
    /// does. Any other window waits for its deadline. The alert names the
    /// window, so the operator can release it. Caller holds `opening`.
    async fn wait_for_reconciliation(
        &self,
        browser: &str,
        row: &ExecutionWindowQueued,
        window: &ExecutionWindowStatus,
    ) {
        let key = reconciliation_key(&row.input_event_id.to_string());
        if !self.queue.retry_due(&key) {
            return;
        }
        if reconciliation_alert_due(self.queue.failed(&key)) {
            eprintln!(
                "{} window={} generation={}",
                deferred_alert(row, "window_reconciliation"),
                window.window_id,
                window.generation
            );
        }
        self.reconcile_failed_open_locked(browser, &row.conversation_id)
            .await;
    }

    /// Free one slot by retiring the oldest idle live window: every role
    /// accepted, nothing pending in Core. Conversations in `keep` (the caller's
    /// own, or any with queued intents) are never reclaimed. Caller holds
    /// `opening`. Idle windows otherwise stay open for follow-ups until expiry.
    pub(super) async fn reclaim_idle(
        &self,
        browser: &str,
        keep: &HashSet<orkestr_v2_contracts::ConversationId>,
    ) -> bool {
        let Ok(live) = self
            .store
            .unresolved_execution_windows_authenticated(browser)
            .await
        else {
            return false;
        };
        let now = now_ms();
        for status in live {
            if status.expires_at_ms <= now || keep.contains(&status.conversation_id) {
                continue;
            }
            let Some(entry) = self.existing(&status.conversation_id) else {
                continue;
            };
            match entry.retire_if_idle(browser).await {
                Ok(true) => return true,
                Ok(false) => {}
                Err(reason) => eprintln!("idle window reclamation failed: {reason}"),
            }
        }
        false
    }

    async fn withdraw(
        &self,
        browser: &str,
        row: &ExecutionWindowQueued,
        reason: QueuedWindowWithdrawal,
    ) -> Result<(), RuntimeStoreError> {
        self.queue.settled(&row.input_event_id.to_string());
        self.queue
            .settled(&reconciliation_key(&row.input_event_id.to_string()));
        let result = self
            .store
            .withdraw_queued_execution_window_authenticated(
                browser,
                &row.conversation_id,
                &row.request_key,
                reason,
            )
            .await?;
        if result.state == orkestr_v2_contracts::QueuedWindowState::Withdrawn {
            let cause = match reason {
                QueuedWindowWithdrawal::InputUnavailable => "input_unavailable",
                QueuedWindowWithdrawal::ReconciliationRequired => "reconciliation_required",
                QueuedWindowWithdrawal::AdmissionRefused => "admission_refused",
            };
            eprintln!("ALERT orkestr-v2-server window_queue_withdrawn conversation={} event={} cause={cause}", row.conversation_id, row.input_event_id);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
