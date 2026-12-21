//! The Core WhatsApp egress runtime of one physical account.
//!
//! The route selector starts it only after Core took the account over
//! (`whatsapp_route owner=core`); while the adapter route owns the account,
//! nothing here runs. It holds the egress authority (a reserved supervisor
//! context authenticated with its own machine credential, and one automatic
//! reply route per manifest binding) and a dispatcher that writes due sends
//! to the account's current leaf session. Every attempt is reserved in the
//! Store before its bytes are handed to the connection, and every Store fence
//! (sender grant, binding, owner permission, policy revision, export plan) is
//! checked again in that transaction.
//!
//! `RUNTIME_BLOCKERS` names what the switched layout still lacks. The
//! hard-switch prep refuses a cut release while the server's
//! `--whatsapp-egress-blockers` count is not zero.

mod authority;
mod dispatch;
#[cfg(test)]
mod tests;

pub use authority::{EgressAuthority, EgressCredential, CONFIG_ENV};

use crate::whatsapp::leaf_link::LeafLinks;
use orkestr_v2_contracts::ConversationId;
use orkestr_v2_store_sqlite::{AutomaticReplyProducer, Store};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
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
pub const RUNTIME_BLOCKERS: &[(&str, &str)] = &[
    (
        "egress_permission",
        "the cut does not yet grant automatic reply permission to the manifest bindings",
    ),
    (
        "export_cut",
        "the switch does not yet open the export cut or seal the reversal inventory",
    ),
    (
        "export_producers",
        "observer and producers do not yet queue through export plans",
    ),
];

/// Shared by the dispatcher and the leaf connections of the account.
pub type EgressHandle = Arc<EgressShared>;

pub struct EgressShared {
    account: String,
    /// The reviewed handover the routes are granted under (owner, account,
    /// manifest); a grant carries across restarts only under the same fence.
    fence: String,
    /// The export cut the routes are granted for (the handover's generation).
    cut_generation: i64,
    export_root: PathBuf,
    /// Every manifest binding and its conversation. Only these get a route.
    bindings: BTreeMap<String, ConversationId>,
    authority: RwLock<Option<Arc<EgressAuthority>>>,
}

impl EgressShared {
    pub fn new(
        account: &str,
        fence: String,
        cut_generation: i64,
        export_root: PathBuf,
        bindings: BTreeMap<String, ConversationId>,
    ) -> EgressHandle {
        Arc::new(Self {
            account: account.to_owned(),
            fence,
            cut_generation,
            export_root,
            bindings,
            authority: RwLock::new(None),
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

    pub fn bindings(&self) -> &BTreeMap<String, ConversationId> {
        &self.bindings
    }

    /// The current authority, once the egress supervisor holds its lease.
    pub fn authority(&self) -> Option<Arc<EgressAuthority>> {
        self.authority.read().unwrap().clone()
    }

    pub(crate) fn install(&self, authority: Option<Arc<EgressAuthority>>) {
        *self.authority.write().unwrap() = authority;
    }

    /// The sender view of one manifest binding with a bound route.
    pub fn sender(&self, binding_id: &str) -> Option<BindingSender> {
        let authority = self.authority()?;
        authority.producer(binding_id)?;
        Some(BindingSender {
            authority,
            binding_id: binding_id.to_owned(),
            export_root: self.export_root.clone(),
        })
    }
}

/// Everything a `ReplyTransport` needs for one binding.
pub struct BindingSender {
    authority: Arc<EgressAuthority>,
    binding_id: String,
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
        self.authority
            .producer(&self.binding_id)
            .expect("bound binding")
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
    /// Start the authority and the dispatcher. Call only after Core owns the
    /// account.
    pub fn start(
        shared: EgressHandle,
        store: Store,
        links: LeafLinks,
        credential: EgressCredential,
    ) -> Self {
        let (stop, stopped) = watch::channel(false);
        let tasks = vec![
            tokio::spawn(authority::run(
                shared.clone(),
                store.clone(),
                credential,
                stopped.clone(),
            )),
            tokio::spawn(dispatch::run(shared.clone(), store, links, stopped)),
        ];
        eprintln!(
            "whatsapp_egress dispatcher=on bindings={} blockers={}",
            shared.bindings.len(),
            RUNTIME_BLOCKERS.len()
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

    /// Stop dispatching, then release the egress lease.
    pub async fn shutdown(self) {
        let _ = self.stop.send(true);
        for task in self.tasks {
            let _ = task.await;
        }
    }
}
