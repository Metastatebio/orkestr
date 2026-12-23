//! Turn Core state into queued WhatsApp sends for every bound binding.
//!
//! One task walks the bound bindings each pass, one binding at a time. For a
//! binding with a route and a reviewed egress policy it runs the observer
//! slices (command answers, run replies, in-run updates, notices, work
//! notices, acknowledgements) and then the conversation posts and timer
//! digests. Every one of them checks the Core route first and alerts a
//! refusal (see [`super::super::fence_alerts`]). A binding without a route,
//! egress binding or policy is skipped and alerted once.
//!
//! The observer state belongs to the authority it was built under: a new
//! authority (a fresh incarnation with new producers) starts every binding
//! over from its switch point, where queued outputs are skipped.
//!
//! After the first pass under an authority, and whenever the counts change,
//! one line reports how many bound bindings Core sends for:
//! `whatsapp_egress producer=ready bindings=N open=N skipped=0`. The cut and
//! its rehearsal require `open` to equal `bindings`.

use super::authority::{short, EgressAuthority};
use super::EgressHandle;
use crate::whatsapp::egress::adapter_exports::ExportIdentity;
use crate::whatsapp::egress::observer::{
    self, apply_core::CoreEffects, store_view::StoreView, BindingPolicy, ObserverState,
};
use crate::whatsapp::egress::relay;
use crate::whatsapp::egress::sources::{self, RelaySettings};
use crate::whatsapp::rendering::DebugFooter;
use crate::AppState;
use orkestr_v2_contracts::{ConversationId, ConversationSettings, OwnerId};
use orkestr_v2_store_sqlite::whatsapp_egress::SendScope;
use orkestr_v2_store_sqlite::{AutomaticReplyProducer, Store};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// The pause between two passes over every binding.
pub(super) const PASS: Duration = Duration::from_secs(1);

/// What one binding pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Produced {
    /// The observer pass completed and neither the route nor an enqueue was
    /// refused.
    pub open: bool,
    /// Outputs the observer queued.
    pub observed: usize,
    pub posts: usize,
    pub digests: usize,
}

/// `(bindings, open, skipped)` of one pass.
type Summary = (usize, usize, usize);

/// One binding's Core identity, reviewed policy and observer state.
struct Tracked {
    scope: SendScope,
    owner: OwnerId,
    conversation: ConversationId,
    revision: i64,
    policy: BindingPolicy,
    state: ObserverState,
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
    /// Each skip and each failing slice is reported once per binding until
    /// the binding passes again.
    reported: BTreeSet<(String, String)>,
    /// The last summary logged under the current authority.
    summary: Option<Summary>,
    started: Instant,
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
            reported: BTreeSet::new(),
            summary: None,
            started: Instant::now(),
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

    /// One pass over every bound binding; returns what each queued.
    pub(super) async fn pass(&mut self) -> BTreeMap<String, Produced> {
        let mut produced = BTreeMap::new();
        let Some(authority) = self.shared.authority() else {
            self.authority = None;
            self.tracked.clear();
            self.summary = None;
            return produced;
        };
        if !self
            .authority
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &authority))
        {
            self.authority = Some(authority.clone());
            self.tracked.clear();
            self.summary = None;
        }
        let bindings = self.shared.bindings();
        let mut complete = true;
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as i64);
        let monotonic_ms = self.started.elapsed().as_millis() as i64;
        for binding_id in bindings.keys().cloned() {
            if self.stop.as_ref().is_some_and(|stop| *stop.borrow()) {
                complete = false;
                break;
            }
            let Some(producer) = authority.producer(&binding_id) else {
                // The authority already alerted the refused bind or grant.
                self.report(&binding_id, "route_unbound", "");
                continue;
            };
            match self
                .drive(&authority, &producer, &binding_id, now_ms, monotonic_ms)
                .await
            {
                Ok(done) => {
                    produced.insert(binding_id, done);
                }
                Err(Skip { what, detail }) => self.report(&binding_id, what, &detail),
            }
        }
        if complete {
            let open = produced.values().filter(|done| done.open).count();
            let summary = (bindings.len(), open, bindings.len() - produced.len());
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

    async fn drive(
        &mut self,
        authority: &EgressAuthority,
        producer: &AutomaticReplyProducer,
        binding_id: &str,
        now_ms: i64,
        monotonic_ms: i64,
    ) -> Result<Produced, Skip> {
        if !self.tracked.contains_key(binding_id) {
            let tracked = self.track(binding_id).await?;
            self.tracked.insert(binding_id.to_owned(), tracked);
        }
        let Self {
            store,
            app,
            shared,
            tracked,
            ..
        } = &mut *self;
        let (store, app, shared): (&Store, &Option<AppState>, &EgressHandle) = (store, app, shared);
        let tracked = tracked.get_mut(binding_id).expect("tracked above");
        let stored = store
            .whatsapp_egress_policy(&tracked.scope)
            .await
            .map_err(|error| Skip::new("policy_unreadable", format!(" reason={error:?}")))?;
        if stored.revision <= 0 {
            return Err(Skip::new("policy_missing", String::new()));
        }
        if stored.revision != tracked.revision {
            tracked.revision = stored.revision;
            tracked.policy.apply_reviewed(stored.settings);
            tracked.state.restart().await;
        }
        let credential = authority.credential();
        let settings = store
            .conversation_settings(credential, &tracked.owner, &tracked.conversation)
            .await
            .unwrap_or_else(|_| ConversationSettings::defaults(tracked.conversation.clone()));
        let policy = &tracked.policy;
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
                goals_line: None,
                agent: ExportIdentity {
                    provider: Some(settings.provider.as_str().to_owned()),
                    model: settings.model.clone(),
                    ..ExportIdentity::default()
                },
                settings,
                relay: policy.relay.clone(),
                footer: DebugFooter::default(),
                attachment_export: app
                    .as_ref()
                    .and_then(|app| app.attachment_export.as_deref()),
                work_notices: policy.ledger_work_notices(),
            },
            policy: policy.clone(),
            export_root: Some(shared.export_root()),
        };
        let view = StoreView {
            store,
            credential,
            owner: tracked.owner.clone(),
            conversation: tracked.conversation.clone(),
            binding_id: Some(binding_id.to_owned()),
        };
        let effects = match app {
            Some(app) => CoreEffects::new(app),
            None => CoreEffects::store_only(store),
        };
        let mut failed: Vec<(&'static str, String)> = Vec::new();
        let mut done = Produced::default();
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
                done.open = !report.fenced;
                done.observed = report.queued.len();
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
        match binding.drive_posts().await {
            Ok(count) => done.posts = count,
            Err(error) => failed.push(("posts", format!("{error:?}"))),
        }
        match binding.drive_digests().await {
            Ok(count) => done.digests = count,
            Err(error) => failed.push(("digests", format!("{error:?}"))),
        }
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
            state: ObserverState::default(),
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
    let mut producer = Producer::new(shared, store, app);
    producer.stop = Some(stop.clone());
    while !*stop.borrow() {
        producer.pass().await;
        tokio::select! {
            _ = stop.changed() => {}
            _ = tokio::time::sleep(PASS) => {}
        }
    }
}
