//! Write due sends to the account's current leaf session.
//!
//! Each pass lists at most one due send per binding and hands it to
//! `ReplyTransport::send`, which reserves the attempt and permits one
//! non-blocking write to the connection's outbox inside the Store
//! transaction. Sends of a manifest binding without an enrolled egress
//! policy, and sends of any binding outside the manifest, are refused here
//! and stay queued. A write the outbox refuses ends the connection: the
//! disconnect retires the grant and the attempt becomes `terminal_unknown`,
//! which is never dispatched again.

use super::authority::{short, EgressAuthority};
use super::EgressHandle;
use crate::whatsapp::automatic_reply_transport::ReplyTransport;
use crate::whatsapp::leaf_link::LeafLinks;
use orkestr_v2_application::runtime::RuntimeStoreError;
use orkestr_v2_store_sqlite::whatsapp_egress::DispatchCandidate;
use orkestr_v2_store_sqlite::{AutomaticReplyProducer, Store};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

pub(super) const TICK: Duration = Duration::from_millis(250);
const PAGE: u16 = 64;
/// Pages one pass may read while refused bindings are skipped.
const MAX_PAGES: usize = 16;

/// Why a send is held back before any attempt is reserved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Refusal {
    /// A manifest binding without an enrolled egress policy.
    PolicyMissing,
    /// The binding is not in the manifest, so it has no egress route.
    NotEnrolled,
    /// The binding's route could not be bound.
    RouteUnbound,
}

impl Refusal {
    fn reason(self) -> &'static str {
        match self {
            Self::PolicyMissing => "policy_missing",
            Self::NotEnrolled => "binding_not_enrolled",
            Self::RouteUnbound => "route_unbound",
        }
    }
}

pub(super) struct Dispatcher {
    shared: EgressHandle,
    store: Store,
    links: LeafLinks,
    /// Each refusal is reported once per binding and process.
    reported: BTreeSet<(String, Refusal)>,
}

impl Dispatcher {
    pub(super) fn new(shared: EgressHandle, store: Store, links: LeafLinks) -> Self {
        Self {
            shared,
            store,
            links,
            reported: BTreeSet::new(),
        }
    }

    async fn admit(&self, candidate: &DispatchCandidate) -> Result<(), Refusal> {
        let binding = &candidate.scope.binding_id;
        if !self.shared.bindings().contains_key(binding) {
            return Err(Refusal::NotEnrolled);
        }
        match self.store.whatsapp_egress_policy(&candidate.scope).await {
            Ok(policy) if policy.revision > 0 => Ok(()),
            // A failed read is refused like a missing policy.
            _ => Err(Refusal::PolicyMissing),
        }
    }

    fn report(&mut self, binding: &str, refusal: Refusal) {
        if self.reported.insert((binding.to_owned(), refusal)) {
            eprintln!(
                "ALERT whatsapp_egress_send_refused binding={} reason={}",
                short(binding),
                refusal.reason()
            );
        }
    }

    /// The sends this pass may dispatch, each with its binding's producer.
    /// A refused binding keeps its queued send, so it is excluded from the
    /// next page: a page full of held bindings must not hide the sends behind it.
    async fn admitted(
        &mut self,
        authority: &EgressAuthority,
    ) -> Result<Vec<(DispatchCandidate, Arc<AutomaticReplyProducer>)>, RuntimeStoreError> {
        let mut held: Vec<String> = Vec::new();
        let mut admitted = Vec::new();
        for _ in 0..MAX_PAGES {
            let page = self
                .store
                .whatsapp_dispatch_candidates(self.shared.account(), PAGE, &held)
                .await?;
            let full = page.len() >= usize::from(PAGE);
            let mut refused = false;
            for candidate in page {
                let binding = candidate.scope.binding_id.clone();
                let refusal = match self.admit(&candidate).await {
                    Err(refusal) => Some(refusal),
                    Ok(()) => match authority.producer(&binding) {
                        Some(producer) => {
                            admitted.push((candidate, producer));
                            None
                        }
                        None => Some(Refusal::RouteUnbound),
                    },
                };
                if let Some(refusal) = refusal {
                    self.report(&binding, refusal);
                    held.push(binding);
                    refused = true;
                }
            }
            if !(full && refused) {
                break;
            }
        }
        Ok(admitted)
    }

    /// One pass; returns the number of sends handed to the leaf.
    pub(super) async fn pass(&mut self) -> usize {
        let Some(authority) = self.shared.authority() else {
            return 0;
        };
        let Some(link) = self.links.current(self.shared.account()) else {
            return 0;
        };
        // A link whose write failed stays registered until its read loop
        // ends; nothing may be reserved on it in the meantime.
        if !link.is_open() {
            return 0;
        }
        let Some(peer) = link.sender_peer() else {
            return 0;
        };
        let candidates = match self.admitted(authority.as_ref()).await {
            Ok(candidates) => candidates,
            Err(error) => {
                eprintln!("whatsapp_egress candidates_unavailable reason={error:?}");
                return 0;
            }
        };
        let mut sent = 0;
        for (candidate, producer) in candidates {
            let binding = candidate.scope.binding_id.clone();
            // The work notices the producer recorded admit this binding's
            // work sends; without them every work send would be refused.
            let transport = ReplyTransport::new(
                &self.store,
                authority.store(),
                &producer,
                authority.credential(),
                peer.clone(),
                &self.shared.export_root,
            )
            .with_work_notices(self.shared.work_notices(&binding))
            .with_host_answers_since(self.shared.host_answers_since_ms());
            match transport
                .send(&candidate.send_id, |frame| {
                    link.try_send_frame(frame.to_vec())
                })
                .await
            {
                Ok(Ok(())) => sent += 1,
                Ok(Err(_)) => {
                    // The attempt is recorded; the connection must not carry
                    // anything after an incomplete hand-off. The link is dead
                    // now, so no later send is reserved on it.
                    eprintln!("whatsapp_egress write_failed binding={}", short(&binding));
                    link.shutdown().await;
                    return sent;
                }
                // Not ready, not granted, fenced by policy or plan: retried
                // on a later pass, never written. An error after the attempt
                // was reserved has already been recorded as `not_attempted`
                // by the transport, so the send retries under a new attempt.
                Err(RuntimeStoreError::Fenced) => {}
                Err(error) => eprintln!(
                    "whatsapp_egress dispatch_failed binding={} reason={error:?}",
                    short(&binding)
                ),
            }
        }
        sent
    }
}

pub(super) async fn run(
    shared: EgressHandle,
    store: Store,
    links: LeafLinks,
    mut stop: watch::Receiver<bool>,
) {
    let mut dispatcher = Dispatcher::new(shared, store, links);
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = stop.changed() => break,
            _ = tick.tick() => {
                dispatcher.pass().await;
            }
        }
    }
}
