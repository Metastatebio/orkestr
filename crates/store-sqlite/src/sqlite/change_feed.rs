//! Commit-time change notifications for the browser and runtime waiters.
//!
//! Runtime writers send scoped inbox wakes and acceptance wakes after commit.
//! Every pooled connection also gets SQLite update, commit and rollback hooks. The
//! update hook only records that a row of a watched table changed; the commit
//! hook then bumps one shared revision, so a reader learns "something
//! committed" without polling. Rolled back changes are dropped. Lease, session
//! and supervisor heartbeats rewrite rows every second without changing what
//! any page shows, so they never count. The hooks run inside SQLite on the
//! connection's worker thread: they only touch atomics and watch channels,
//! never the connection, and cannot panic.
//!
//! The same hooks also count every committed write transaction (including
//! heartbeats and an empty `BEGIN IMMEDIATE ... COMMIT`) and every explicit
//! transaction rollback. A read transaction that ends with `COMMIT` counts
//! neither. Background loops use [`ChangeFeed::transactions`] to prove they
//! open no write transaction while idle.
use crate::ledger::RaisedSignalCache;
use orkestr_v2_contracts::ConversationId;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::sync::watch;

/// Tables whose writes are liveness bookkeeping only (lease deadlines,
/// supervisor heartbeats, browser and machine sessions).
const IGNORED: [&str; 5] = [
    "auth_sessions",
    "production_supervisors",
    "production_run_leases",
    "fixture_supervisors",
    "fixture_run_leases",
];

/// Tables whose rows can make the browser notifiers send something.
const PUSH: [&str; 4] = [
    "conversation_posts",
    "operator_alerts",
    "push_subscriptions",
    "restricted_approvals",
];

/// Whether a write to `table` can change what a page shows.
pub fn counts(table: &str) -> bool {
    !IGNORED.contains(&table)
}

/// The store's commit revision. A store opened without hooks (upgrade
/// fixtures) never changes it.
#[derive(Clone)]
pub struct ChangeFeed {
    state: Arc<FeedState>,
}

struct FeedState {
    revision: watch::Sender<u64>,
    raised_signals: RaisedSignalCache,
    inbox: Mutex<HashMap<ConversationId, watch::Sender<()>>>,
    acceptance: watch::Sender<()>,
    push: watch::Sender<()>,
    born: Instant,
    /// Milliseconds after `born` of the last counted commit, plus one (zero:
    /// none yet).
    last: AtomicU64,
    /// ORK-902: inputs this process released from a release cut's Stop
    /// boundary hold (`production_runtime::cut_release`), by event id.
    cut_released: Mutex<HashMap<String, CutReleaseMark>>,
    /// Committed write transactions on the pooled connections.
    write_commits: AtomicU64,
    /// Explicit transaction rollbacks (of read or write transactions).
    rollbacks: AtomicU64,
}

/// Transactions ended on the store's pooled connections since it opened.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TransactionCounts {
    /// Committed write transactions, heartbeats included.
    pub write_commits: u64,
    /// Rolled back transactions, read or write. Zero rollbacks and zero write
    /// commits mean no write transaction ran at all.
    pub rollbacks: u64,
}

/// One input released from a release cut's hold by this process (ORK-902):
/// the cut's boundary sequence, and whether it is a timer occurrence (or a
/// task ledger system continuation, which gets the same note).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CutReleaseMark {
    pub(crate) through: i64,
    pub(crate) timer: bool,
}

impl Default for ChangeFeed {
    fn default() -> Self {
        Self {
            state: Arc::new(FeedState {
                revision: watch::channel(0).0,
                raised_signals: RaisedSignalCache::default(),
                inbox: Mutex::default(),
                acceptance: watch::channel(()).0,
                push: watch::channel(()).0,
                born: Instant::now(),
                last: AtomicU64::default(),
                cut_released: Mutex::default(),
                write_commits: AtomicU64::default(),
                rollbacks: AtomicU64::default(),
            }),
        }
    }
}

impl ChangeFeed {
    /// How long ago the last counted commit was (`None`: none since open).
    pub fn quiet_for(&self) -> Option<Duration> {
        match self.state.last.load(Ordering::Relaxed) {
            0 => None,
            at => Some(
                self.state
                    .born
                    .elapsed()
                    .saturating_sub(Duration::from_millis(at - 1)),
            ),
        }
    }
    /// A receiver that wakes after each commit of a counted change.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.state.revision.subscribe()
    }

    pub fn subscribe_inbox(&self, conversation: &ConversationId) -> watch::Receiver<()> {
        let mut inbox = self.state.inbox.lock().unwrap();
        inbox.retain(|_, wake| wake.receiver_count() > 0);
        inbox
            .entry(conversation.clone())
            .or_insert_with(|| watch::channel(()).0)
            .subscribe()
    }

    /// Inbox writers know the conversation and signal it after commit returns.
    pub(crate) fn wake_inbox(&self, conversation: &ConversationId) {
        let wake = self.state.inbox.lock().unwrap().get(conversation).cloned();
        if let Some(wake) = wake {
            wake.send_replace(());
        }
    }

    /// A receiver that wakes only after a commit that changed an approval, a
    /// post, an operator alert or a push subscription.
    pub fn subscribe_push(&self) -> watch::Receiver<()> {
        self.state.push.subscribe()
    }

    pub fn subscribe_acceptance(&self) -> watch::Receiver<()> {
        self.state.acceptance.subscribe()
    }

    /// Also used when the server installs the local handle for an active window.
    pub fn wake_acceptance(&self) {
        self.state.acceptance.send_replace(());
    }
    /// Records that this process released `event` from a release cut's hold
    /// (after the release committed).
    pub(crate) fn mark_cut_released(&self, event: &str, mark: CutReleaseMark) {
        if let Ok(mut marks) = self.state.cut_released.lock() {
            marks.insert(event.to_owned(), mark);
        }
    }
    /// Whether this process released `event` from a release cut's hold.
    pub(crate) fn cut_released(&self, event: &str) -> Option<CutReleaseMark> {
        self.state.cut_released.lock().ok()?.get(event).copied()
    }
    pub(crate) fn raised_signals(&self) -> &RaisedSignalCache {
        &self.state.raised_signals
    }

    /// The current revision (monotonic, wraps only after 2^64 commits).
    pub fn revision(&self) -> u64 {
        *self.state.revision.borrow()
    }

    /// The transactions ended on the pooled connections since open.
    pub fn transactions(&self) -> TransactionCounts {
        TransactionCounts {
            write_commits: self.state.write_commits.load(Ordering::Relaxed),
            rollbacks: self.state.rollbacks.load(Ordering::Relaxed),
        }
    }
    /// Records one committed change (also used by tests and by writers that
    /// change state outside SQLite).
    pub fn bump(&self) {
        let at = u64::try_from(self.state.born.elapsed().as_millis()).unwrap_or(u64::MAX - 1);
        self.state
            .last
            .store(at.saturating_add(1), Ordering::Relaxed);
        self.state.revision.send_modify(|r| *r = r.wrapping_add(1));
    }
    /// Installs the hooks on one new pooled connection.
    pub(crate) async fn install(
        &self,
        connection: &mut sqlx::SqliteConnection,
    ) -> Result<(), sqlx::Error> {
        let pending = Arc::new(AtomicBool::new(false));
        let mut handle = connection.lock_handle().await?;
        let pending_push = Arc::new(AtomicBool::new(false));
        let updated = pending.clone();
        let updated_push = pending_push.clone();
        handle.set_update_hook(move |change| {
            if counts(change.table) {
                updated.store(true, Ordering::Relaxed);
            }
            if PUSH.contains(&change.table) {
                updated_push.store(true, Ordering::Relaxed);
            }
        });
        let committed = pending.clone();
        let committed_push = pending_push.clone();
        let feed = self.clone();
        handle.set_commit_hook(move || {
            // SQLite calls this only for a transaction that holds the write lock.
            feed.state.write_commits.fetch_add(1, Ordering::Relaxed);
            if committed.swap(false, Ordering::Relaxed) {
                feed.bump();
            }
            if committed_push.swap(false, Ordering::Relaxed) {
                feed.state.push.send_replace(());
            }
            // Never turn the commit into a rollback.
            true
        });
        let feed = self.clone();
        handle.set_rollback_hook(move || {
            feed.state.rollbacks.fetch_add(1, Ordering::Relaxed);
            pending.store(false, Ordering::Relaxed);
            pending_push.store(false, Ordering::Relaxed)
        });
        Ok(())
    }
}

impl crate::Store {
    pub(crate) async fn commit_inbox(
        &self,
        tx: sqlx::Transaction<'_, sqlx::Sqlite>,
        conversation: &ConversationId,
    ) -> Result<(), sqlx::Error> {
        tx.commit().await?;
        self.changes.wake_inbox(conversation);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heartbeat_tables_do_not_count() {
        for table in IGNORED {
            assert!(!counts(table), "{table}");
        }
        for table in [
            "events",
            "messages",
            "production_runs",
            "sidebar_read_marks",
        ] {
            assert!(counts(table), "{table}");
        }
    }

    #[tokio::test]
    async fn pooled_commits_count_and_heartbeats_and_rollbacks_do_not() {
        let case = crate::conversation_resources::tests_settings::Case::new().await;
        let feed = case.store.changes().clone();
        let mut receiver = feed.subscribe();
        receiver.borrow_and_update();
        // A browser session is a heartbeat-class write.
        case.store
            .save_session(&"a".repeat(64), &case.owner)
            .await
            .unwrap();
        assert!(!receiver.has_changed().unwrap(), "sessions do not count");
        // A conversation the owner creates does.
        let before = feed.revision();
        case.conversation("live-feed").await;
        assert!(feed.revision() > before, "a committed change counts");
        // A rolled back write does not.
        let before = feed.revision();
        let mut tx = case.store.pool.begin().await.unwrap();
        sqlx::query("UPDATE conversations SET sequence=sequence WHERE owner_id=?")
            .bind(case.owner.to_string())
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.rollback().await.unwrap();
        assert_eq!(feed.revision(), before, "a rollback does not count");
        case.finish().await;
    }

    #[tokio::test]
    async fn write_commits_and_rollbacks_are_counted_and_read_commits_are_not() {
        let case = crate::conversation_resources::tests_settings::Case::new().await;
        let feed = case.store.changes().clone();
        let start = feed.transactions();
        // A read transaction that commits counts as nothing.
        let mut tx = case.store.pool.begin().await.unwrap();
        sqlx::query("SELECT count(*) FROM conversations")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        // An autocommit read counts as nothing either.
        sqlx::query("SELECT count(*) FROM conversations")
            .execute(&case.store.pool)
            .await
            .unwrap();
        assert_eq!(feed.transactions(), start);
        // An empty write transaction holds the write lock and counts.
        let tx = case.store.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(feed.transactions().write_commits, start.write_commits + 1);
        // A rolled back write transaction counts as a rollback.
        let tx = case.store.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        tx.rollback().await.unwrap();
        assert_eq!(feed.transactions().rollbacks, start.rollbacks + 1);
        case.finish().await;
    }

    #[tokio::test]
    async fn push_work_wakes_only_for_its_own_tables() {
        let case = crate::conversation_resources::tests_settings::Case::new().await;
        let mut work = case.store.changes().subscribe_push();
        work.borrow_and_update();
        let chat = case.conversation("push-work").await;
        assert!(!work.has_changed().unwrap(), "ordinary chat work");
        let insert = "INSERT INTO conversation_posts(id,owner_id,conversation_id,request_key,author,label,text,after_sequence,created_ms)
             VALUES('00000000-0000-4000-8000-000000000001',?,?,'key','operator','Synthetic','text',0,1)";
        let mut tx = case.store.pool.begin().await.unwrap();
        sqlx::query(insert)
            .bind(case.owner.to_string())
            .bind(chat.to_string())
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.rollback().await.unwrap();
        assert!(!work.has_changed().unwrap(), "rolled back");
        sqlx::query(insert)
            .bind(case.owner.to_string())
            .bind(chat.to_string())
            .execute(&case.store.pool)
            .await
            .unwrap();
        assert!(work.has_changed().unwrap());
        case.finish().await;
    }

    #[test]
    fn a_bump_wakes_subscribers() {
        let feed = ChangeFeed::default();
        let mut receiver = feed.subscribe();
        assert_eq!(feed.revision(), 0);
        assert_eq!(feed.quiet_for(), None);
        feed.bump();
        assert!(receiver.has_changed().unwrap());
        assert_eq!(*receiver.borrow_and_update(), 1);
        assert!(feed.quiet_for().unwrap() < Duration::from_secs(5));
    }
}
