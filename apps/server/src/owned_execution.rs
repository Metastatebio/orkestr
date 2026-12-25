//! Explicit isolated acceptance composition. No HTTP configuration.
#[path = "owned_execution/runs/admission.rs"]
mod admission;
#[path = "owned_execution/windows/beta_window.rs"]
mod beta_window;
#[path = "owned_execution/runs/provider_policy.rs"]
mod provider_policy;
pub(crate) use beta_window::WindowSetup;
/// How long a provider may take to get ready before its window counts as
/// failed. A loaded host needs more than the 15 s this was until 2026-12-25;
/// giving up early only adds another start to the load.
const PROVIDER_SETUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);
#[path = "owned_execution/setup/bootstrap.rs"]
mod bootstrap;
#[path = "owned_execution/runs/budget.rs"]
mod budget;
#[path = "owned_execution/claude_runs/claude.rs"]
mod claude;
#[path = "owned_execution/claude_runs/claude_continuation.rs"]
mod claude_continuation;
#[path = "owned_execution/setup/config.rs"]
mod config;
#[cfg(all(test, unix))]
#[path = "owned_execution/setup/config_tests.rs"]
mod config_tests;
#[path = "owned_execution/deep/deep_slot_gates.rs"]
pub(crate) mod deep_slot_gates;
#[path = "owned_execution/deep/deep_slots.rs"]
mod deep_slots;
pub use deep_slot_gates::{
    set_quota_file as set_parallel_deep_quota_file,
    set_quota_identity as set_parallel_deep_quota_identity,
    QUOTA_FILE_ENV as PARALLEL_DEEP_QUOTA_FILE_ENV,
};
#[path = "owned_execution/managed/desk_tools.rs"]
mod desk_tools;
#[path = "owned_execution/setup/directory.rs"]
mod directory;
#[path = "owned_execution/fast_runs/fast.rs"]
mod fast;
#[path = "owned_execution/fast_runs/fast_bootstrap.rs"]
mod fast_bootstrap;
#[path = "owned_execution/fast_runs/fast_continuity.rs"]
mod fast_continuity;
#[path = "owned_execution/fast_runs/fast_eligibility.rs"]
mod fast_eligibility;
#[path = "owned_execution/fast_runs/fast_pool.rs"]
mod fast_pool;
#[path = "owned_execution/fast_runs/fast_session.rs"]
mod fast_session;
#[path = "owned_execution/windows/group.rs"]
mod group;
#[path = "owned_execution/runs/host_pressure.rs"]
mod host_pressure;
#[path = "owned_execution/runs/inbox_wait.rs"]
mod inbox_wait;
#[path = "owned_execution/managed/managed_observation.rs"]
mod managed_observation;
#[path = "owned_execution/managed/managed_tools.rs"]
mod managed_tools;
#[path = "owned_execution/managed/native_attach.rs"]
mod native_attach;
pub use group::{ConfiguredExecutions, ExecutionTasks};
#[path = "owned_execution/claude_runs/claude_fast.rs"]
mod claude_fast;
#[path = "owned_execution/supervision/liveness.rs"]
mod liveness;
#[path = "owned_execution/workers/retirement.rs"]
mod retirement;
#[path = "owned_execution/runs/run_status.rs"]
mod run_status;
#[path = "owned_execution/runs/session.rs"]
mod session;
#[path = "owned_execution/runs/steering.rs"]
mod steering;
#[path = "owned_execution/runs/stopping.rs"]
mod stopping;
#[path = "owned_execution/supervision/supervisor_heartbeat.rs"]
mod supervisor_heartbeat;
#[path = "owned_execution/supervision/supervisor_lease.rs"]
mod supervisor_lease;
#[cfg(all(test, unix))]
#[path = "owned_execution/supervision/supervisor_lease_tests.rs"]
mod supervisor_lease_tests;
#[path = "owned_execution/windows/window_roles.rs"]
mod window_roles;
#[path = "owned_execution/windows/window_task.rs"]
mod window_task;
#[path = "owned_execution/workers/worker.rs"]
mod worker;
#[path = "owned_execution/workers/worker_continuation.rs"]
mod worker_continuation;
#[path = "owned_execution/workers/worker_retirement.rs"]
mod worker_retirement;
#[path = "owned_execution/setup/workspace.rs"]
mod workspace;
use config::Config;
use orkestr_v2_application::runtime::{ProductionSupervisorConfig, ProductionTakeover};
use orkestr_v2_contracts::OwnerId;
use orkestr_v2_store_sqlite::{BoundSessionMetadata, Store};
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{sync::watch, task::JoinHandle};

/// Run budget of a window's Fast companion. Fast answers quickly; a long
/// command belongs to Deep or a Worker, and a Fast left running only holds
/// the window.
/// Static diagnostic for a refused observation: the store error variant or
/// provider blocker class only, never provider content or identifiers.
pub(crate) fn observation_refused(role: &str, error: &orkestr_runtime::supervisor::Error) {
    eprintln!("{role} observation refused by {error:?}");
}

pub(crate) const FAST_MAX_RUN_MS: u64 = 240_000;
pub(crate) use window_task::WindowTask;

/// Not serializable, clonable or constructible from a browser DTO.
pub struct ConfiguredExecution {
    config: Config,
    store: Store,
    owner: OwnerId,
    token: String,
    directory: PathBuf,
    control: crate::control_registry::ControlRegistry,
    tasks: crate::worker_tasks::WorkerTaskAccess,
    children: crate::owned_children::ChildSet,
    worker_reaps: crate::worker_execution::WorkerReaps,
    offline_python: Option<std::sync::Arc<crate::offline_python::OfflinePythonDispatcher>>,
    workspace_exec: Option<std::sync::Arc<crate::workspace_exec::WorkspaceExecDispatcher>>,
    initial_grant: Option<BoundSessionMetadata>,
    desk_setup: std::sync::Mutex<Option<orkestr_v2_store_sqlite::DeskLoginSetup>>,
    managed_setup: std::sync::Mutex<Option<orkestr_v2_store_sqlite::ManagedOperationSetup>>,
    workspace_grant: Option<std::sync::Arc<orkestr_v2_store_sqlite::WorkspaceGrant>>,
    window: Option<std::sync::Arc<crate::window_runtime::context::Context>>,
    window_workers: Option<crate::worker_execution::WindowWorkers>,
    companion: Option<std::sync::Arc<window_roles::Companion>>,
    /// Claude windows activate on their first native setup only.
    window_activated: std::sync::atomic::AtomicBool,
    /// Heartbeat deferral state, shared by every execution of this window that
    /// heartbeats the same supervisor context.
    supervisor_lease: std::sync::Arc<supervisor_lease::SupervisorLease>,
    fast_factory: Option<Box<ConfiguredExecution>>,
    /// Read-only parallel Deep slots of this window (docs/v2/parallel-deep.md):
    /// shared by the writer (which waits for them before window close) and
    /// the slot pool.
    deep_slots: Option<std::sync::Arc<deep_slots::DeepSlots>>,
    parallel_factory: Option<Box<ConfiguredExecution>>,
    /// Root-recorded native-attach holds (window Deep writer only): while the
    /// owner works in the native session from a terminal, this factory claims
    /// no input and starts no native process (`native_attach`).
    native_attach: Option<std::sync::Arc<crate::native_attach::NativeAttachHolds>>,
}
pub struct ExecutionTask {
    shutdown: watch::Sender<bool>,
    task: JoinHandle<()>,
    children: crate::owned_children::ChildSet,
}

impl ConfiguredExecution {
    /// No provider starts here. Validate local configuration and current machine
    /// session before issuing the trusted supervisor bound to the selected owner.
    pub async fn load(
        store: &Store,
        home: &Path,
        bind: SocketAddr,
        file: &Path,
    ) -> Result<Self, &'static str> {
        let config = Config::load(file, home, bind)?;
        Self::from_config(store, home, config, false).await
    }

    async fn from_config(
        store: &Store,
        home: &Path,
        config: Config,
        scoped_directory: bool,
    ) -> Result<Self, &'static str> {
        let installation = config
            .workspace_authority
            .as_ref()
            .map(|policy| policy.installation(&config.workspace, home))
            .transpose()?;
        let token = config.token(home)?;
        let owner = store
            .authenticate(&token)
            .await
            .map_err(|_| "execution authentication unavailable")?
            .ok_or("execution machine session is not current")?;
        let status = store
            .execution_status(&owner, &config.conversation_id)
            .await
            .map_err(|_| "execution conversation is unavailable to this owner")?;
        let mut supervisor = ProductionSupervisorConfig {
            provider: config.provider.kind(),
            namespace: config.namespace.clone(),
            supervisor_key: config.supervisor_key.clone(),
            takeover: ProductionTakeover::First,
        };
        let (bound, initial_grant, directory) = if config.role == config::ExecutionRole::Fast {
            fast_bootstrap::bind(store, home, &config, &token, supervisor).await?
        } else if let Some(status) = status {
            if !matches!(
                status.phase,
                orkestr_v2_contracts::ExecutionPhase::Completed
                    | orkestr_v2_contracts::ExecutionPhase::Cancelled
            ) {
                return Err(
                    "existing execution requires reconciliation; automatic startup refused",
                );
            }
            // Discovery is read evidence only. Core requires the exact sealed
            // graceful-retirement record, not natural lease expiry or status.
            let (prior_run, incarnation_id) = store
                .terminal_supervisor_candidate(&token, &supervisor, &config.conversation_id)
                .await
                .map_err(|_| "execution restart discovery refused")?
                .ok_or("execution lacks graceful retirement; automatic startup refused")?;
            if status.run_id.as_ref() != Some(&prior_run) {
                return Err("execution restart predecessor changed");
            }
            let directory = if scoped_directory {
                directory::existing_for(home, &config.conversation_id)?
            } else {
                directory::existing(home)?
            };
            supervisor.takeover = ProductionTakeover::ExpiredPredecessor { incarnation_id };
            let (bound, grant) = store
                .reattach_terminal_supervisor(&token, supervisor, &prior_run)
                .await
                .map_err(|_| "execution exact predecessor reattachment refused")?;
            (bound, Some(grant), directory)
        } else {
            let directory = if scoped_directory {
                directory::create_for(home, &config.conversation_id)?
            } else {
                directory::create(home)?
            };
            let bound = store
                .authorize_supervisor(&token, supervisor)
                .await
                .map_err(|_| "execution supervisor authorization refused")?;
            (bound, None, directory)
        };
        let workspace_grant = match (&config.workspace_authority, installation) {
            (Some(policy), Some(installation)) => Some(std::sync::Arc::new(
                policy
                    .register(&bound, &token, &config.conversation_id, installation)
                    .await?,
            )),
            _ => None,
        };
        if let (Some(workspace), Some(metadata)) = (&workspace_grant, &initial_grant) {
            bound
                .bind_workspace_session(&token, workspace, metadata.binding())
                .await
                .map_err(|_| "workspace restart binding refused")?;
        }
        let offline_python = config
            .worker
            .as_ref()
            .filter(|policy| policy.offline_python_enabled())
            .map(|_| {
                crate::offline_python::OfflinePythonDispatcher::opt_in(bound.clone(), token.clone())
                    .map(std::sync::Arc::new)
            })
            .transpose()
            .map_err(|_| "offline Worker sandbox is unavailable")?;
        let control = crate::control_registry::ControlRegistry::new(
            owner.clone(),
            config.conversation_id.clone(),
        );
        let tasks = crate::worker_tasks::WorkerTaskAccess::new(
            owner.clone(),
            config.conversation_id.clone(),
        );
        let worker_reaps = crate::worker_execution::WorkerReaps::new(
            owner.clone(),
            config.conversation_id.clone(),
            config.namespace.clone(),
        );
        Ok(Self {
            config,
            store: bound,
            owner,
            token,
            directory,
            control,
            tasks,
            children: crate::owned_children::ChildSet::default(),
            offline_python,
            workspace_exec: None,
            worker_reaps,
            initial_grant,
            desk_setup: std::sync::Mutex::new(None),
            managed_setup: std::sync::Mutex::new(None),
            workspace_grant,
            window: None,
            window_workers: None,
            companion: None,
            window_activated: std::sync::atomic::AtomicBool::new(false),
            supervisor_lease: Default::default(),
            fast_factory: None,
            deep_slots: None,
            parallel_factory: None,
            native_attach: None,
        })
    }

    /// Install only this factory's bound Store and live transport availability.
    /// Neither handle is constructible through HTTP configuration.
    pub fn install_control(&self, state: crate::AppState) -> Result<crate::AppState, &'static str> {
        if self.config.role == config::ExecutionRole::Fast {
            return state.with_fast_execution_scope(
                self.owner.clone(),
                self.config.conversation_id.clone(),
                crate::execution_registry::ExecutionScope {
                    store: self.store.clone(),
                    control: Some(self.control.clone()),
                    tasks: None,
                },
            );
        }
        state.with_execution_scope(
            self.owner.clone(),
            self.config.conversation_id.clone(),
            crate::execution_registry::ExecutionScope {
                store: self.store.clone(),
                control: Some(self.control.clone()),
                tasks: Some(self.tasks.clone()),
            },
        )
    }

    pub fn start(self) -> ExecutionTask {
        let (shutdown, receiver) = watch::channel(false);
        let children = self.children.clone();
        let task = tokio::spawn(async move {
            if let Err(reason) = self.run(receiver).await {
                // Only static local diagnostics; never provider text, token or paths.
                eprintln!("owned execution paused: {reason}");
            }
        });
        ExecutionTask {
            shutdown,
            task,
            children,
        }
    }

    async fn run(self, shutdown: watch::Receiver<bool>) -> Result<(), &'static str> {
        if self.config.role == config::ExecutionRole::Fast {
            return match self.config.provider {
                config::Provider::Codex => self.run_fast(shutdown).await,
                config::Provider::Claude => self.run_claude_fast(shutdown).await,
            };
        }
        match self.config.provider {
            config::Provider::Codex => self.run_codex(shutdown).await,
            config::Provider::Claude => self.run_claude(shutdown).await,
        }
    }

    async fn current(&self) -> Result<(), &'static str> {
        if self
            .store
            .authenticate(&self.token)
            .await
            .map_err(|_| "execution authentication unavailable")?
            != Some(self.owner.clone())
        {
            return Err("execution machine session is no longer current");
        }
        Ok(())
    }
}

impl ExecutionTask {
    pub async fn shutdown(self) -> Result<(), &'static str> {
        let _ = self.shutdown.send(true);
        let mut task = self.task;
        if tokio::time::timeout(Duration::from_secs(8), &mut task)
            .await
            .is_err()
        {
            task.abort();
            let _ = task.await;
        }
        if !self.children.wait_empty(Duration::from_secs(2)).await {
            return Err("owned child reaping remains unconfirmed");
        }
        Ok(())
    }
}
