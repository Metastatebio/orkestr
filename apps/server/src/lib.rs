//! Local API with separate machine Bearer and browser cookie authentication.

mod capability;
mod conversation;
mod deploy;
mod desktop;
mod http;
mod ledger;
mod legacy;
mod message;
mod native;
#[cfg(target_os = "linux")]
pub mod postfix;
mod provider;
mod push;
mod runtime;
mod status;
mod task;
mod timer;
mod tracker;
mod whatsapp;
#[cfg(unix)]
pub use whatsapp::automatic_reply_transport;
#[cfg(unix)]
pub use whatsapp::route as whatsapp_route;

pub use capability::google_registry_metadata;
pub use capability::mcp_oauth::import_v1 as import_v1_mcp_oauth;
use capability::{
    app_links_http, capability_read_http, capability_registry_http, google_connect,
    intelligence_http, local_files_http, local_files_waiting_http, mcp_oauth, memory_service,
    sites_http, workspace_files_http,
};
pub use conversation::thread_icons;
use conversation::{
    archived_history_http, chats_http, conversation_grants, conversation_posts_http,
    conversation_resources_http, conversation_status_http, conversations_http, sidebar_http,
    sidebar_v1,
};
use deploy::{
    beta_config, beta_discovery_http, deploy_maintenance, deployment_identity, private_file,
    release_interruption,
};
pub use deploy::{build_identity, cut_release, deploy_drain};
use desktop::{
    browser, browser_devices, desktop_host, desktop_http, desktop_inventory_http,
    desktop_open_http, desktop_owner_actions_http, desktop_page, desktop_proxy_http,
    desktop_reservation_http, desktop_sharing_http,
};
pub use http::restricted_http;
use http::{
    auth, auth_limits, credentials_http, owner_password, response_shaping, routes,
    service_credentials, static_ui, vault_http,
};
use ledger::ledger_http;
pub use ledger::{ledger_binding_task, ledger_observer};
use legacy::v1_links;
use message::{
    agent_attachments_http, attachment_transfer, encrypted_upload_http, message_revisions_http,
    message_times_http,
};
pub use message::{attachment_keys_http, encrypted_upload_ingest, message_attachments};
pub use native::{claude_execution, offline_python, owned_children};
use native::{delegated_process, native_attach, native_attach_http, workspace_exec};
pub use provider::provider_quota_http;
use provider::{fast_role_settings_http, provider_payload, provider_policy, provider_sign_in_http};
pub use push::{push_http, push_notify, push_send, push_vapid};
use runtime::{
    automatic_reply_control, execution, execution_accept, execution_registry,
    fast_run_receipt_http, held_inputs, retired_inputs, run_updates_http, source_intake_http,
    source_receipts_http, steering_http, steering_registry, window_http,
};
pub use runtime::{control_dispatch, control_registry, fast_execution, stop_execution};
pub use status::{host_metrics, live_map, observability};
use status::{live, resource_health};
use task::{
    accepted_results_http, task_center_enrollment_http, task_center_http, thread_asks_http,
    worker_discovery,
};
pub use task::{worker_execution, worker_tasks};
use timer::{agent_timers_http, timer_capabilities_http, timer_lifecycle};
pub use timer::{timer_bootstrap, timer_http};
pub use tracker::tracker_scan_pool;
use tracker::{
    tracker_actions_http, tracker_automation_http, tracker_http, tracker_mail_runtime,
    tracker_mail_sources,
};
pub use whatsapp::ingress_peer::{
    serve_whatsapp_ingress_peer, serve_whatsapp_ingress_peer_reporting, RefusalReports,
};
use whatsapp::whatsapp_chats_http;
pub use whatsapp::{
    egress as whatsapp_egress, leaf_link as whatsapp_leaf_link, rendering as whatsapp_rendering,
    whatsapp_chats,
};

use axum::{
    extract::{DefaultBodyLimit, State},
    http::{header, HeaderMap, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
#[cfg(target_os = "linux")]
pub use capability_registry_http::serve_gateway_discovery;
use orkestr_v2_application::StoreError;
use orkestr_v2_contracts::*;
use orkestr_v2_store_sqlite::Store;
pub use static_ui::with_static_ui;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use uuid::Uuid;
pub mod owned_execution;
mod window_runtime;

#[derive(Clone)]
pub struct AppState {
    pub store: Store,
    tracker_mail: Arc<tracker_mail_runtime::TrackerMailRuntime>,
    executions: execution_registry::ExecutionRegistry,
    fast_executions: execution_registry::ExecutionRegistry,
    window_handles: Option<window_runtime::handles::Handles>,
    initial_window: Option<Arc<window_runtime::initial::InitialAuthority>>,
    window_controller: Option<Arc<window_runtime::Controller>>,
    voice_calls: mcp_oauth::bridge::VoiceCalls,
    /// Conversations a voice key can be made for; none by default.
    voice_chats: Arc<std::collections::HashSet<orkestr_v2_contracts::ConversationId>>,
    bootstrap_token: Arc<String>,
    origin: Arc<String>,
    authority: Arc<String>,
    /// Independent setup, password and service authentication budgets.
    auth_limits: auth_limits::AuthBudgets,
    resources: resource_health::ResourceSampler,
    provider_quota: Option<Arc<provider_quota_http::Source>>,
    provider_sign_in: Option<Arc<dyn provider_sign_in_http::Port>>,
    timers: timer_http::DurableOwnerController,
    live_map: Option<Arc<std::path::PathBuf>>,
    /// The host's desk service: desks, ports, start and stop.
    desktop_host: Arc<desktop_host::DesktopHost>,
    /// The saved thread registry of the older runtime.
    v1_threads: Arc<Vec<sidebar_v1::V1Thread>>,
    attachment_export: Option<Arc<message_attachments::ExportDir>>,
    attachment_ingest: Option<Arc<encrypted_upload_ingest::Ingest>>,
    /// "New WhatsApp chat": owner numbers, accounts and the adapter client.
    whatsapp_chats: Option<Arc<whatsapp_chats::WhatsAppChats>>,
    /// The Core WhatsApp route's account and leaf sessions, when configured.
    whatsapp_leaf: Option<whatsapp::leaf_link::LeafHandle>,
    /// Whether this installation can run a conversation's turns on Claude.
    claude_turns: bool,
    /// Restricted-thread broker task and its endpoints (private configuration).
    restricted: Option<Arc<restricted_http::RestrictedRuntime>>,
    /// Operator deploy drain shared by window admission and timer fires.
    deploy_drain: Arc<deploy_drain::DeployDrain>,
    /// Root-recorded release interruptions (ORK-792); unconfigured by default.
    release_interruptions: Option<Arc<release_interruption::ReleaseInterruptions>>,
    /// Release cuts whose holds this process releases (ORK-902).
    cut_releases: Arc<cut_release::CutReleases>,
    /// Root-recorded native-attach holds (`orkestr attach`); unconfigured by default.
    native_attach: Option<Arc<native_attach::NativeAttachHolds>>,
    password_rotation_ready: bool,
    provider_policy: Option<beta_config::provider_routing::ProviderRouting>,
    /// Stored-login reader (trusted startup file); unconfigured by default.
    vault_reader: Arc<vault_http::ReaderState>,
    /// The credentials page's store (ORK-826): the built-in vault by default.
    credentials: credentials_http::Backend,
    /// Where the host's sites catalog is read (ORK-834); none until startup names it.
    sites: sites_http::SitesCatalog,
    /// Where the host's list of the owner's tools and apps is read; none
    /// until startup names it.
    app_links: app_links_http::AppLinks,
    /// The data home, for the weekly overview setting.
    weekly_overview_home: Option<Arc<std::path::PathBuf>>,
    /// Reads a conversation's working folder for the Files panel; none: the
    /// panel says this host cannot show it.
    workspace_reader: Option<Arc<dyn workspace_files_http::reader::Reader>>,
    /// Browser live channels (WebSocket and event-stream push).
    live: Arc<live::Hub>,
    /// Web Push for remembered devices; none: `ORKESTR_PUSH=off` (or not
    /// configured by startup).
    push: Option<Arc<push_http::Push>>,
    /// Google connect (start, callback, vault grant); off until startup reads its file.
    google_connect: google_connect::Slot,
    /// MCP OAuth authorization server; off until startup reads its file.
    mcp_oauth: mcp_oauth::Slot,
}
impl AppState {
    /// Asks every open browser live channel to close (server shutdown), so
    /// browsers reconnect to the next process instead of waiting it out.
    pub fn close_live_channels(&self) {
        self.live.close_all();
    }
    /// Trusted startup: Web Push for remembered devices (`ORKESTR_PUSH`).
    pub fn with_push(mut self, push: push_http::Push) -> Self {
        self.push = Some(Arc::new(push));
        self
    }
    /// Trusted startup: the "needs you" notifier, only when push is on.
    /// Returns whether it was started.
    pub fn start_push_notifier(&self, home: &std::path::Path) -> Result<bool, &'static str> {
        let Some(push) = self.push.clone() else {
            return Ok(false);
        };
        let notifier = Arc::new(push_notify::Notifier::new(push_send::Sender::new()?, home));
        tokio::spawn(notifier.run(push, self.store.clone()));
        Ok(true)
    }
    /// Trusted operator assertion after all unattended consumers use service credentials.
    pub fn with_password_rotation_ready(mut self) -> Self {
        self.password_rotation_ready = true;
        self
    }
    /// The process-wide deploy drain (inert until bound to a home directory).
    pub fn deploy_drain(&self) -> Arc<deploy_drain::DeployDrain> {
        self.deploy_drain.clone()
    }
    pub async fn shutdown_tracker_reads(&self) -> Result<(), &'static str> {
        self.tracker_mail.shutdown().await
    }
    pub async fn shutdown_beta_window(&self) -> Result<(), &'static str> {
        match &self.window_controller {
            Some(controller) => controller.shutdown().await,
            None => Ok(()),
        }
    }
    /// Load only the operator-selected private beta configuration at startup.
    pub fn with_beta_config_file(
        self,
        path: &std::path::Path,
        home: &std::path::Path,
    ) -> Result<Self, &'static str> {
        let config = beta_config::loading::load(path, home)?;
        if config
            .host_full_access
            .as_ref()
            .or(config.managed_host.as_ref())
            .is_some_and(|access| access.providers)
        {
            // Operator opt-in, before any provider session exists.
            orkestr_runtime::provider_access::enable_host_full_access();
        }
        if let Some(fallback) = &config.capacity_fallback {
            // Validated by loading; operator policy before any provider session.
            orkestr_runtime::capacity_fallback::install(fallback.policy()?);
        }
        if let Some(model) = &config.codex_default_model {
            // Validated by loading; before any Deep or Worker dispatch.
            orkestr_v2_store_sqlite::configure_codex_default_model(model)?;
        }
        let stat = std::fs::read_to_string("/proc/self/stat")
            .map_err(|_| "beta manager parent unavailable")?;
        let (_, fields) = stat
            .rsplit_once(") ")
            .ok_or("beta manager parent unavailable")?;
        let parent = fields
            .split_whitespace()
            .nth(1)
            .ok_or("beta manager parent unavailable")?
            .parse::<u32>()
            .map_err(|_| "beta manager parent unavailable")?;
        self.with_beta_config(&config, home, parent)
    }

    /// Trusted startup only. Configuration is never accepted from an HTTP body.
    pub(crate) fn with_beta_config(
        mut self,
        config: &beta_config::BetaConfig,
        home: &std::path::Path,
        manager_pid: u32,
    ) -> Result<Self, &'static str> {
        if self.initial_window.is_some() || self.window_handles.is_some() {
            return Err("beta configuration already installed");
        }
        // Root maintenance is installed before any dispatcher, timer or listener.
        self.deploy_drain
            .bind_maintenance(config.deploy_maintenance_marker.as_deref(), home)?;
        self.store = self
            .store
            .with_capability_lock_operations(config.capability_registry.lock_operations)
            .with_live_capability_runners(config.capability_registry.live_runners.clone());
        self.release_interruptions = config
            .release_interruption_dir
            .as_deref()
            .map(|dir| release_interruption::ReleaseInterruptions::bind(dir, home).map(Arc::new))
            .transpose()?;
        // Every window controller, dispatcher and Deep factory reads the same
        // Root-recorded holds through the configuration it is built from.
        self.native_attach = config
            .native_attach_dir
            .as_deref()
            .map(|dir| native_attach::NativeAttachHolds::bind(dir, home).map(Arc::new))
            .transpose()?;
        let mut config = config.clone();
        config.native_attach = self.native_attach.clone();
        let config = &config;
        self.provider_policy = config.provider_routing.clone();
        let initial = window_runtime::initial::InitialAuthority::new(config)?;
        let handles = window_runtime::handles::Handles::new(
            config.owner_id.clone(),
            config.conversation_id.clone(),
        )?;
        let initial = Arc::new(initial);
        let manager = window_runtime::manager_client::ManagerClient::new(
            config.manager_socket.clone(),
            config.owner_id.clone(),
            config.conversation_id.clone(),
            manager_pid,
        )
        .map_err(|_| "beta manager identity refused")?;
        self.provider_sign_in = Some(Arc::new(provider_sign_in_http::ManagerPort(
            manager.clone(),
        )));
        let controller = Arc::new(
            window_runtime::Controller::new(
                config.clone(),
                home.to_owned(),
                self.store.clone(),
                initial.clone(),
                handles.clone(),
                manager,
            )?
            .with_deploy_drain(self.deploy_drain.clone())
            .with_cut_releases(self.cut_releases.clone()),
        );
        controller.start_dispatcher();
        self.window_controller = Some(controller);
        self.voice_chats = Arc::new(config.voice_conversations.clone());
        self.initial_window = Some(initial);
        self.window_handles = Some(handles);
        // An installed Claude window runtime is the Claude turn path for the
        // owner's per-conversation provider setting.
        if config.claude.is_some() {
            self = self.with_claude_turns();
        }
        Ok(self)
    }
    /// Trusted startup only: where attached files are written for the provider.
    pub fn with_attachment_export(mut self, export: message_attachments::ExportDir) -> Self {
        self.store.configure_attachment_export(export.clone());
        self.attachment_export = Some(Arc::new(export));
        self
    }
    pub fn with_attachment_ingest_file(
        mut self,
        path: &std::path::Path,
    ) -> Result<Self, &'static str> {
        self.attachment_ingest = Some(Arc::new(encrypted_upload_ingest::Ingest::load(path)?));
        Ok(self)
    }
    pub fn with_attachment_ingest_home(
        mut self,
        home: &std::path::Path,
    ) -> Result<Self, &'static str> {
        self.attachment_ingest = Some(Arc::new(encrypted_upload_ingest::Ingest::provision(
            &home.join("keys/attachment-ingest.age"),
        )?));
        Ok(self)
    }
    pub fn with_provider_quota_sources(mut self, sources: &str) -> Result<Self, &'static str> {
        self.provider_quota = Some(Arc::new(provider_quota_http::Source::parse(sources)?));
        Ok(self)
    }
    /// The enrolled owner and account of the Codex quota file.
    pub fn codex_quota_identity(&self) -> Option<(uuid::Uuid, uuid::Uuid)> {
        self.provider_quota.as_ref()?.codex_identity()
    }
    /// Trusted startup only: the saved thread registry next to this file.
    pub fn with_saved_v1_threads(mut self, config: &std::path::Path) -> Self {
        self.v1_threads = Arc::new(sidebar_v1::load(config));
        self
    }
    /// Trusted startup only: the host desk service's socket.
    pub fn with_desktop_host(mut self, socket: std::path::PathBuf) -> Self {
        self.desktop_host = Arc::new(desktop_host::DesktopHost::new(socket));
        self
    }
    /// Trusted startup only: the private "New WhatsApp chat" configuration
    /// (owner numbers, rules and grants).
    pub fn with_whatsapp_chats_file(
        mut self,
        path: &std::path::Path,
    ) -> Result<Self, &'static str> {
        let chats = whatsapp_chats::WhatsAppChats::load(path)?;
        if let Some(dir) = chats.rules_dir() {
            self.store
                .configure_whatsapp_new_chat_rules(dir.into())
                .map_err(|_| "whatsapp_rules_already_configured")?;
        }
        self.whatsapp_chats = Some(Arc::new(chats));
        Ok(self)
    }
    /// Trusted startup only: the Core WhatsApp route's shared leaf handle.
    /// New chats use it while the route owner is Core.
    pub fn with_whatsapp_leaf(mut self, leaf: whatsapp::leaf_link::LeafHandle) -> Self {
        self.whatsapp_leaf = Some(leaf);
        self
    }
    /// The Deep house rules (ORK-794) from the configured agent grants: the
    /// reply attachment command for turns that carry no chat rules. The server
    /// binary installs them once at startup.
    pub fn deep_house_rules(
        &self,
    ) -> Option<orkestr_runtime::execution::house_rules::DeepHouseRules> {
        Some(self.whatsapp_chats.as_ref()?.agent_timers()?.house_rules())
    }
    /// Trusted startup only: the Claude execution path for conversation turns
    /// is installed, so owners may select Claude in conversation settings.
    pub fn with_claude_turns(mut self) -> Self {
        self.claude_turns = true;
        self
    }
    /// Trusted startup only: `<home>/weekly-overview.json` says which chat gets
    /// the weekly goals overview and when. A missing file means none.
    pub fn with_weekly_overview(mut self, home: &std::path::Path) -> Self {
        self.weekly_overview_home = Some(Arc::new(home.into()));
        self
    }
    /// The ordinary server owns the bounded controller task and its shutdown.
    /// With a beta window runtime, every timer occurrence also queues its Deep
    /// turn and wakes the window dispatcher; otherwise only the input is admitted.
    pub fn start_timers(
        &self,
        supervisor: Option<Store>,
        bootstrap: timer_bootstrap::TimerSupervisorBootstrap,
    ) -> timer_lifecycle::TimerTask {
        timer_lifecycle::TimerTask::start(
            supervisor,
            bootstrap,
            self.durable_controller(),
            self.timers.ready.clone(),
        )
    }
    /// The controller of each timer supervisor lifecycle: the deploy drain's
    /// pause, tracker mail, the release cuts this process accepted (ORK-902,
    /// for the ledger pass) and window dispatch.
    pub(crate) fn durable_controller(
        &self,
    ) -> impl Fn(Store) -> timer_http::durable::DurableTimerController + Send + 'static {
        let drain = self.deploy_drain.clone();
        let tracker_mail = self.tracker_mail.clone();
        let cut_releases = self.cut_releases.clone();
        let window = self.window_controller.as_ref().map(Arc::downgrade);
        let home = self.weekly_overview_home.clone();
        let origin = self.origin.clone();
        move |supervisor| {
            let drain = drain.clone();
            // A deploy drain defers fires: due occurrences stay due in Core.
            let mut controller = timer_http::durable::DurableTimerController::new(supervisor)
                .with_pause(Arc::new(move || drain.is_draining()))
                .with_tracker_mail(tracker_mail.clone())
                .with_weekly_overview(home.as_deref().map(|home| {
                    timer_http::weekly_overview::WeeklyOverviewCheck::at(home, &origin)
                }))
                .with_cut_releases(cut_releases.clone());
            if let Some(window) = window.clone() {
                controller = controller.with_window_dispatch(Arc::new(move || {
                    if let Some(window) = window.upgrade() {
                        window.wake_dispatcher();
                    }
                }));
            }
            controller
        }
    }
    pub fn new(
        store: Store,
        bootstrap_token: String,
        origin: String,
    ) -> Result<Self, &'static str> {
        if bootstrap_token.len() < 32 {
            return Err("bootstrap token needs at least 32 characters");
        }
        let uri: axum::http::Uri = origin.parse().map_err(|_| "invalid origin")?;
        if !matches!(uri.scheme_str(), Some("http" | "https"))
            || uri.path_and_query().is_some_and(|p| p.as_str() != "/")
            || origin.ends_with('/')
        {
            return Err("origin must be an http(s) origin without path");
        }
        let authority = uri
            .authority()
            .ok_or("origin needs authority")?
            .as_str()
            .to_owned();
        if authority.contains('@') {
            return Err("origin cannot contain user information");
        }
        let deploy_drain = Arc::<deploy_drain::DeployDrain>::default();
        let write_fence = Arc::clone(&deploy_drain);
        let store = store.with_capability_write_fence(move || write_fence.registry_writes_held());
        Ok(Self {
            timers: timer_http::DurableOwnerController::new(store.clone()),
            tracker_mail: Arc::new(tracker_mail_runtime::TrackerMailRuntime::new()?),
            store,
            executions: execution_registry::ExecutionRegistry::default(),
            fast_executions: execution_registry::ExecutionRegistry::default(),
            window_handles: None,
            initial_window: None,
            window_controller: None,
            voice_calls: Default::default(),
            voice_chats: Arc::default(),
            bootstrap_token: Arc::new(bootstrap_token),
            origin: Arc::new(origin),
            authority: Arc::new(authority),
            auth_limits: auth_limits::AuthBudgets::configured(|name| std::env::var(name).ok()),
            resources: resource_health::ResourceSampler::new(),
            provider_quota: None,
            provider_sign_in: None,
            live_map: None,
            desktop_host: Arc::new(desktop_host::DesktopHost::new(desktop_host::SOCKET.into())),
            v1_threads: Default::default(),
            attachment_export: None,
            attachment_ingest: None,
            whatsapp_chats: None,
            whatsapp_leaf: None,
            password_rotation_ready: false,
            provider_policy: None,
            vault_reader: Arc::default(),
            credentials: Default::default(),
            sites: Default::default(),
            app_links: Default::default(),
            weekly_overview_home: None,
            workspace_reader: None,
            claude_turns: false,
            restricted: None,
            deploy_drain,
            release_interruptions: None,
            cut_releases: Arc::default(),
            native_attach: None,
            live: Arc::default(),
            push: None,
            google_connect: Default::default(),
            mcp_oauth: Default::default(),
        })
    }
}
#[derive(Debug)]
pub struct Error(StatusCode, &'static str, &'static str);
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (
            self.0,
            Json(ApiError {
                code: self.1.into(),
                message: self.2.into(),
                // The id the observing layer returns in `x-request-id`.
                request_id: observability::request_id()
                    .unwrap_or_else(|| Uuid::new_v4().to_string()),
                retryable: self.0 == StatusCode::SERVICE_UNAVAILABLE,
            }),
        )
            .into_response()
    }
}
impl From<StoreError> for Error {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::ProviderGenerationMismatch => Self(
                StatusCode::CONFLICT,
                "provider_generation_changed",
                "Conversation provider changed before input admission",
            ),
            StoreError::SourceSuperseded => Self(
                StatusCode::CONFLICT,
                "source_superseded",
                "Source run no longer takes continuations",
            ),
            StoreError::Invalid => Self(
                StatusCode::BAD_REQUEST,
                "invalid_input",
                "Invalid input or cursor",
            ),
            StoreError::Conflict => Self(
                StatusCode::CONFLICT,
                "idempotency_conflict",
                "Request key already used with different content",
            ),
            StoreError::NotFound => {
                Self(StatusCode::NOT_FOUND, "not_found", "Conversation not found")
            }
            StoreError::AlreadySetup => Self(
                StatusCode::CONFLICT,
                "already_setup",
                "Administrator already exists",
            ),
            StoreError::Archived => Self(
                StatusCode::CONFLICT,
                "conversation_archived",
                "This chat is archived. It takes no new messages.",
            ),
            StoreError::Unavailable => Self(
                StatusCode::SERVICE_UNAVAILABLE,
                "store_unavailable",
                "Storage unavailable",
            ),
        }
    }
}
pub(crate) fn unauthorized() -> Error {
    Error(
        StatusCode::UNAUTHORIZED,
        "unauthorized",
        "Authentication required",
    )
}
/// Machine credentials and Bearer authority cannot be used by Origin-bearing clients.
pub(crate) fn machine_request(headers: &HeaderMap) -> Result<(), Error> {
    if headers.contains_key(header::ORIGIN) {
        return Err(Error(
            StatusCode::FORBIDDEN,
            "machine_origin_rejected",
            "Machine authentication requires no Origin header",
        ));
    }
    Ok(())
}
pub(crate) async fn owner(state: &AppState, headers: &HeaderMap) -> Result<OwnerId, Error> {
    if headers.contains_key(header::COOKIE) {
        if headers.contains_key(header::AUTHORIZATION) {
            return Err(unauthorized());
        }
        return browser::owner(state, headers).await;
    }
    machine_request(headers)?;
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(unauthorized)?;
    state
        .store
        .authenticate(token)
        .await?
        .ok_or_else(unauthorized)
}
async fn guard(
    State(state): State<AppState>,
    mut request: axum::extract::Request,
    next: middleware::Next,
) -> Response {
    let mcp_received = (request.uri().path() == mcp_oauth::bridge::PATH)
        .then(|| mcp_oauth::bridge::ReceivedAt(tokio::time::Instant::now()));
    if let Some(received) = mcp_received {
        request.extensions_mut().insert(received);
    }
    if mcp_oauth::disabled_route(&state, &request) {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Some(origin) = request.headers().get(header::ORIGIN) {
        let origin = origin.to_str().unwrap_or_default();
        let path = request.uri().path();
        if origin != state.origin.as_str() && !mcp_oauth::bridge::page_origin(&state, path, origin)
        {
            return Error(StatusCode::FORBIDDEN, "origin_rejected", "Origin rejected")
                .into_response();
        }
    }
    let browser_guard = browser::guard(
        &state,
        request.method(),
        request.uri().path(),
        request.headers(),
    );
    let checked = if let Some(received) = mcp_received {
        match tokio::time::timeout_at(received.deadline(), browser_guard).await {
            Ok(result) => result,
            Err(_) => return mcp_oauth::bridge::request_timeout(),
        }
    } else {
        browser_guard.await
    };
    if let Err(error) = checked {
        return error.into_response();
    }
    let deadline = if encrypted_attachment_slow_path(request.method(), request.uri().path()) {
        // Only an authenticated native upload's bounded verification/export
        // operation gets this allowance. Chunks and every other route retain
        // their existing limits; cancellation drops the private temporary file.
        if owner(&state, request.headers()).await.is_err() {
            return unauthorized().into_response();
        }
        Duration::from_secs(15 * 60)
    } else if request.uri().path().starts_with(mcp_oauth::bridge::UPLOADS) {
        mcp_oauth::bridge::UPLOAD_LIMIT
    } else if request.uri().path().starts_with(mcp_oauth::bridge::VOICE) {
        mcp_oauth::bridge::VOICE_LIMIT
    } else if request.uri().path() == mcp_oauth::bridge::PATH {
        Duration::from_secs(145)
    } else if desktop_slow_path(request.uri().path()) {
        Duration::from_secs(60)
    } else {
        Duration::from_secs(10)
    };
    let keeps_cache = own_cache_control(request.uri().path());
    let mut response = match tokio::time::timeout(deadline, next.run(request)).await {
        Ok(response) => response,
        Err(_) => {
            return Error(
                StatusCode::REQUEST_TIMEOUT,
                "request_timeout",
                "Request deadline exceeded",
            )
            .into_response()
        }
    };
    if !(keeps_cache && response.headers().contains_key(header::CACHE_CONTROL)) {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    }
    response
        .headers_mut()
        .insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
    response
}
/// Routes whose own `Cache-Control` stands: thread icons (cached privately
/// for an hour, so a re-mounted avatar is not fetched again) and the live
/// event stream (`no-transform` for buffering proxies). Every other API
/// response is `no-store`.
fn own_cache_control(path: &str) -> bool {
    if path == mcp_oauth::bridge::PATH {
        return true;
    }
    path.starts_with("/api/v2/thread-icons/") || path == "/api/v2/live/events"
}

#[test]
fn only_icons_and_the_live_stream_keep_their_cache_header() {
    assert!(own_cache_control("/api/v2/thread-icons/0123456789abcdef"));
    assert!(own_cache_control("/api/v2/live/events"));
    assert!(!own_cache_control("/api/v2/live"));
    assert!(!own_cache_control("/api/v2/attachments/x"));
    assert!(!own_cache_control("/api/v2/sidebar"));
}
fn encrypted_attachment_slow_path(method: &axum::http::Method, path: &str) -> bool {
    if *method != axum::http::Method::POST {
        return false;
    }
    let parts: Vec<_> = path.trim_start_matches('/').split('/').collect();
    match parts.as_slice() {
        ["api", "v2", "conversations", conversation, "encrypted-uploads", upload, "attachment"] => {
            [conversation, upload]
                .iter()
                .all(|v| uuid::Uuid::parse_str(v).is_ok_and(|id| !id.is_nil()))
        }
        _ => false,
    }
}

#[test]
fn encrypted_upload_attachment_deadline_is_exact_post_and_valid_scopes_only() {
    use axum::http::Method;
    let path="/api/v2/conversations/00000000-0000-4000-8000-000000000001/encrypted-uploads/00000000-0000-4000-8000-000000000002/attachment";
    assert!(encrypted_attachment_slow_path(&Method::POST, path));
    assert!(!encrypted_attachment_slow_path(&Method::GET, path));
    assert!(!encrypted_attachment_slow_path(
        &Method::POST,
        &path.replace("/attachment", "/complete")
    ));
    assert!(!encrypted_attachment_slow_path(
        &Method::POST,
        &path.replace("00000000-0000-4000-8000-000000000001", "invalid")
    ));
    assert!(!encrypted_attachment_slow_path(
        &Method::POST,
        &path.replace(
            "00000000-0000-4000-8000-000000000002",
            "00000000-0000-0000-0000-000000000000"
        )
    ));
}
/// Starting, stopping or restarting a desk waits for its units.
fn desktop_slow_path(path: &str) -> bool {
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    matches!(
        parts.as_slice(),
        ["api", "v2", "conversations", _, "desktops", _, "reset"]
            | ["api", "v2", "desktops", _, "start" | "stop"]
    )
}

#[cfg(test)]
#[test]
fn only_desk_lifecycle_routes_get_the_long_deadline() {
    for path in [
        "/api/v2/conversations/c/desktops/pa/reset",
        "/api/v2/desktops/pa/start",
        "/api/v2/desktops/pa/stop",
    ] {
        assert!(desktop_slow_path(path), "{path}");
    }
    for path in [
        "/api/v2/conversations/c/desktops/pa/acquire",
        "/api/v2/conversations/c/desktops/pa/release",
        "/api/v2/desktops/pa/link",
        "/api/v2/conversations/c/messages",
    ] {
        assert!(!desktop_slow_path(path), "{path}");
    }
}

pub fn router(state: AppState) -> Router {
    router_with_google_catalog(state, google_registry_metadata::RegistryCatalog::empty())
}
/// Counts what keeps Core from carrying WhatsApp output after a hard switch,
/// for offline hard-switch preparation: output kinds Core does not produce
/// yet, and missing pieces of the egress runtime.
pub fn whatsapp_egress_blocker_count() -> usize {
    whatsapp_egress_blockers().len()
}

/// The names behind [`whatsapp_egress_blocker_count`].
pub fn whatsapp_egress_blockers() -> Vec<&'static str> {
    let mut blockers: Vec<&'static str> = whatsapp::egress::kinds::switch_blockers()
        .map(|kind| kind.id)
        .collect();
    #[cfg(unix)]
    blockers.extend(
        whatsapp::egress::runtime::RUNTIME_BLOCKERS
            .iter()
            .map(|(name, _)| *name),
    );
    #[cfg(not(unix))]
    blockers.push("egress_runtime_unsupported");
    blockers
}

pub fn router_with_google_catalog(
    state: AppState,
    catalog: google_registry_metadata::RegistryCatalog,
) -> Router {
    Router::new()
        .route("/api/v2/health",get(|State(state): State<AppState>| async move { Json(serde_json::json!({"status":"ok","product":"orkestr-v2","contract_version":0,"fixture_mode":false,"features":native_attach_http::features(&state,&["message_author","message_local_origin_spans_v1","message_revisions_v1","message_retries_v1","thread_asks","agent_timers","source_receipts_v1","root_intake_v1","fast_run_receipts_v1","provider_quotas_v1","provider_sign_in_v1","local_files_v1","local_file_writes_waiting_v1","vault_v1","held_input_lookup_v1","credentials_v1","sites_v1","app_links_v1","history_before_v1","request_metrics_v1","workspace_files_v1","run_updates_v1","live_channel_v1","browser_devices_v1","task_ledger_v1","ledger_needs_you_v2","whatsapp_needs_you_v1","whatsapp_activity_v1"]),"build":build_identity::identity(),"deployment":deployment_identity::identity(),"cut_turns":state.cut_turns()})) }))
        .route("/api/v2/setup",get(auth::setup_status).post(auth::setup))
        .route("/api/v2/session",post(auth::session))
        .route("/api/v2/machine/session",post(auth::session))
        .route("/api/v2/browser/session",post(browser::login).get(browser::session).delete(browser::logout))
        .route("/api/v2/browser/password",post(owner_password::change))
        .route("/api/v2/browser/security",get(owner_password::status))
        .route("/api/v2/browser/service-credentials",get(service_credentials::list).post(service_credentials::create))
        .route("/api/v2/browser/service-credentials/{id}",delete(service_credentials::revoke))
        .route("/api/v2/browser/devices",get(browser_devices::list))
        .route("/api/v2/browser/devices/{id}",delete(browser_devices::revoke))
        .route("/api/v2/push/vapid-key",get(push_http::vapid_key))
        .route("/api/v2/push/needs-you",get(push_http::needs_you))
        .route("/api/v2/push/subscription",get(push_http::status).put(push_http::subscribe).delete(push_http::unsubscribe))
        .route("/api/v2/machine/service-session",post(service_credentials::exchange))
        .route("/api/v2/projects",get(routes::projects).post(routes::create_project))
        .route("/api/v2/resources",get(resource_health::resources))
        .route("/api/v2/provider-quotas",get(provider_quota_http::read))
        .route("/api/v2/live-map",get(live_map::read))
        .route("/api/v2/conversations/{id}",get(routes::snapshot))
        .route("/api/v2/conversations",get(conversations_http::list).post(conversations_http::create))
        .route("/api/v2/conversations/{id}/accepted-results",get(accepted_results_http::read))
        .route("/api/v2/conversations/{id}/updates",get(run_updates_http::read))
        .route("/api/v2/beta",get(beta_discovery_http::read))
        .route("/api/v2/conversations/{id}/intelligence",get(intelligence_http::read))
        .route("/api/v2/conversations/{id}/window",get(window_http::status).post(window_http::admit))
        .route("/api/v2/conversations/{id}/window/queue",get(window_http::queue))
        .route("/api/v2/conversations/{id}/window/reconcile",post(window_http::reconcile))
        .route("/api/v2/conversations/{id}/window/reset-native",post(window_http::reset_native))
        .route("/api/v2/conversations/{id}/provider-handoffs",post(window_http::handoff_provider))
        .route("/api/v2/conversations/{id}/provider-handoffs/{key}",get(window_http::handoff_receipt))
        .route("/api/v2/conversations/{id}/execution",get(execution::status))
        .route("/api/v2/conversations/{id}/fast/execution",get(execution::fast_status))
        .route("/api/v2/conversations/{id}/workers",get(worker_discovery::list))
        .route("/api/v2/conversations/{id}/worker-tasks",get(worker_tasks::list).post(worker_tasks::create))
        .route("/api/v2/conversations/{id}/worker-tasks/{task}/hold",post(worker_tasks::hold))
        .route("/api/v2/conversations/{id}/worker-tasks/{task}/payload",delete(worker_tasks::remove))
        .route("/api/v2/conversations/{id}/stop",post(execution::stop))
        .route("/api/v2/conversations/{id}/parallel/stop",post(execution::parallel_stop))
        .route("/api/v2/conversations/{id}/fast/stop",post(execution::fast_stop))
        .route("/api/v2/conversations/{id}/steer",post(steering_http::submit))
        .route("/api/v2/conversations/{id}/steering/{key}",get(steering_http::status))
        .route("/api/v2/conversations/{id}/accept",post(execution_accept::accept))
        .route("/api/v2/conversations/{id}/payloads",get(provider_payload::read_many))
        .route("/api/v2/conversations/{id}/payloads/{payload}",get(provider_payload::read).delete(provider_payload::remove))
        .route("/api/v2/conversations/{id}/held-inputs",get(held_inputs::read))
        .route("/api/v2/conversations/{id}/inputs/{input}",get(retired_inputs::state))
        .route("/api/v2/conversations/{id}/inputs/{input}/start",post(retired_inputs::start))
        .route("/api/v2/conversations/{id}/runs/{run}/start-again",post(retired_inputs::start_turn_again))
        .route("/api/v2/conversations/{id}/inputs/{input}/drop",post(retired_inputs::drop))
        .route("/api/v2/conversations/{id}/inputs/{input}/retire",post(retired_inputs::retire))
        .route("/api/v2/conversations/{id}/inputs/{input}/settle-stale",post(retired_inputs::settle_stale))
        .route("/api/v2/conversations/{id}/messages",post(routes::message))
        .route("/api/v2/conversations/{id}/messages/{message}/revisions",get(message_revisions_http::history).post(message_revisions_http::revise))
        .route("/api/v2/conversations/{id}/events",get(routes::events))
        .merge(timer_http::routes(state.timers.clone()))
        .nest("/api/v2",attachment_transfer::router())
        .nest("/api/v2",automatic_reply_control::router())
        .merge(memory_service::router(state.clone()))
        .merge(archived_history_http::router())
        .merge(source_receipts_http::router())
        .merge(source_intake_http::router())
        .merge(fast_run_receipt_http::router())
        .merge(conversation_resources_http::router())
        .merge(fast_role_settings_http::router())
        .merge(provider_sign_in_http::router())
        .merge(conversation_status_http::router())
        .merge(native_attach_http::router())
        .merge(host_metrics::router())
        .merge(observability::owner_http::router())
        .merge(desktop_http::router())
        .merge(desktop_inventory_http::router())
        .merge(desktop_owner_actions_http::router())
        .merge(desktop_open_http::router())
        .merge(desktop_sharing_http::router())
        .merge(desktop_reservation_http::router())
        .merge(desktop_proxy_http::router())
        .merge(desktop_page::router())
        .merge(sidebar_http::router())
        .merge(chats_http::router())
        .merge(message_attachments::router())
        .merge(encrypted_upload_http::router())
        .merge(attachment_keys_http::router())
        .merge(message_times_http::router())
        .merge(conversation_posts_http::router())
        .merge(tracker_http::router())
        .merge(tracker_actions_http::router())
        .merge(tracker_automation_http::router())
        .merge(thread_icons::router())
        .merge(thread_asks_http::router())
        .merge(local_files_http::router())
        .merge(local_files_waiting_http::router())
        .merge(agent_timers_http::router())
        .merge(capability_registry_http::router())
        .merge(capability_read_http::router())
        .merge(ledger_http::router())
        .merge(task_center_http::router())
        .merge(task_center_enrollment_http::router())
        .merge(agent_attachments_http::router())
        .merge(timer_capabilities_http::router())
        .merge(v1_links::router())
        .merge(whatsapp_chats_http::router())
        .merge(whatsapp::device_link::router())
        .merge(whatsapp::presentation_http::router())
        .merge(restricted_http::router())
        .merge(google_registry_metadata::router(catalog))
        .merge(vault_http::router())
        .merge(credentials_http::router())
        .merge(google_connect::router())
        .merge(mcp_oauth::router())
        .merge(sites_http::router())
        .merge(app_links_http::router())
        .merge(workspace_files_http::router())
        .merge(live::router())
        // Labels each matched request with its route template for logs and metrics.
        .route_layer(middleware::from_fn(observability::record_route))
        .fallback(|| async { Error(StatusCode::NOT_FOUND,"not_found","Endpoint not found") })
        .layer(DefaultBodyLimit::max(40 * 1024))
        .layer(middleware::from_fn_with_state(state.clone(),guard))
        .layer(middleware::from_fn(response_shaping::shape))
        .layer(middleware::from_fn(whatsapp::device_link::never_cache_qr))
        .with_state(state)
}
