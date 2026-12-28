//! Owner-authenticated local provider authority. No fixture constructor is reused.
use crate::Store;
use orkestr_v2_application::runtime::*;
use orkestr_v2_contracts::OwnerId;
use sqlx::{Row, SqliteConnection};
use uuid::Uuid;
mod execution_window;
pub(crate) use execution_window::provider_handoff_status::provider_handoff_status;
pub(crate) use execution_window::{enqueue_trusted_intent, ensure_queue_capacity};

// Stopped is the final observation: the writer moves the run from
// cancel_requested to cancelled and refuses any further observations.
// Seek it by run sequence before applying the canonical view's proof.
pub(crate) fn stopped_terminal(run: &str) -> String {
    format!(
        "SELECT terminal_kind FROM production_terminal_evidence
         WHERE run_id={run} AND terminal_kind='stopped' AND event_id=(
             SELECT event_id FROM production_observations WHERE run_id={run}
             ORDER BY run_sequence DESC LIMIT 1)"
    )
}

pub(crate) fn scoped_terminal(run: &str) -> String {
    let stopped = stopped_terminal(run);
    format!(
        "SELECT terminal_kind FROM production_terminal_evidence
         WHERE run_id={run} AND terminal_kind<>'stopped'
         UNION ALL {stopped} LIMIT 1"
    )
}
pub(crate) use execution_window::{
    restorable_key, restore_withdrawn_continuation, restore_withdrawn_intent, Restore,
};
#[cfg(test)]
#[path = "production_runtime/fixtures/historical_guard_fixture.rs"]
mod historical_guard_fixture;
pub use execution_window::{
    ClosedExecutionWindowRetirement, ExecutionWindowBootstrap, ExecutionWindowCredential,
    ExecutionWindowRetirement, LeftInput, OperatorProviderPolicy, RetiredExecutionWindowContext,
    StrandedExecutionWindow, StrandedExecutionWindowPlan, WaitingInputs,
    EXECUTION_WINDOW_BASE_LIFETIME_MS, EXECUTION_WINDOW_CLEANUP_MS,
    EXECUTION_WINDOW_MAX_LIFETIME_MS,
};
#[path = "production_runtime/acceptance_flow/acceptance.rs"]
mod acceptance;
#[path = "production_runtime/acceptance_flow/auto_acceptance.rs"]
mod auto_acceptance;
pub use auto_acceptance::auto_accept_request_key;
#[cfg(all(test, unix))]
#[path = "production_runtime/acceptance_flow/acceptance_process_tests.rs"]
mod acceptance_process_tests;
#[cfg(test)]
#[path = "production_runtime/acceptance_flow/acceptance_tests.rs"]
mod acceptance_tests;
#[path = "production_runtime/acceptance_flow/accepted_results.rs"]
mod accepted_results;
pub(crate) use accepted_results::{
    accepted_question_sources, accepted_quote, ACCEPTED_RESULT_EVIDENCE,
};
#[cfg(test)]
#[path = "production_runtime/acceptance_flow/accepted_results_tests.rs"]
mod accepted_results_tests;
#[path = "production_runtime/acceptance_flow/admission.rs"]
mod admission;
#[path = "production_runtime/stopping/cancellation.rs"]
mod cancellation;
#[cfg(test)]
#[path = "production_runtime/stopping/cancellation_tests.rs"]
mod cancellation_tests;
#[path = "production_runtime/authority/claude_identity.rs"]
mod claude_identity;
#[path = "production_runtime/records/run_updates.rs"]
mod run_updates;
pub(crate) use run_updates::update_quote;
#[cfg(test)]
#[path = "production_runtime/records/run_updates_tests.rs"]
mod run_updates_tests;
pub use claude_identity::ClaudeProcessInitialization;
#[path = "production_runtime/authority/capability.rs"]
mod capability;
pub use capability::{ConsumedProviderDispatch, ExecutionConsumption};
#[path = "production_runtime/authority/desk_login.rs"]
mod desk_login;
#[path = "production_runtime/authority/managed_operation.rs"]
mod managed_operation;
pub use desk_login::DeskLoginSetup;
pub use desk_login::{CompletedDeskLogin, DeskLoginOutcome};
pub use desk_login::{
    ConsumedDeskLogin, DeskLoginConsumption, DeskLoginNativeCall, DeskLoginParent,
};
pub use managed_operation::{
    CompletedManagedOperation, ConsumedManagedOperation, ManagedCallerEvidence,
    ManagedOperationConsumption, ManagedOperationOutcome, ManagedOperationParent,
    ManagedOperationRenewal, ManagedOperationRequest, ManagedOperationSetup,
    NativeWorkerAvailability, NativeWorkerCall, NativeWorkerObservation,
};
#[path = "production_runtime/deep_lane/deep_groups.rs"]
pub(crate) mod deep_groups;
pub use deep_groups::{DEFAULT_DEEP_BURST_QUIET_MS, MAX_DEEP_BURST_QUIET_MS};
#[path = "production_runtime/deep_lane/continuation_groups.rs"]
mod continuation_groups;
#[cfg(test)]
#[path = "production_runtime/deep_lane/deep_groups_tests.rs"]
mod deep_groups_tests;
#[path = "production_runtime/authority/dispatch.rs"]
mod dispatch;
#[path = "production_runtime/authority/dispatch_authority.rs"]
mod dispatch_authority;
#[path = "production_runtime/fast_lane/failed_fast_setup.rs"]
mod failed_fast_setup;
#[path = "production_runtime/fast_lane/fast.rs"]
mod fast;
#[path = "production_runtime/fast_lane/fast_continuity.rs"]
mod fast_continuity;
#[path = "production_runtime/fast_lane/fast_digest.rs"]
mod fast_digest;
#[path = "production_runtime/fast_lane/fast_rules.rs"]
pub(crate) mod fast_rules;
#[cfg(test)]
#[path = "production_runtime/deep_lane/owner_first_tests.rs"]
mod owner_first_tests;
pub use fast_rules::{FAST_INPUT_BUDGET, FAST_NOTE_RESERVE};
#[path = "production_runtime/fast_lane/fast_slots.rs"]
mod fast_slots;
#[path = "production_runtime/deep_lane/parallel_deep.rs"]
pub(crate) mod parallel_deep;
#[path = "production_runtime/acceptance_flow/web_rules.rs"]
mod web_rules;
pub use fast_slots::MAX_AUXILIARY_FAST_SLOTS;
pub use parallel_deep::MAX_PARALLEL_DEEP_SLOTS;
#[path = "production_runtime/deep_lane/parallel_deep_turns.rs"]
mod parallel_deep_turns;
pub use parallel_deep_turns::{PARALLEL_DEEP_DEFAULT_EFFORT, PARALLEL_DEFER};
#[path = "production_runtime/release_cut/broken_turn.rs"]
pub(crate) mod broken_turn;
#[path = "production_runtime/release_cut/cut_release.rs"]
pub(crate) mod cut_release;
#[path = "production_runtime/release_cut/cut_release_note.rs"]
mod cut_release_note;
#[path = "production_runtime/release_cut/cut_turn.rs"]
pub(crate) mod cut_turn;
pub(crate) use cut_turn::continues_revoked_firing;
pub use cut_turn::CutTurn;
#[path = "production_runtime/fencing/fence.rs"]
mod fence;
#[path = "production_runtime/inputs/held_inputs.rs"]
mod held_inputs;
pub(crate) use held_inputs::UNHELD_INPUT;
#[path = "production_runtime/inputs/input_state.rs"]
mod input_state;
#[path = "production_runtime/stopping/native_attach_note.rs"]
mod native_attach_note;
#[path = "production_runtime/inputs/not_started.rs"]
pub(crate) mod not_started;
pub use input_state::InputState;
#[path = "production_runtime/inputs/retired_inputs.rs"]
pub(crate) mod retired_inputs;
#[path = "production_runtime/inputs/stale_inputs.rs"]
mod stale_inputs;
#[path = "production_runtime/stopping/stop_origin.rs"]
pub(crate) mod stop_origin;
pub use cut_release::{
    continues_a_turn, CutCandidate, CutPassRule, CutReleasePass, ReleasedHold,
    CUT_RELEASE_SLACK_MS, OUTDATED as CUT_INPUT_OUTDATED,
};
#[cfg(test)]
#[path = "production_runtime/release_cut/cut_release_tests.rs"]
mod cut_release_tests;
#[path = "production_runtime/inputs/superseded_source.rs"]
mod superseded_source;
pub use fast::FastAdmissionInput;
#[path = "production_runtime/fast_lane/fast_source.rs"]
mod fast_source;
pub use fast_source::FastSource;
#[path = "production_runtime/fencing/inspection.rs"]
pub(crate) mod inspection;
#[path = "production_runtime/fencing/leases.rs"]
mod leases;
#[path = "production_runtime/fencing/running_renewal.rs"]
mod running_renewal;
pub use running_renewal::{
    RenewalRefusalInfo, RenewalStage, RunLeaseTransition, RunRenewalAuthority,
};
#[path = "production_runtime/records/metadata.rs"]
mod metadata;
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
mod workspace;
#[path = "production_runtime/records/writer.rs"]
mod writer;
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
pub(crate) use workspace::Registry as WorkspaceRegistry;
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
pub(crate) use workspace::WorkspaceCheck;
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
pub use workspace::WorkspacePreflight;
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
pub use workspace::{
    RootWorkspaceCustody, WorkspaceDescriptors, WorkspaceDirectoryIdentity, WorkspaceGrant,
    WorkspaceInstallation, WorkspaceLaunch, WorkspaceLaunchConsumption, WorkspaceLaunchReservation,
    WorkspaceLaunchReservationResult, WorkspaceOperatorAllowlist,
};
#[path = "production_runtime/evidence/model_evidence.rs"]
mod model_evidence;
#[cfg(test)]
#[path = "production_runtime/evidence/model_evidence_tests.rs"]
mod model_evidence_tests;
#[cfg(test)]
#[path = "production_runtime/evidence/model_migration_tests.rs"]
mod model_migration_tests;
#[cfg(test)]
#[path = "production_runtime/evidence/observation_tests.rs"]
mod observation_tests;
#[path = "production_runtime/evidence/observations.rs"]
mod observations;
#[cfg(test)]
#[path = "production_runtime/records/payload_migration_tests.rs"]
mod payload_migration_tests;
#[cfg(test)]
#[path = "production_runtime/records/payload_tests.rs"]
mod payload_tests;
#[path = "production_runtime/records/payloads.rs"]
mod payloads;
#[path = "production_runtime/evidence/plan_evidence.rs"]
mod plan_evidence;
pub use metadata::{BoundSessionMetadata, ReadySessionTransition};
#[cfg(all(test, unix))]
#[path = "production_runtime/fixtures/process_tests.rs"]
mod process_tests;
#[path = "production_runtime/retirement_flow/readiness.rs"]
mod readiness;
#[path = "production_runtime/retirement_flow/recovery.rs"]
mod recovery;
#[cfg(test)]
#[path = "production_runtime/retirement_flow/recovery_tests.rs"]
mod recovery_tests;
#[path = "production_runtime/records/resume_metadata.rs"]
mod resume_metadata;
#[path = "production_runtime/retirement_flow/retirement.rs"]
mod retirement;
#[cfg(test)]
#[path = "production_runtime/retirement_flow/retirement_tests.rs"]
mod retirement_tests;
#[path = "production_runtime/records/status.rs"]
mod status;
#[path = "production_runtime/records/status_projection.rs"]
mod status_projection;
pub use execution_window::{
    ConversationStatusSnapshot, LiveMapConversationSnapshot, WindowQueueSnapshot,
};
pub(crate) use status_projection::LAST_RUN;
pub(crate) use status_projection::QUEUE_INTENT;
#[path = "production_runtime/stopping/stop.rs"]
mod stop;
#[path = "production_runtime/stopping/stopped_metadata.rs"]
mod stopped_metadata;
#[path = "production_runtime/retirement_flow/terminal_restart.rs"]
mod terminal_restart;
#[path = "production_runtime/retirement_flow/terminal_retirement.rs"]
mod terminal_retirement;
mod worker;
#[path = "production_runtime/authority/worker_discovery.rs"]
mod worker_discovery;
mod worker_tasks;
pub use worker::*;
pub use worker_tasks::WorkerTaskClaim;
mod agent_timers;
pub(crate) use agent_timers::{agent_grant_turn, agent_has_ledger_read, member_turn};
#[cfg(test)]
#[path = "production_runtime/fixtures/ledger_fixture.rs"]
pub(crate) mod ledger_fixture;
#[path = "production_runtime/timers/ledger_system.rs"]
mod ledger_system;
mod local_files;
mod thread_asks;
pub(crate) use thread_asks::unavailable_conversation;
#[path = "production_runtime/timers/timer_issuer.rs"]
mod timer_issuer;
#[path = "production_runtime/timers/timer_schedule.rs"]
mod timer_schedule;
#[path = "production_runtime/timers/timer_supervisor.rs"]
mod timer_supervisor;
#[path = "production_runtime/timers/timer_window.rs"]
mod timer_window;
mod whatsapp_egress;
pub use ledger_system::LedgerSystemTick;
pub use thread_asks::{ThreadAskCursor, ThreadAskTick};
pub use timer_issuer::TimerSchedulerIssuer;
pub use whatsapp_egress::{
    whatsapp_egress_fence, whatsapp_egress_route_id, EgressRoute, WHATSAPP_EGRESS_SESSION_S,
};
mod worker_tool;
pub use worker_tool::*;
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
mod workspace_exec;
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
pub use workspace_exec::*;
#[cfg(test)]
#[path = "capability/capability_registry/invocation_tests.rs"]
mod capability_registry_invocation_tests;
#[cfg(test)]
#[path = "capability/capability_registry/view_tests.rs"]
mod capability_registry_view_tests;
#[cfg(test)]
#[path = "production_runtime/stopping/native_attach_stop_tests.rs"]
mod native_attach_stop_tests;
#[cfg(test)]
#[path = "source/source_receipts/tests.rs"]
mod source_receipt_tests;
#[cfg(test)]
#[path = "production_runtime/stopping/stop_tests.rs"]
mod stop_tests;
#[cfg(feature = "fixture-test-controls")]
#[path = "production_runtime/fixtures/test_controls.rs"]
pub(crate) mod test_controls;
#[cfg(test)]
mod tests;

pub type ProductionSupervisorStore = Store;
mod automatic_reply;
pub use automatic_reply::{
    AutomaticReplyConsumption, AutomaticReplyDelivery, AutomaticReplyProducer,
    AutomaticReplyReservation, AutomaticReplyReservationResult,
};
#[derive(Clone)]
pub(crate) struct Context {
    owner: OwnerId,
    provider: ProviderKind,
    namespace: String,
    key: String,
    id: String,
    incarnation: String,
    generation: i64,
    token_hash: String,
    window_bootstrap_only: bool,
}
pub(super) fn db(error: impl std::any::Any) -> RuntimeStoreError {
    crate::store_diagnostics::unavailable(&error, concat!(module_path!(), "::db"));
    RuntimeStoreError::Unavailable
}
pub(super) fn valid(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
}
fn provider_name(provider: ProviderKind) -> Result<&'static str> {
    match provider {
        ProviderKind::Codex => Ok("codex"),
        ProviderKind::Claude => Ok("claude"),
        _ => Err(RuntimeStoreError::InvalidInput),
    }
}
async fn now(conn: &mut SqliteConnection) -> Result<i64> {
    sqlx::query_scalar("SELECT CAST((julianday('now')-2440587.5)*86400000 AS INTEGER)")
        .fetch_one(conn)
        .await
        .map_err(db)
}
impl Store {
    /// Trusted composition only; machine token is never stored in plaintext.
    pub async fn authorize_supervisor(
        &self,
        token: &str,
        config: ProductionSupervisorConfig,
    ) -> Result<ProductionSupervisorStore> {
        if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(RuntimeStoreError::Unauthorized);
        }
        let provider = provider_name(config.provider)?;
        if !valid(&config.namespace) || !valid(&config.supervisor_key) {
            return Err(RuntimeStoreError::InvalidInput);
        }
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let token_hash = crate::digest(token);
        let window_token: i64 =
            sqlx::query_scalar("SELECT count(*) FROM execution_windows WHERE credential_hash=?")
                .bind(&token_hash)
                .fetch_one(&mut *tx)
                .await
                .map_err(db)?;
        if window_token != 0 {
            return Err(RuntimeStoreError::Fenced);
        }
        let owner: String = sqlx::query_scalar(
            "SELECT owner_id FROM auth_sessions WHERE token_hash=? AND expires_at>unixepoch()",
        )
        .bind(&token_hash)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
        .ok_or(RuntimeStoreError::Unauthorized)?;
        let clock = now(&mut tx).await?;
        let existing=sqlx::query("SELECT * FROM production_supervisors WHERE owner_id=? AND provider_kind=? AND namespace=? AND supervisor_key=?")
            .bind(&owner).bind(provider).bind(&config.namespace).bind(&config.supervisor_key).fetch_optional(&mut *tx).await.map_err(db)?;
        let (id, generation) = match (existing, config.takeover) {
            (None, ProductionTakeover::First) => (Uuid::new_v4().to_string(), 1),
            (Some(row), ProductionTakeover::ExpiredPredecessor { incarnation_id }) => {
                if row.get::<String, _>("incarnation_id") != incarnation_id {
                    return Err(RuntimeStoreError::Conflict);
                }
                if row.get::<i64, _>("lease_deadline_ms") > clock {
                    return Err(RuntimeStoreError::Busy);
                }
                let id: String = row.get("context_id");
                sqlx::query("UPDATE session_bindings SET state='lost' WHERE id IN (SELECT session_id FROM production_readiness WHERE context_id=?)").bind(&id).execute(&mut *tx).await.map_err(db)?;
                sqlx::query("UPDATE production_runs SET state='blocked',dispatch_state=CASE WHEN dispatch_state='delivery_unknown' THEN 'delivery_unknown' ELSE 'quarantined' END,candidate_hash=NULL,reservation_hash=NULL,reserve_key=NULL WHERE context_id=? AND state IN ('starting','running')")
                    .bind(&id).execute(&mut *tx).await.map_err(db)?;
                (
                    id,
                    row.get::<i64, _>("generation")
                        .checked_add(1)
                        .ok_or(RuntimeStoreError::Unavailable)?,
                )
            }
            _ => return Err(RuntimeStoreError::Conflict),
        };
        let incarnation = Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO production_supervisors(context_id,owner_id,provider_kind,namespace,supervisor_key,incarnation_id,generation,lease_deadline_ms) VALUES(?,?,?,?,?,?,?,?) ON CONFLICT(context_id) DO UPDATE SET incarnation_id=excluded.incarnation_id,generation=excluded.generation,lease_deadline_ms=excluded.lease_deadline_ms")
            .bind(&id).bind(&owner).bind(provider).bind(&config.namespace).bind(&config.supervisor_key).bind(&incarnation).bind(generation).bind(clock+60_000)
            .execute(&mut *tx).await.map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(Store {
            #[cfg(feature = "fixture-test-controls")]
            production_checkpoint: None,
            deep_burst_quiet_ms: self.deep_burst_quiet_ms,
            steer_waiting: self.steer_waiting.clone(),
            agent_timer_daily: self.agent_timer_daily,
            goal_completion_pilot: self.goal_completion_pilot.clone(),
            coordinator_config: None,
            changes: self.changes.clone(),
            capability_registry: self.capability_registry.clone(),
            whatsapp_chat_rules: self.whatsapp_chat_rules.clone(),
            pool: self.pool.clone(),
            #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
            workspace_handles: self.workspace_handles.clone(),
            #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
            workspace_check: None,
            authority: Some(Context {
                owner: OwnerId(Uuid::parse_str(&owner).map_err(db)?),
                provider: config.provider,
                namespace: config.namespace,
                key: config.supervisor_key,
                id,
                incarnation,
                generation,
                token_hash,
                window_bootstrap_only: false,
            }),
        })
    }
    pub fn supervisor_incarnation(&self) -> Option<&str> {
        self.authority.as_ref().map(|c| c.incarnation.as_str())
    }
    pub async fn reattach_supervisor(&self, store: &Store) -> Result<ProductionSupervisorStore> {
        let result = Store {
            #[cfg(feature = "fixture-test-controls")]
            production_checkpoint: None,
            deep_burst_quiet_ms: self.deep_burst_quiet_ms,
            steer_waiting: self.steer_waiting.clone(),
            agent_timer_daily: self.agent_timer_daily,
            goal_completion_pilot: store.goal_completion_pilot.clone(),
            coordinator_config: None,
            changes: store.changes.clone(),
            capability_registry: store.capability_registry.clone(),
            whatsapp_chat_rules: store.whatsapp_chat_rules.clone(),
            pool: store.pool.clone(),
            #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
            workspace_handles: store.workspace_handles.clone(),
            #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
            workspace_check: None,
            authority: Some(self.context()?.clone()),
        };
        let mut tx = result.pool.begin().await.map_err(db)?;
        result.context()?.validate(&mut tx).await?;
        tx.commit().await.map_err(db)?;
        Ok(result)
    }
    fn context(&self) -> Result<&Context> {
        self.authority
            .as_ref()
            .ok_or(RuntimeStoreError::Unavailable)
    }
}
impl Context {
    async fn authenticate(&self, conn: &mut SqliteConnection) -> Result<()> {
        let present:i64=sqlx::query_scalar("SELECT count(*) FROM auth_sessions WHERE token_hash=? AND owner_id=? AND expires_at>unixepoch()")
            .bind(&self.token_hash).bind(self.owner.to_string()).fetch_one(&mut *conn).await.map_err(db)?;
        if present != 1 {
            return Err(RuntimeStoreError::Unauthorized);
        }
        self.window_scope(conn).await?;
        Ok(())
    }
    async fn validate(&self, conn: &mut SqliteConnection) -> Result<()> {
        self.authenticate(conn).await?;
        let row=sqlx::query("SELECT * FROM production_supervisors WHERE context_id=? AND owner_id=? AND provider_kind=? AND namespace=? AND supervisor_key=?")
            .bind(&self.id).bind(self.owner.to_string()).bind(provider_name(self.provider)?).bind(&self.namespace).bind(&self.key)
            .fetch_optional(&mut *conn).await.map_err(db)?.ok_or(RuntimeStoreError::Unauthorized)?;
        if row.get::<String, _>("incarnation_id") != self.incarnation
            || row.get::<i64, _>("generation") != self.generation
        {
            return Err(RuntimeStoreError::Fenced);
        }
        if row.get::<i64, _>("lease_deadline_ms") <= now(conn).await? {
            return Err(RuntimeStoreError::Expired);
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "production_runtime/stopping/stop_progress_tests.rs"]
mod stop_progress_tests;

#[cfg(test)]
#[path = "production_runtime/authority/claude_identity_tests.rs"]
mod claude_identity_tests;

mod steering;
pub use steering::*;

#[path = "production_runtime/fencing/fence_reason.rs"]
mod fence_reason;
#[path = "production_runtime/records/metadata_diagnostics.rs"]
mod metadata_diagnostics;
pub use metadata_diagnostics::MetadataFenceDiagnostics;
