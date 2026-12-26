//! The Core WhatsApp egress runtime of one physical account.
//!
//! The route selector starts it only after Core took the account over
//! (`whatsapp_route owner=core`); while the adapter route owns the account,
//! nothing here runs. It holds the egress authority (a reserved supervisor
//! context authenticated with its own machine credential, and one automatic
//! reply route per manifest binding), a producer that turns Core state (run
//! replies, command answers, notices, conversation posts, timer digests) into
//! queued sends for every bound binding, and a dispatcher that writes due
//! sends to the account's current leaf session. Every attempt is reserved in
//! the Store before its bytes are handed to the connection, and every Store
//! fence (sender grant, binding, owner permission, policy revision, export
//! plan) is checked again in that transaction.
//!
//! `RUNTIME_BLOCKERS` names what the switched layout still lacks. The
//! hard-switch prep refuses a cut release while the server's
//! `--whatsapp-egress-blockers` count is not zero.

mod authority;
mod dispatch;
mod footer;
mod produce;
mod renewal;
pub(crate) mod since;
#[cfg(test)]
mod tests;

pub use authority::{EgressAuthority, EgressCredential, CONFIG_ENV};

use crate::whatsapp::egress::observer::work::SharedNotices;
use crate::whatsapp::leaf_link::LeafLinks;
use orkestr_v2_contracts::ConversationId;
use orkestr_v2_store_sqlite::{whatsapp_egress::AnswersSince, AutomaticReplyProducer, Store};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// For M3 (PR2), before `egress_permission` is removed: the handover fence
/// covers only the owner, the account and the manifest, and a reversal does
/// not touch `automatic_reply_routes`. A reversal followed by a re-cut with the
/// same manifest would re-enable the previous grant without the new cut's grant.
/// Add the cut generation to the fence, or disable the account's egress routes
/// in `switch_all_whatsapp_routes_to_legacy`, and consider deriving the fence
/// in the Store from the enrolled manifest digest. Not built here.
///
/// Runtime pieces the switched layout needs before Core can carry the
/// account's output, with the reason each is still missing.
pub const RUNTIME_BLOCKERS: &[(&str, &str)] = &[];

/// Shared by the dispatcher and the leaf connections of the account.
pub type EgressHandle = Arc<EgressShared>;

/// The producer's store work since the runtime started.
#[derive(Debug, Default)]
pub struct ProducerStats {
    /// Work reads: one autocommit statement each.
    pub(crate) work_reads: AtomicU64,
    /// Binding passes (observer slices, posts and digests of one binding).
    pub(crate) binding_passes: AtomicU64,
    /// Restarts of the producer task after it ended.
    pub(crate) restarts: AtomicU64,
}

impl ProducerStats {
    /// `(work_reads, binding_passes)`.
    pub fn counts(&self) -> (u64, u64) {
        (
            self.work_reads.load(Ordering::Relaxed),
            self.binding_passes.load(Ordering::Relaxed),
        )
    }

    /// Restarts of the producer task after it ended.
    pub fn restarts(&self) -> u64 {
        self.restarts.load(Ordering::Relaxed)
    }
}

pub struct EgressShared {
    account: String,
    /// The reviewed handover the routes are granted under (owner, account,
    /// manifest); a grant carries across restarts only under the same fence.
    fence: String,
    /// The export cut the routes are granted for (the handover's generation).
    cut_generation: i64,
    export_root: PathBuf,
    /// Core's home directory, which keeps the record of [`since`].
    home: PathBuf,
    /// See [`since`]; empty until a route is granted, and where a time could
    /// not be read or recorded.
    answers_since: RwLock<AnswersSince>,
    /// Every manifest binding and its conversation. Only these get a route.
    bindings: RwLock<BTreeMap<String, ConversationId>>,
    authority: RwLock<Option<Arc<EgressAuthority>>>,
    pub(crate) producer_stats: ProducerStats,
    /// Each binding's work notices, shared by the producer's work slice
    /// (which records them) and the dispatcher's sender (which admits a work
    /// send only against them).
    work_notices: std::sync::Mutex<BTreeMap<String, SharedNotices>>,
    /// Test only: the producer task panics once at its next start.
    #[cfg(test)]
    pub(crate) panic_run: std::sync::atomic::AtomicBool,
}

impl EgressShared {
    pub fn new(
        account: &str,
        fence: String,
        cut_generation: i64,
        export_root: PathBuf,
        home: PathBuf,
        bindings: BTreeMap<String, ConversationId>,
    ) -> EgressHandle {
        Arc::new(Self {
            account: account.to_owned(),
            fence,
            cut_generation,
            export_root,
            home,
            answers_since: RwLock::default(),
            bindings: RwLock::new(bindings),
            authority: RwLock::new(None),
            producer_stats: ProducerStats::default(),
            work_notices: std::sync::Mutex::new(BTreeMap::new()),
            #[cfg(test)]
            panic_run: std::sync::atomic::AtomicBool::new(false),
        })
    }

    pub fn account(&self) -> &str {
        &self.account
    }

    pub fn fence(&self) -> &str {
        &self.fence
    }

    pub fn cut_generation(&self) -> i64 {
        self.cut_generation
    }

    /// Core's agent export root, for reply files.
    pub fn export_root(&self) -> &Path {
        &self.export_root
    }

    /// The times from which answers to host results and notes are sent.
    pub fn answers_since(&self) -> AnswersSince {
        *self.answers_since.read().unwrap()
    }

    /// The producer's store work so far.
    pub fn producer_stats(&self) -> &ProducerStats {
        &self.producer_stats
    }

    /// The binding's shared work notices.
    pub(crate) fn work_notices(&self, binding_id: &str) -> SharedNotices {
        self.work_notices
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(binding_id.to_owned())
            .or_default()
            .clone()
    }

    /// The bound bindings now: the manifest's and every chat joined later.
    pub fn bindings(&self) -> BTreeMap<String, ConversationId> {
        self.bindings.read().unwrap().clone()
    }

    /// Add a chat created after the cut, then bind and grant its route when
    /// the authority is already running (otherwise the authority binds it at
    /// its start). A refused bind or grant is an error: the chat has no route.
    pub async fn add_binding(
        &self,
        binding_id: &str,
        conversation: ConversationId,
    ) -> Result<(), &'static str> {
        self.bindings
            .write()
            .unwrap()
            .insert(binding_id.to_owned(), conversation.clone());
        match self.authority() {
            Some(authority) => {
                authority.bind_one(self, binding_id, &conversation).await?;
                self.record_start();
                Ok(())
            }
            None => Ok(()),
        }
    }

    /// Take an archived chat's bindings out: no route, no producer.
    pub fn remove_conversation(&self, conversation: &ConversationId) {
        let mut bindings = self.bindings.write().unwrap();
        let authority = self.authority();
        bindings.retain(|binding, bound| {
            let keep = bound != conversation;
            if !keep {
                if let Some(authority) = &authority {
                    authority.release(binding);
                }
            }
            keep
        });
    }

    /// The current authority, once the egress supervisor holds its lease.
    pub fn authority(&self) -> Option<Arc<EgressAuthority>> {
        self.authority.read().unwrap().clone()
    }

    /// Core serves from here on when a route was granted: every earlier step
    /// of the start (listener, cut, credential, lease) succeeded.
    pub(crate) fn install(&self, authority: Option<Arc<EgressAuthority>>) {
        if let Some(authority) = &authority {
            *self.answers_since.write().unwrap() = AnswersSince::default();
            if authority.route_count() > 0 {
                self.record_start();
            }
        }
        *self.authority.write().unwrap() = authority;
    }

    /// Read or record [`since`] once a route is granted.
    fn record_start(&self) {
        let mut current = self.answers_since.write().unwrap();
        let AnswersSince {
            host_results,
            notes,
        } = &mut *current;
        for (since, file, alert) in [
            (host_results, since::FILE, "host_result"),
            (notes, since::NOTES, "note"),
        ] {
            if since.is_none() {
                let now_ms = crate::deploy_drain::now_ms();
                *since = since::read_or_record(&self.home, file, self.cut_generation, now_ms)
                    .inspect_err(|error| {
                        eprintln!(
                            "ALERT whatsapp_egress_{alert}_answers_off reason={:?}",
                            error.kind()
                        )
                    })
                    .ok();
            }
        }
    }

    /// The sender view of one manifest binding with a bound route.
    pub fn sender(&self, binding_id: &str) -> Option<BindingSender> {
        let authority = self.authority()?;
        let producer = authority.producer(binding_id)?;
        Some(BindingSender {
            producer,
            authority,
            export_root: self.export_root.clone(),
        })
    }
}

/// Everything a `ReplyTransport` needs for one binding.
pub struct BindingSender {
    producer: Arc<AutomaticReplyProducer>,
    authority: Arc<EgressAuthority>,
    export_root: PathBuf,
}

impl BindingSender {
    pub fn store(&self) -> &Store {
        self.authority.store()
    }

    pub fn credential(&self) -> &str {
        self.authority.credential()
    }

    pub fn producer(&self) -> &AutomaticReplyProducer {
        // `EgressShared::sender` only builds a view for a bound binding.
        &self.producer
    }

    pub fn export_root(&self) -> &Path {
        &self.export_root
    }
}

/// The running egress tasks of one account.
pub struct EgressRuntime {
    shared: EgressHandle,
    stop: watch::Sender<bool>,
    tasks: Vec<JoinHandle<()>>,
}

impl EgressRuntime {
    /// Start the authority, the producer and the dispatcher. Call only after
    /// Core owns the account. `app` gives the producer Core's execution
    /// window, release records and attachment export; without it the producer
    /// applies its Core decisions through the store alone.
    pub fn start(
        shared: EgressHandle,
        store: Store,
        links: LeafLinks,
        credential: EgressCredential,
        app: Option<crate::AppState>,
    ) -> Self {
        let (stop, stopped) = watch::channel(false);
        let window = app
            .as_ref()
            .and_then(|app| app.window_controller.as_ref())
            .map(Arc::downgrade);
        let tasks = vec![
            tokio::spawn(authority::run(
                shared.clone(),
                store.clone(),
                credential,
                window,
                stopped.clone(),
            )),
            tokio::spawn(produce::supervise(
                shared.clone(),
                store.clone(),
                app,
                stopped.clone(),
            )),
            tokio::spawn(dispatch::run(shared.clone(), store, links, stopped)),
        ];
        eprintln!(
            "whatsapp_egress dispatcher=on bindings={} blockers={}",
            shared.bindings().len(),
            RUNTIME_BLOCKERS.len()
        );
        eprintln!(
            "whatsapp_egress producer=on bindings={}",
            shared.bindings().len()
        );
        Self {
            shared,
            stop,
            tasks,
        }
    }

    pub fn shared(&self) -> &EgressHandle {
        &self.shared
    }

    /// Stop producing and dispatching, then release the egress lease.
    pub async fn shutdown(self) {
        let _ = self.stop.send(true);
        for task in self.tasks {
            let _ = task.await;
        }
    }
}
