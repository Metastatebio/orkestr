//! Turn Core state into queued WhatsApp sends, driven by work.
//!
//! The producer ticks once a second and normally does nothing. It reads the
//! store only when something may have changed: after a counted commit (the
//! store's change feed), when a binding is due again, or every 30 seconds as
//! a fallback. That read is one autocommit statement
//! ([`Store::whatsapp_egress_work`]) that fingerprints every binding's
//! sources. Only a binding whose fingerprint changed, or that is due, gets a
//! pass. A pass runs the observer slices (command answers, run replies,
//! in-run updates, notices, work notices, acknowledgements), then the
//! conversation posts. The route check and every read are
//! read transactions, so a write transaction is opened only to enqueue an
//! output or apply a Core decision.
//!
//! A binding is due again on the next tick after it queued an output or
//! applied a Core action, every two seconds while it has clock-driven work
//! (a running Deep run, a proposal awaiting acceptance, an unresolved window
//! or a queued input) or after a failed slice, and every 30 seconds while a
//! queued send still waits for its delivery state. A refused route is
//! alerted ([`super::super::fence_alerts`]) and retried when the binding's
//! fingerprint changes. A binding without a route, egress binding or policy
//! is skipped and alerted once.
//!
//! A panic in one binding's pass is caught: it is alerted as
//! `ALERT whatsapp_egress_producer_panicked`, the binding's state is dropped
//! and the binding is skipped for a growing back-off while the others keep
//! running. [`supervise`] restarts the whole task with an alert if it ends
//! while the runtime still runs, and logs `whatsapp_egress producer=down`
//! so no earlier `producer=ready` line stands for a dead producer.
//!
//! The observer state belongs to the authority it was built under: a new
//! authority (a fresh incarnation with new producers) starts every binding
//! over from its switch point, where queued outputs are skipped.
//!
//! After every bound binding had a pass under an authority, and whenever the
//! counts change, one line reports how many Core sends for:
//! `whatsapp_egress producer=ready bindings=N open=N skipped=0`. The cut and
//! its rehearsal require `open` to equal `bindings`.

use super::authority::{short, EgressAuthority};
use super::connected_apps::AppAudience;
use super::footer::{self, Telemetry};
use super::EgressHandle;
use crate::whatsapp::egress::observer::{
    self, apply_core::CoreEffects, store_view::StoreView, BindingPolicy, ObserverState,
};
use crate::whatsapp::egress::relay;
use crate::whatsapp::egress::sources::{self, RelaySettings};
use crate::whatsapp::rendering::{DebugFooter, ProviderQuota};
use crate::AppState;
use futures_util::FutureExt;
use orkestr_v2_contracts::{ConversationId, ConversationSettings, OwnerId};
use orkestr_v2_store_sqlite::whatsapp_egress::{EgressWork, SendScope};
use orkestr_v2_store_sqlite::{AutomaticReplyProducer, Store};
use std::collections::{BTreeMap, BTreeSet};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// How often the producer decides whether anything is due.
pub(super) const TICK: Duration = Duration::from_secs(1);
/// A binding with clock-driven work, or a failed slice, is driven this often.
pub(super) const LIVE_PASS: Duration = Duration::from_secs(2);
/// Without any commit the work read still runs this often.
pub(super) const QUIET_READ: Duration = Duration::from_secs(30);
/// A binding whose queued sends wait for their delivery state is driven
/// again this often.
pub(super) const DELIVERY_PASS: Duration = Duration::from_secs(30);
/// The first back-off after a binding's pass panicked; it doubles up to
/// [`MAX_BACKOFF`].
const FIRST_BACKOFF: Duration = Duration::from_secs(30);
const MAX_BACKOFF: Duration = Duration::from_secs(600);
/// The pause before the supervisor restarts an ended producer task.
const RESTART: Duration = Duration::from_secs(5);

/// What one binding pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Produced {
    /// The observer pass completed and neither the route nor an enqueue was
    /// refused.
    pub open: bool,
    /// Outputs the observer queued.
    pub observed: usize,
    pub posts: usize,
    /// Core decisions the observer applied (accept, re-admit, retire).
    pub core: usize,
    /// Slices that failed this pass.
    pub failed: usize,
    /// A queued send still waits for its delivery state.
    pub unsettled: bool,
    /// An input still waits for its answer: if nothing works on it, no commit
    /// would wake the binding to say so.
    pub waiting: bool,
    /// The pass read as much as one pass may; the rest follows at once.
    pub behind: bool,
}

impl Produced {
    fn progressed(&self) -> bool {
        self.observed + self.posts + self.core > 0
    }
}

/// A bound binding's state after its last pass.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Status {
    Open,
    Refused,
    Skipped,
}

/// `(bindings, open, skipped)` of a complete pass.
type Summary = (usize, usize, usize);

/// One binding's Core identity, reviewed policy and observer state.
struct Tracked {
    scope: SendScope,
    owner: OwnerId,
    conversation: ConversationId,
    revision: i64,
    policy: BindingPolicy,
    state: ObserverState,
    /// The work fingerprint the last pass ran under.
    fingerprint: Option<String>,
    /// When the binding is driven again without a fingerprint change.
    due: Option<Instant>,
}

/// The pass-wide footer inputs, read once per pass with work.
struct PassFooter {
    quota: BTreeMap<String, (ProviderQuota, ProviderQuota)>,
    telemetry: (u32, u32),
}

pub(super) struct Producer {
    shared: EgressHandle,
    store: Store,
    app: Option<AppState>,
    /// A stopping runtime ends the pass at the next binding.
    stop: Option<watch::Receiver<bool>>,
    /// The authority the tracked state was built under.
    authority: Option<Arc<EgressAuthority>>,
    tracked: BTreeMap<String, Tracked>,
    status: BTreeMap<String, Status>,
    /// Each skip and each failing slice is reported once per binding until
    /// the binding passes again.
    reported: BTreeSet<(String, String)>,
    /// The last summary logged under the current authority.
    summary: Option<Summary>,
    /// Bindings whose pass panicked: skipped until the instant, with the
    /// current back-off.
    backoff: BTreeMap<String, (Instant, Duration)>,
    /// The store commit revision the last work read covered.
    read_revision: Option<u64>,
    next_read: Instant,
    telemetry: Telemetry,
    started: Instant,
    /// Test only: the binding whose next pass panics.
    #[cfg(test)]
    panic_next: Option<String>,
    /// Test only: every pass over a binding takes this long.
    #[cfg(test)]
    pace: Duration,
    /// Test only: the bindings driven so far, in order.
    #[cfg(test)]
    driven: Vec<String>,
}

#[cfg(test)]
impl Producer {
    /// Make `binding`'s next pass panic.
    pub(super) fn panic_next(&mut self, binding: &str) {
        self.panic_next = Some(binding.to_owned());
    }

    pub(super) fn set_pace(&mut self, pace: Duration) {
        self.pace = pace;
    }

    pub(super) fn driven(&self) -> &[String] {
        &self.driven
    }

    /// Make every tracked binding and back-off due now.
    pub(super) fn force_due(&mut self) {
        let now = Instant::now();
        for tracked in self.tracked.values_mut() {
            tracked.due = Some(now);
        }
        for (until, _) in self.backoff.values_mut() {
            *until = now;
        }
    }

    /// The last logged `(bindings, open, skipped)`.
    pub(super) fn last_summary(&self) -> Option<(usize, usize, usize)> {
        self.summary
    }

    /// Whether `binding` is backed off after a panic.
    pub(super) fn backed_off(&self, binding: &str) -> bool {
        self.backoff.contains_key(binding)
    }
}

impl Producer {
    pub(super) fn new(shared: EgressHandle, store: Store, app: Option<AppState>) -> Self {
        Self {
            shared,
            store,
            app,
            stop: None,
            authority: None,
            tracked: BTreeMap::new(),
            status: BTreeMap::new(),
            reported: BTreeSet::new(),
            summary: None,
            backoff: BTreeMap::new(),
            read_revision: None,
            next_read: Instant::now(),
            telemetry: Telemetry::default(),
            started: Instant::now(),
            #[cfg(test)]
            panic_next: None,
            #[cfg(test)]
            pace: Duration::ZERO,
            #[cfg(test)]
            driven: Vec::new(),
        }
    }

    /// Alert `key` (`what` or `what:slice`) for `binding` once until the
    /// binding passes again.
    fn report(&mut self, binding: &str, key: &str, detail: &str) {
        if self.reported.insert((binding.to_owned(), key.to_owned())) {
            let what = key.split(':').next().unwrap_or(key);
            eprintln!(
                "ALERT whatsapp_egress_producer_{what} binding={}{detail}",
                short(binding)
            );
        }
    }

    fn cleared(&mut self, binding: &str) {
        self.reported.retain(|(reported, _)| reported != binding);
    }

    fn reset(&mut self, authority: Option<Arc<EgressAuthority>>) {
        self.authority = authority;
        self.tracked.clear();
        self.status.clear();
        self.summary = None;
        self.read_revision = None;
    }

    /// Whether this tick reads the store at all.
    fn read_due(&self, now: Instant) -> bool {
        self.read_revision != Some(self.store.changes().revision())
            || now >= self.next_read
            || self
                .tracked
                .values()
                .any(|tracked| tracked.due.is_some_and(|due| due <= now))
            || self.backoff.values().any(|(until, _)| *until <= now)
    }

    fn pass_ends_early(&self) -> bool {
        false
    }

    /// The order of one pass: chats this producer already knows (cheap, and
    /// only driven with news), then the others, those being worked on first
    /// and the ones worked on last before the rest.
    fn order<'a, T>(
        &self,
        bindings: &'a BTreeMap<String, T>,
        work: &BTreeMap<String, EgressWork>,
    ) -> Vec<&'a String> {
        let mut order: Vec<&String> = bindings.keys().collect();
        order.sort_by_key(|binding| {
            let row = work.get(*binding);
            std::cmp::Reverse((
                self.tracked.contains_key(*binding),
                row.is_some_and(|row| row.live),
                row.and_then(|row| row.runs.last_deadline_ms),
            ))
        });
        order
    }

    /// One tick; returns what each driven binding queued. An idle tick
    /// touches no table.
    pub(super) async fn pass(&mut self) -> BTreeMap<String, Produced> {
        let mut produced = BTreeMap::new();
        let Some(authority) = self.shared.authority() else {
            if self.authority.is_some() {
                self.reset(None);
            }
            return produced;
        };
        if !self
            .authority
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &authority))
        {
            self.reset(Some(authority.clone()));
        }
        let now = Instant::now();
        if !self.read_due(now) {
            return produced;
        }
        // Taken before the read: a commit during the read triggers another.
        let revision = self.store.changes().revision();
        self.shared
            .producer_stats
            .work_reads
            .fetch_add(1, Ordering::Relaxed);
        let work = match self.store.whatsapp_egress_work(self.shared.account()).await {
            Ok(work) => work,
            Err(error) => {
                self.report("*", "work_unreadable", &format!(" reason={error:?}"));
                self.next_read = now + LIVE_PASS;
                return produced;
            }
        };
        self.reported
            .retain(|(binding, key)| !(binding == "*" && key == "work_unreadable"));
        self.read_revision = Some(revision);
        self.next_read = now + QUIET_READ;
        let work: BTreeMap<String, EgressWork> = work
            .into_iter()
            .map(|row| (row.binding_id.clone(), row))
            .collect();
        let bindings = self.shared.bindings();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as i64);
        let monotonic_ms = self.started.elapsed().as_millis() as i64;
        let mut pass_footer: Option<PassFooter> = None;
        let mut complete = true;
        let mut opened = false;
        let _ = self.order(&bindings, &work);
        for binding_id in bindings.keys() {
            if self.stop.as_ref().is_some_and(|stop| *stop.borrow()) {
                complete = false;
                break;
            }
            let Some(row) = work.get(binding_id) else {
                self.report(binding_id, "binding_missing", "");
                self.status.insert(binding_id.clone(), Status::Skipped);
                continue;
            };
            let Some(producer) = authority.producer(binding_id) else {
                // The authority already alerted the refused bind or grant.
                self.report(binding_id, "route_unbound", "");
                self.status.insert(binding_id.clone(), Status::Skipped);
                self.backoff.remove(binding_id);
                continue;
            };
            if self
                .backoff
                .get(binding_id)
                .is_some_and(|(until, _)| *until > now)
            {
                // A panicked binding counts as skipped until it passes again.
                self.status.insert(binding_id.clone(), Status::Skipped);
                continue;
            }
            let drive = match self.tracked.get(binding_id) {
                None => true,
                Some(tracked) => {
                    tracked.fingerprint.as_deref() != Some(row.fingerprint.as_str())
                        || tracked.due.is_some_and(|due| due <= now)
                }
            };
            if !drive {
                continue;
            }
            // The first pass over every chat reads each one's history. News since
            // the work read (an answer got ready) goes ahead of the rest: the
            // next tick reads the work again and goes on here.
            let unread = !self.tracked.contains_key(binding_id);
            if unread
                && opened
                && self.pass_ends_early()
                && now.elapsed() >= LIVE_PASS
                && self.store.changes().revision() != revision
            {
                complete = false;
                break;
            }
            if pass_footer.is_none() {
                pass_footer = Some(PassFooter {
                    quota: BTreeMap::new(),
                    telemetry: self.telemetry.sample(),
                });
            }
            self.shared
                .producer_stats
                .binding_passes
                .fetch_add(1, Ordering::Relaxed);
            let Some(footer_inputs) = pass_footer.as_mut() else {
                continue;
            };
            let driven = AssertUnwindSafe(self.drive(
                &authority,
                &producer,
                binding_id,
                row,
                footer_inputs,
                (now_ms, monotonic_ms),
            ))
            .catch_unwind()
            .await;
            // A chat that cannot be read stays unread: it must not be the one
            // that every pass gets to.
            opened |= unread && self.tracked.contains_key(binding_id);
            let Ok(driven) = driven else {
                self.panicked(binding_id, now);
                continue;
            };
            self.backoff.remove(binding_id);
            match driven {
                Ok(done) => {
                    let Some(tracked) = self.tracked.get_mut(binding_id) else {
                        continue;
                    };
                    tracked.fingerprint = Some(row.fingerprint.clone());
                    tracked.due = if done.progressed() || done.behind {
                        Some(now)
                    } else if done.failed > 0 || row.live {
                        Some(now + LIVE_PASS)
                    } else if done.unsettled || done.waiting {
                        Some(now + DELIVERY_PASS)
                    } else {
                        None
                    };
                    let status = if done.open {
                        Status::Open
                    } else {
                        Status::Refused
                    };
                    self.status.insert(binding_id.clone(), status);
                    produced.insert(binding_id.clone(), done);
                }
                Err(Skip { what, detail }) => {
                    self.report(binding_id, what, &detail);
                    if let Some(tracked) = self.tracked.get_mut(binding_id) {
                        // Retried when its fingerprint changes (a policy
                        // enrolled), or soon after a failed read.
                        tracked.fingerprint = Some(row.fingerprint.clone());
                        tracked.due = what.ends_with("_unreadable").then(|| now + LIVE_PASS);
                    }
                    self.status.insert(binding_id.clone(), Status::Skipped);
                }
            }
        }
        self.status
            .retain(|binding, _| bindings.contains_key(binding));
        if complete && self.status.len() == bindings.len() {
            let open = self
                .status
                .values()
                .filter(|status| **status == Status::Open)
                .count();
            let skipped = self
                .status
                .values()
                .filter(|status| **status == Status::Skipped)
                .count();
            let summary = (bindings.len(), open, skipped);
            if self.summary != Some(summary) {
                let (bindings, open, skipped) = summary;
                eprintln!(
                    "whatsapp_egress producer=ready bindings={bindings} open={open} skipped={skipped}"
                );
                self.summary = Some(summary);
            }
        }
        produced
    }

    /// A binding's pass panicked: alert it, drop its state (the observer
    /// rebuilds it from the store) and back off before the next try.
    fn panicked(&mut self, binding_id: &str, now: Instant) {
        let backoff = match self.backoff.get(binding_id) {
            Some((_, previous)) => (*previous * 2).min(MAX_BACKOFF),
            None => FIRST_BACKOFF,
        };
        eprintln!(
            "ALERT whatsapp_egress_producer_panicked binding={} backoff_s={}",
            short(binding_id),
            backoff.as_secs()
        );
        self.tracked.remove(binding_id);
        self.backoff
            .insert(binding_id.to_owned(), (now + backoff, backoff));
        self.status.insert(binding_id.to_owned(), Status::Skipped);
    }

    async fn drive(
        &mut self,
        authority: &EgressAuthority,
        producer: &AutomaticReplyProducer,
        binding_id: &str,
        row: &EgressWork,
        pass_footer: &mut PassFooter,
        (now_ms, monotonic_ms): (i64, i64),
    ) -> Result<Produced, Skip> {
        if !self.tracked.contains_key(binding_id) {
            let tracked = self.track(binding_id).await?;
            self.tracked.insert(binding_id.to_owned(), tracked);
        }
        #[cfg(test)]
        {
            self.driven.push(binding_id.to_owned());
            tokio::time::sleep(self.pace).await;
        }
        #[cfg(test)]
        if self.panic_next.as_deref() == Some(binding_id) {
            self.panic_next = None;
            panic!("injected binding pass panic");
        }
        let Self {
            store,
            app,
            shared,
            tracked,
            ..
        } = &mut *self;
        let (store, app, shared): (&Store, &Option<AppState>, &EgressHandle) = (store, app, shared);
        let Some(tracked) = tracked.get_mut(binding_id) else {
            return Err(Skip::new("binding_missing", String::new()));
        };
        let stored = store
            .whatsapp_egress_policy(&tracked.scope)
            .await
            .map_err(|error| Skip::new("policy_unreadable", format!(" reason={error:?}")))?;
        if stored.revision <= 0 {
            return Err(Skip::new("policy_missing", String::new()));
        }
        if stored.revision != tracked.revision {
            tracked.revision = stored.revision;
            if tracked.policy.apply_reviewed(stored.settings) {
                tracked.state.restart().await;
            }
        }
        tracked.policy.answers_since = shared.answers_since();
        let credential = authority.credential();
        let settings = store
            .conversation_settings(credential, &tracked.owner, &tracked.conversation)
            .await;
        // Unreadable settings name no model: the defaults below are a guess.
        let configured = settings
            .as_ref()
            .map(footer::configured)
            .unwrap_or_default();
        let settings = settings
            .unwrap_or_else(|_| ConversationSettings::defaults(tracked.conversation.clone()));
        let policy = &tracked.policy;
        let debug_footer = if policy.relay.append_debug_footer && !policy.relay.footer_suppressed {
            let owner = tracked.owner.to_string();
            if !pass_footer.quota.contains_key(&owner) {
                let quota = footer::quota(app.as_ref(), &tracked.owner).await;
                pass_footer.quota.insert(owner.clone(), quota);
            }
            footer::footer(
                configured,
                &pass_footer.quota[&owner],
                row.queued,
                pass_footer.telemetry,
            )
        } else {
            DebugFooter::default()
        };
        let audience = policy.audience();
        let binding = observer::Binding {
            sources: sources::Binding {
                store,
                producer_store: authority.store(),
                credential,
                producer,
                scope: tracked.scope.clone(),
                owner: tracked.owner.clone(),
                conversation: tracked.conversation.clone(),
                audience,
                routine: policy.routine_footer(settings.goal_footer),
                goals: sources::GoalsLine::ledger(),
                relay: policy.relay.clone(),
                footer: debug_footer,
                attachment_export: app
                    .as_ref()
                    .and_then(|app| app.attachment_export.as_deref()),
                work_notices: policy.ledger_work_notices(),
            },
            policy: policy.clone(),
            export_root: Some(shared.export_root()),
        };
        let numbers = app
            .as_ref()
            .and_then(|app| app.whatsapp_chats.as_deref())
            .map_or(&[][..], |chats| chats.participants());
        let view = StoreView {
            store,
            credential,
            owner: tracked.owner.clone(),
            conversation: tracked.conversation.clone(),
            binding_id: Some(binding_id.to_owned()),
            apps: Some(AppAudience::new(shared, &tracked.scope, numbers)),
            runs: row.runs,
        };
        let effects = match app {
            Some(app) => CoreEffects::new(app),
            None => CoreEffects::store_only(store),
        };
        let mut failed: Vec<(&'static str, String)> = Vec::new();
        let mut done = Produced::default();
        let mut refused = false;
        match observer::drive_and_apply(
            &binding,
            &view,
            &mut tracked.state,
            &effects,
            now_ms,
            monotonic_ms,
        )
        .await
        {
            Ok(report) => {
                refused = report.fenced;
                done.open = !report.fenced;
                done.observed = report.queued.len();
                done.core = report.core.len();
                for decision in &report.decisions {
                    if decision.kind == "inrun"
                        && observer::inrun::OPERATOR_ALERTS.contains(&decision.reason.as_str())
                    {
                        eprintln!(
                            "ALERT whatsapp_egress_{} binding={}",
                            decision.reason,
                            short(binding_id)
                        );
                    }
                }
                for (slice, error) in &report.errors {
                    failed.push((*slice, format!("{error:?}")));
                }
            }
            Err(error) => failed.push(("observer", format!("{error:?}"))),
        }
        // The answer sub-steps keep their last pass's failures in the state.
        for (step, error) in &tracked.state.answers.errors {
            failed.push((*step, error.clone()));
        }
        // A refused route was alerted; the sources would only check it again.
        if !refused {
            match binding.drive_posts_report().await {
                Ok(report) => {
                    done.posts = report.taken;
                    refused |= report.fenced;
                }
                Err(error) => failed.push(("posts", format!("{error:?}"))),
            }
        }
        // A refusal in any stage leaves that stage's sources pending.
        done.open &= !refused;
        done.unsettled = tracked.state.ledger.has_unsettled();
        done.waiting = tracked.state.inrun.open() || tracked.state.answers.pending();
        done.behind = std::mem::take(&mut tracked.state.answers.behind);
        done.failed = failed.len();
        if failed.is_empty() {
            self.cleared(binding_id);
        }
        for (slice, error) in failed {
            let detail = format!(" slice={slice} reason={}", one_line(&error));
            self.report(binding_id, &format!("slice_failed:{slice}"), &detail);
        }
        Ok(done)
    }

    async fn track(&self, binding_id: &str) -> Result<Tracked, Skip> {
        // The dispatcher's sender admits work sends against the same notices;
        // a new observer state starts them empty.
        let notices = self.shared.work_notices(binding_id);
        *notices.lock().await = Default::default();
        let mut state = ObserverState::default();
        state.work.notices = notices;
        let (scope, owner, conversation) = self
            .store
            .whatsapp_egress_route_scope(binding_id)
            .await
            .map_err(|error| Skip::new("binding_unreadable", format!(" reason={error:?}")))?
            .ok_or_else(|| Skip::new("binding_missing", String::new()))?;
        let owner = owner
            .parse()
            .map(OwnerId)
            .map_err(|_| Skip::new("binding_unreadable", " reason=owner_id".into()))?;
        let conversation = conversation
            .parse()
            .map(ConversationId)
            .map_err(|_| Skip::new("binding_unreadable", " reason=conversation_id".into()))?;
        let relay = RelaySettings {
            reply_prefix: String::new(),
            limit: relay::reply_limit(None, None),
            append_debug_footer: false,
            footer_suppressed: false,
        };
        Ok(Tracked {
            scope,
            owner,
            conversation,
            revision: 0,
            policy: BindingPolicy::new(relay, 0),
            state,
            fingerprint: None,
            due: None,
        })
    }
}

/// Why a binding was skipped this pass.
struct Skip {
    what: &'static str,
    detail: String,
}

impl Skip {
    fn new(what: &'static str, detail: String) -> Self {
        Self { what, detail }
    }
}

/// An error's debug text on one bounded journal line.
fn one_line(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() || c == ' ' { '_' } else { c })
        .take(160)
        .collect()
}

pub(super) async fn run(
    shared: EgressHandle,
    store: Store,
    app: Option<AppState>,
    mut stop: watch::Receiver<bool>,
) {
    #[cfg(test)]
    if shared.panic_run.swap(false, Ordering::SeqCst) {
        panic!("injected producer task panic");
    }
    let mut producer = Producer::new(shared, store, app);
    producer.stop = Some(stop.clone());
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    while !*stop.borrow() {
        tokio::select! {
            changed = stop.changed() => {
                // A dropped stop sender ends the runtime too.
                if changed.is_err() {
                    break;
                }
            }
            _ = tick.tick() => {
                producer.pass().await;
            }
        }
    }
}

/// Run the producer and restart it, with an alert, whenever it ends while
/// the runtime still runs. A restarted producer reports `producer=ready`
/// again only after its own first full pass.
pub(super) async fn supervise(
    shared: EgressHandle,
    store: Store,
    app: Option<AppState>,
    mut stop: watch::Receiver<bool>,
) {
    loop {
        let task = tokio::spawn(run(
            shared.clone(),
            store.clone(),
            app.clone(),
            stop.clone(),
        ));
        let ended = task.await;
        if *stop.borrow() || stop.has_changed().is_err() {
            break;
        }
        let reason = match ended {
            Ok(()) => "returned",
            Err(error) if error.is_panic() => "panic",
            Err(_) => "cancelled",
        };
        eprintln!(
            "ALERT whatsapp_egress_producer_exited reason={reason} restart_s={}",
            RESTART.as_secs()
        );
        shared
            .producer_stats
            .restarts
            .fetch_add(1, Ordering::Relaxed);
        eprintln!(
            "whatsapp_egress producer=down bindings={} reason={reason}",
            shared.bindings().len()
        );
        tokio::select! {
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    break;
                }
            }
            _ = tokio::time::sleep(RESTART) => {}
        }
    }
}
