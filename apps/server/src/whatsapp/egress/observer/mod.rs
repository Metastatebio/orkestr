//! Observe Core state for a Core-owned binding and produce the WhatsApp
//! outputs the adapter would have exported.
//!
//! A binding pass reads Core through a [`CoreView`], reads what the binding
//! already queued through the [`EgressLedger`], and runs each slice's step.
//! Slices return [`Action`]s; [`drive_binding`] applies queue and withdraw
//! actions to the egress store in order and returns the rest as data. A
//! binding whose sender Core does not own is left alone. Nothing runs unless
//! a caller drives it; [`run_binding`] loops only when [`ObserverConfig`]
//! enables it.
//!
//! Adding a slice: give it a `State` field in [`ObserverState`] and one step
//! call in [`drive_binding`] with the signature
//! `async fn step<V: CoreView>(pass: &Pass<'_, V>, state: &mut State) -> Result<Vec<Action>, ObserverError>`.

pub mod acknowledge;
pub mod action;
pub mod answers;
pub mod apply_core;
pub mod extras;
pub mod inrun;
pub mod ledger;
pub mod notices;
pub mod policy;
pub mod replay;
pub mod store_view;
pub mod view;
pub mod work;

pub use action::{Action, CoreAction, Decision};
pub use extras::ExtrasView;
pub use ledger::{EgressLedger, EgressOutput};
pub use policy::{BindingPolicy, PolicyError};
pub use view::{CoreView, GoalFooter, ViewError, ViewResult};

use super::fence_alerts::Stage;
use super::sources::{self, SourceError};
use apply_core::CoreEffects;
use orkestr_v2_application::runtime::RuntimeStoreError;
use std::path::Path;
use std::time::Duration;

/// One Core-owned binding: the post and digest context plus the binding's
/// presentation policy.
#[derive(Clone)]
pub struct Binding<'a> {
    pub sources: sources::Binding<'a>,
    pub policy: BindingPolicy,
    /// Core's agent export root, for reply files.
    pub export_root: Option<&'a Path>,
}

impl<'a> std::ops::Deref for Binding<'a> {
    type Target = sources::Binding<'a>;

    fn deref(&self) -> &Self::Target {
        &self.sources
    }
}

/// One step's inputs: the binding, Core, what was queued, and the clocks.
pub struct Pass<'a, V> {
    pub binding: &'a Binding<'a>,
    pub view: &'a V,
    pub ledger: &'a EgressLedger,
    /// Wall clock in milliseconds (`time.time()`).
    pub now_ms: i64,
    /// Monotonic clock in milliseconds (`time.monotonic()`).
    pub monotonic_ms: i64,
}

#[derive(Debug)]
pub enum ObserverError {
    /// A Core read failed; the step is retried next pass.
    View(ViewError),
    /// A document broke the adapter's shape checks (`Refused`).
    Refused(String),
    Store(RuntimeStoreError),
    Source(SourceError),
}

impl From<ViewError> for ObserverError {
    fn from(error: ViewError) -> Self {
        Self::View(error)
    }
}

impl From<RuntimeStoreError> for ObserverError {
    fn from(error: RuntimeStoreError) -> Self {
        Self::Store(error)
    }
}

impl From<SourceError> for ObserverError {
    fn from(error: SourceError) -> Self {
        Self::Source(error)
    }
}

/// Every slice's rebuildable state for one binding.
#[derive(Debug, Default)]
pub struct ObserverState {
    pub ledger: EgressLedger,
    pub commands: super::command_answers::AnswerState,
    pub answers: answers::State,
    pub inrun: inrun::State,
    pub notices: notices::State,
    pub work: work::State,
    pub acknowledge: acknowledge::State,
    /// The native hold intervals last recorded for the binding.
    pub native_holds: Option<Vec<orkestr_v2_store_sqlite::whatsapp_egress::NativeHoldInterval>>,
}

impl ObserverState {
    /// Start every slice over under a newly reviewed policy. The work
    /// notices stay shared with the sender, emptied.
    pub async fn restart(&mut self) {
        let shared = self.work.notices.clone();
        *shared.lock().await = Default::default();
        *self = Self::default();
        self.work.notices = shared;
    }
}

/// What one pass did.
#[derive(Debug, Default)]
pub struct DriveReport {
    /// Core does not send for this binding; nothing was read or queued.
    pub fenced: bool,
    /// `(kind, export ID)` of every output queued (replays included).
    pub queued: Vec<(&'static str, uuid::Uuid)>,
    pub withdrawn: Vec<String>,
    pub core: Vec<CoreAction>,
    pub decisions: Vec<Decision>,
    /// Slices whose step failed, with the error; other slices still ran.
    pub errors: Vec<(&'static str, ObserverError)>,
}

/// Apply actions in order. A fenced enqueue stops the pass: the binding was
/// handed back to the adapter between the route check and the write.
pub async fn apply(
    binding: &Binding<'_>,
    actions: Vec<Action>,
    report: &mut DriveReport,
) -> Result<(), ObserverError> {
    for action in actions {
        match action {
            Action::Queue { output, files } => {
                match action::enqueue_with_files(binding, binding.export_root, &output, &files)
                    .await
                {
                    Ok(_) => {
                        super::fence_alerts::open(&binding.scope.binding_id, Stage::Enqueue);
                        report.queued.push((output.kind.id, output.export_id));
                    }
                    Err(RuntimeStoreError::Fenced) => {
                        binding.fenced(Stage::Enqueue).await;
                        report.fenced = true;
                        return Ok(());
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            Action::Close { output, message } => {
                match super::producer::enqueue_closing(
                    binding.producer_store,
                    binding.credential,
                    binding.producer,
                    &binding.scope,
                    &output,
                    &message,
                )
                .await
                {
                    Ok(_) => {
                        super::fence_alerts::open(&binding.scope.binding_id, Stage::Enqueue);
                        report.queued.push((output.kind.id, output.export_id));
                    }
                    Err(RuntimeStoreError::Fenced) => {
                        binding.fenced(Stage::Enqueue).await;
                        report.fenced = true;
                        return Ok(());
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            Action::Withdraw { effects, .. } => {
                for chunk in effects.chunks(orkestr_v2_store_sqlite::whatsapp_egress::MAX_EFFECTS) {
                    let withdrawn = binding
                        .producer_store
                        .withdraw_whatsapp_outputs(
                            binding.credential,
                            binding.producer,
                            &binding.scope,
                            chunk,
                        )
                        .await?;
                    report.withdrawn.extend(withdrawn);
                }
            }
            Action::Core(action) => report.core.push(action),
            Action::Decide(decision) => report.decisions.push(decision),
        }
    }
    Ok(())
}

/// Run every slice's step once for one Core-owned binding and apply the
/// actions. Returns a fenced report, reading nothing, when Core does not
/// send for the binding.
pub async fn drive_binding<V: ExtrasView>(
    binding: &Binding<'_>,
    view: &V,
    state: &mut ObserverState,
    now_ms: i64,
    monotonic_ms: i64,
) -> Result<DriveReport, ObserverError> {
    let effects = CoreEffects::store_only(binding.store);
    drive_with_effects(binding, view, state, &effects, now_ms, monotonic_ms).await
}

/// Drive one pass and apply its Core actions after the egress writes.
pub async fn drive_and_apply<V: ExtrasView>(
    binding: &Binding<'_>,
    view: &V,
    state: &mut ObserverState,
    effects: &CoreEffects<'_>,
    now_ms: i64,
    monotonic_ms: i64,
) -> Result<DriveReport, ObserverError> {
    let mut report =
        match drive_with_effects(binding, view, state, effects, now_ms, monotonic_ms).await {
            Ok(report) => report,
            Err(error) => {
                state.answers.clear_requested_accepts();
                return Err(error);
            }
        };
    apply_core::apply(effects, binding, state, &mut report, now_ms).await;
    Ok(report)
}

async fn drive_with_effects<V: ExtrasView>(
    binding: &Binding<'_>,
    view: &V,
    state: &mut ObserverState,
    effects: &CoreEffects<'_>,
    now_ms: i64,
    monotonic_ms: i64,
) -> Result<DriveReport, ObserverError> {
    let mut report = DriveReport::default();
    if !binding.core_sends().await? {
        report.fenced = true;
        return Ok(report);
    }
    let commands = super::command_answers::CommandAnswers {
        store: binding.store,
        producer_store: binding.producer_store,
        credential: binding.credential,
        producer: binding.producer,
        scope: binding.scope.clone(),
        owner: binding.owner.clone(),
        conversation: binding.conversation.clone(),
        audience: binding.audience,
        relay: binding.relay.clone(),
        footer: binding.footer.clone(),
    };
    if let Err(error) = commands
        .drive(
            &mut state.commands,
            None,
            now_ms as f64 / 1000.0,
            &orkestr_v2_store_sqlite::whatsapp_egress::local_utc_offset,
        )
        .await
    {
        report.errors.push(("commands", error.into()));
    }
    state.ledger.refresh(binding).await?;
    let ledger = state.ledger.clone();
    let pass = Pass {
        binding,
        view,
        ledger: &ledger,
        now_ms,
        monotonic_ms,
    };
    match answers::step(&pass, &mut state.answers).await {
        Ok(actions) => {
            let applied = apply(binding, actions, &mut report).await;
            if applied.is_err() || report.fenced {
                // Its cursors moved past outputs that were not queued: scan
                // again from the switch point; queued outputs are skipped.
                state.answers = answers::State::default();
            }
            applied?;
        }
        Err(error) => report.errors.push(("answers", error)),
    }
    if report.fenced {
        return Ok(report);
    }
    match inrun::step(&pass, &mut state.inrun).await {
        Ok(actions) => apply(binding, actions, &mut report).await?,
        Err(error) => report.errors.push(("inrun", error)),
    }
    if report.fenced {
        return Ok(report);
    }
    let mut notice_effects = notices::StoreEffects::new(binding, effects);
    let mut notice_state = state.notices.clone();
    let notice_actions = match effects
        .sync_native_holds(binding, &mut state.native_holds, now_ms)
        .await
    {
        Ok(()) => notices::step_with(&pass, &mut notice_state, &mut notice_effects).await,
        Err(error) => Err(error.into()),
    };
    match notice_actions {
        Ok(actions) => {
            apply(binding, actions, &mut report).await?;
            if report.fenced {
                return Ok(report);
            }
            state.notices = notice_state;
            // A chat a release cut waits no longer once this is decided.
            if let Some(open) = state.notices.open_inputs() {
                effects
                    .store
                    .note_whatsapp_recovery(&binding.conversation, now_ms, open);
            }
        }
        Err(error) => report.errors.push(("notices", error)),
    }
    match work::step(&pass, &mut state.work).await {
        Ok(actions) => apply(binding, actions, &mut report).await?,
        Err(error) => report.errors.push(("work", error)),
    }
    if report.fenced {
        return Ok(report);
    }
    match acknowledge::step(&pass, &mut state.acknowledge).await {
        Ok(actions) => apply(binding, actions, &mut report).await?,
        Err(error) => report.errors.push(("acknowledge", error)),
    }
    Ok(report)
}

/// Whether the observer loop may run (`ORKESTR_V2_WHATSAPP_EGRESS_OBSERVER=1`).
/// Off by default.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ObserverConfig {
    pub enabled: bool,
    pub pass: Duration,
}

impl ObserverConfig {
    pub const ENV: &'static str = "ORKESTR_V2_WHATSAPP_EGRESS_OBSERVER";

    pub fn from_env() -> Self {
        Self {
            enabled: std::env::var(Self::ENV).is_ok_and(|value| value == "1"),
            pass: Duration::from_secs(1),
        }
    }
}

/// Drive one binding every pass until `stop` turns true. Returns at once
/// when the config does not enable the observer.
pub async fn run_binding<V: ExtrasView>(
    config: ObserverConfig,
    binding: &Binding<'_>,
    view: &V,
    state: &mut ObserverState,
    effects: &CoreEffects<'_>,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    if !config.enabled {
        return;
    }
    let started = std::time::Instant::now();
    let mut revision = 0;
    let mut binding = binding.clone();
    while !*stop.borrow() {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as i64);
        let monotonic_ms = started.elapsed().as_millis() as i64;
        // A policy read or pass that fails is retried on the next tick.
        if let Ok(stored) = binding.store.whatsapp_egress_policy(&binding.scope).await {
            if stored.revision > 0 {
                if stored.revision != revision {
                    revision = stored.revision;
                    let restart = binding.policy.apply_reviewed(stored.settings);
                    binding.sources.audience = binding.policy.audience();
                    binding.sources.relay = binding.policy.relay.clone();
                    binding.sources.work_notices = binding.policy.ledger_work_notices();
                    if restart {
                        state.restart().await;
                    }
                }
                let _ = drive_and_apply(&binding, view, state, effects, now_ms, monotonic_ms).await;
            }
        }
        let _ = tokio::time::timeout(config.pass, stop.changed()).await;
    }
}
