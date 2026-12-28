use orkestr_v2_server::{
    build_identity,
    owned_execution::{ConfiguredExecution, ConfiguredExecutions},
    router_with_google_catalog, AppState,
};
use orkestr_v2_store_sqlite::{store_diagnostics::Operation as StoreOperation, Store};
use std::io::Read;
use std::path::PathBuf;
#[path = "deploy/bind_config.rs"]
mod bind_config;
#[cfg(target_os = "linux")]
#[path = "http/password_recovery.rs"]
mod password_recovery;
#[path = "deploy/shutdown_signal.rs"]
mod shutdown_signal;
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let arguments = std::env::args().skip(1).collect::<Vec<_>>();
    if arguments.first().map(String::as_str) == Some("--check-whatsapp-route") {
        let [_, database, route] = arguments.as_slice() else {
            return Err("usage: orkestr-v2-server --check-whatsapp-route DATABASE ROUTE_FILE\n\
                 Run it as Core's user with a read-only view of the data directory while Core runs. \
                 Never run it as root on a closed database: SQLite leaves root-owned -wal and -shm \
                 files, and Core cannot start."
                .into());
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let bindings = runtime.block_on(orkestr_v2_server::whatsapp_route::check(
            std::path::Path::new(database),
            std::path::Path::new(route),
        ))?;
        println!("whatsapp_route_check ok bindings={bindings}");
        return Ok(());
    }
    if arguments == ["--recover-owner-password"] {
        #[cfg(target_os = "linux")]
        {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            let result = runtime.block_on(password_recovery::run());
            runtime.shutdown_timeout(std::time::Duration::from_secs(2));
            return result;
        }
        #[cfg(not(target_os = "linux"))]
        return Err("operator recovery requires Linux".into());
    }
    if arguments == ["--import-v1-mcp-oauth"] {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        let result = runtime.block_on(import_v1_mcp_oauth());
        runtime.shutdown_timeout(std::time::Duration::from_secs(2));
        return result;
    }
    if arguments == ["--whatsapp-egress-blockers"] {
        // The count on stdout is the hard-switch prep contract; the names
        // go to stderr for the operator.
        let blockers = orkestr_v2_server::whatsapp_egress_blockers();
        for blocker in &blockers {
            eprintln!("whatsapp_egress_blocker {blocker}");
        }
        println!("{}", blockers.len());
        return Ok(());
    }
    if let Some(output) = build_identity::version_output(&arguments)? {
        println!("{output}");
        return Ok(());
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(serve());
    // No detached task or blocking job may delay exit after serve() returns.
    runtime.shutdown_timeout(std::time::Duration::from_secs(2));
    result
}

// A 10,000-event window uses at most 10,000 * (488 + 5 * (128 + 160 + 100) + 1)
// = 24,290,000 bytes for compact records, including six-byte JSON escapes for
// every identifier character and a comma per record. 32 MiB also leaves the
// legacy 4 MiB allowance for OAuth and grant rows, plus envelope and formatting.
const V1_MCP_IMPORT_MAX_BYTES: u64 = 32 << 20;

fn read_v1_mcp_import(reader: impl Read) -> std::io::Result<Vec<u8>> {
    let mut input = Vec::new();
    reader
        .take(V1_MCP_IMPORT_MAX_BYTES + 1)
        .read_to_end(&mut input)?;
    if input.len() as u64 > V1_MCP_IMPORT_MAX_BYTES {
        return Err(std::io::Error::other("mcp_oauth_import_input_too_large"));
    }
    Ok(input)
}

/// Imports the previous runtime's MCP OAuth hashes and journal from stdin
/// into `$ORKESTR_V2_HOME/core.sqlite3` and prints counts.
async fn import_v1_mcp_oauth() -> Result<(), Box<dyn std::error::Error>> {
    let home =
        PathBuf::from(std::env::var("ORKESTR_V2_HOME").map_err(|_| "ORKESTR_V2_HOME is required")?);
    if !home.is_absolute() {
        return Err("ORKESTR_V2_HOME must be absolute".into());
    }
    let input = read_v1_mcp_import(std::io::stdin().lock())?;
    let line = orkestr_v2_server::import_v1_mcp_oauth(&home.join("core.sqlite3"), &input).await?;
    println!("{line}");
    Ok(())
}

/// Deep burst quiet window in ms (default 2500, 0 = off, at most 10000):
/// owner messages split by WhatsApp within this window get one Deep turn.
const DEEP_BURST_QUIET_ENV: &str = "ORKESTR_V2_DEEP_BURST_QUIET_MS";

fn deep_burst_quiet_ms(value: Option<&str>) -> i64 {
    use orkestr_v2_store_sqlite::{DEFAULT_DEEP_BURST_QUIET_MS, MAX_DEEP_BURST_QUIET_MS};
    match value.map(|v| v.trim().parse::<i64>()) {
        None => DEFAULT_DEEP_BURST_QUIET_MS,
        Some(Ok(ms)) if (0..=MAX_DEEP_BURST_QUIET_MS).contains(&ms) => ms,
        Some(_) => {
            // A typo never stops the server: keep the default and say so.
            eprintln!(
                "{DEEP_BURST_QUIET_ENV} must be 0..={MAX_DEEP_BURST_QUIET_MS}; using {DEFAULT_DEEP_BURST_QUIET_MS}"
            );
            DEFAULT_DEEP_BURST_QUIET_MS
        }
    }
}

/// Where a message the owner sends while their request runs goes into that
/// running turn: `off` (default), `all`, or conversation IDs, comma-separated.
const STEER_WAITING_ENV: &str = "ORKESTR_V2_STEER_WAITING_OWNER";

fn steer_waiting(value: Option<&str>) -> orkestr_v2_store_sqlite::SteerWaiting {
    use orkestr_v2_store_sqlite::SteerWaiting;
    let chats = |list: &str| {
        list.split(',')
            .map(|id| id.trim().parse().map(orkestr_v2_contracts::ConversationId))
            .collect::<Result<_, uuid::Error>>()
    };
    match value.map(str::trim) {
        None | Some("" | "off") => SteerWaiting::Off,
        Some("all") => SteerWaiting::All,
        Some(list) => match chats(list) {
            Ok(chats) => SteerWaiting::Only(std::sync::Arc::new(chats)),
            Err(_) => {
                eprintln!("{STEER_WAITING_ENV} must be off, all or conversation IDs; using off");
                SteerWaiting::Off
            }
        },
    }
}

/// Agent timers' rolling 24-hour create cap: the server default (chats with
/// other people and chats without an owner setting, default 24) and the
/// default of chats the owner marked owner-only (default 200). Each is
/// `off` or 1..=10000; the hourly and live-timer caps are not configurable.
const AGENT_TIMER_DAILY_ENV: &str = "ORKESTR_V2_AGENT_TIMER_DAILY_CREATES_MAX";
const AGENT_TIMER_OWNER_ONLY_DAILY_ENV: &str =
    "ORKESTR_V2_AGENT_TIMER_OWNER_ONLY_DAILY_CREATES_MAX";

fn agent_timer_daily_caps(
    default: Option<&str>,
    owner_only: Option<&str>,
) -> orkestr_v2_contracts::AgentTimerDailyCaps {
    use orkestr_v2_contracts::parse_agent_timer_daily_cap;
    let mut caps = orkestr_v2_contracts::AgentTimerDailyCaps::default();
    for (name, value, slot) in [
        (AGENT_TIMER_DAILY_ENV, default, &mut caps.default),
        (
            AGENT_TIMER_OWNER_ONLY_DAILY_ENV,
            owner_only,
            &mut caps.owner_only,
        ),
    ] {
        let Some(value) = value else { continue };
        match parse_agent_timer_daily_cap(value) {
            Some(cap) => *slot = cap,
            // A typo never stops the server: keep the default and say so.
            None => eprintln!("{name} must be off or 1..=10000; using the default"),
        }
    }
    caps
}

fn coordinator_config_path() -> PathBuf {
    std::env::var_os("ORKESTR_V2_COORDINATOR_CONFIG_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/lib/orkestr-coordinator/pin/coordinator-pin.json"))
}

async fn serve() -> Result<(), Box<dyn std::error::Error>> {
    let home =
        PathBuf::from(std::env::var("ORKESTR_V2_HOME").map_err(|_| "ORKESTR_V2_HOME is required")?);
    if !home.is_absolute() {
        return Err("ORKESTR_V2_HOME must be absolute".into());
    }
    std::fs::create_dir_all(&home)?;
    let home = home.canonicalize()?;
    if let Ok(legacy) = std::env::var("ORKESTR_HOME") {
        let legacy = PathBuf::from(legacy).canonicalize()?;
        if home.starts_with(&legacy) || legacy.starts_with(&home) {
            return Err("v2 home overlaps legacy home".into());
        }
    }
    let config = bind_config::BindConfig::parse(
        std::env::var("ORKESTR_V2_BIND").ok().as_deref(),
        std::env::var("ORKESTR_V2_CONTAINER_BIND").ok().as_deref(),
        std::env::var("ORKESTR_V2_ORIGIN").ok().as_deref(),
    )?;
    let bind = config.bind;
    let token = std::env::var("ORKESTR_V2_BOOTSTRAP_TOKEN")
        .map_err(|_| "ORKESTR_V2_BOOTSTRAP_TOKEN is required")?;
    let execution_config = std::env::var_os("ORKESTR_V2_EXECUTION_CONFIG");
    let execution_set = std::env::var_os("ORKESTR_V2_EXECUTION_SET");
    let beta = std::env::var_os("ORKESTR_V2_BETA_CONFIG");
    let timer_config = std::env::var_os("ORKESTR_V2_TIMER_CONFIG").map(PathBuf::from);
    let pilot = match (&timer_config, &beta, &execution_config, &execution_set) {
        (Some(file), Some(_), None, None)
        | (Some(file), None, Some(_), None)
        | (Some(file), None, None, Some(_)) => {
            orkestr_v2_server::timer_bootstrap::TimerSupervisorBootstrap::goal_completion_pilot(
                &home, file,
            )?
        }
        _ => None,
    };
    let database = home.join("core.sqlite3");
    let store = match StoreOperation::Startup.scope(Store::open(&database)).await {
        Ok(store) => store,
        Err(error) => {
            eprintln!("orkestr-v2-server store_startup_failed outcome={error:?}");
            // Name the one refusal an owner can act on: data from a newer version.
            if let Some((recorded, known)) = StoreOperation::Startup
                .scope(Store::newer_schema(&database))
                .await
            {
                eprintln!("{}", newer_schema_message(recorded, known));
            }
            return Err("store startup failed".into());
        }
    }
    .with_deep_burst_quiet_ms(deep_burst_quiet_ms(
        std::env::var(DEEP_BURST_QUIET_ENV).ok().as_deref(),
    ))
    .with_steer_waiting(steer_waiting(
        std::env::var(STEER_WAITING_ENV).ok().as_deref(),
    ))
    .with_agent_timer_daily_caps(agent_timer_daily_caps(
        std::env::var(AGENT_TIMER_DAILY_ENV).ok().as_deref(),
        std::env::var(AGENT_TIMER_OWNER_ONLY_DAILY_ENV)
            .ok()
            .as_deref(),
    ))
    .with_coordinator_config(Some(coordinator_config_path()));
    let store = match pilot {
        Some(conversation) => store.with_goal_completion_pilot(conversation),
        None => store,
    };
    // Import operator-supplied V1 browser recipients and seal plaintext residue.
    orkestr_v2_server::attachment_keys_http::startup(&store, &home).await;
    let origin = config.origin;
    let mut state = AppState::new(store.clone(), token, origin)?;
    match std::env::var("ORKESTR_V2_PASSWORD_ROTATION_READY").as_deref() {
        Ok("1") => state = state.with_password_rotation_ready(),
        Ok("0") | Err(_) => {}
        Ok(_) => return Err("ORKESTR_V2_PASSWORD_ROTATION_READY must be 0 or 1".into()),
    }
    // Web Push for remembered devices: off unless ORKESTR_PUSH=on until the
    // sender is qualified. The key is created on first use.
    if let Some(push) = orkestr_v2_server::push_http::Push::from_env(&home)? {
        // Subscriptions of expired devices, or made under a key this home no
        // longer has, are removed before anything is sent.
        orkestr_v2_server::push_http::startup(&store, &home).await?;
        state = state.with_push(push);
    }
    // "Needs you" pushes for pending approvals; only when push is on.
    state.start_push_notifier(&home)?;
    // Operator deploy drain: `<home>/deploy-drain.request` pauses admission.
    let deploy_drain = state.deploy_drain();
    deploy_drain.bind(&home);
    deploy_drain.start();
    if let Some(path) = &beta {
        // Timers may run beside beta windows: occurrences queue their Deep turn
        // through the same durable window queue as owner input.
        if execution_config.is_some() || execution_set.is_some() {
            return Err(
                "beta configuration cannot be combined with execution configuration".into(),
            );
        }
        state = state.with_beta_config_file(&PathBuf::from(path), &home)?;
    }
    let store = state.store.clone();
    if let Some(path) =
        std::env::var_os(orkestr_v2_server::owned_execution::PARALLEL_DEEP_QUOTA_FILE_ENV)
    {
        // The Codex quota projection read by the parallel Deep gate; absent,
        // the gate stays closed and no parallel turn starts.
        orkestr_v2_server::owned_execution::set_parallel_deep_quota_file(PathBuf::from(path));
    }
    if let Some(path) = std::env::var_os(orkestr_v2_server::live_map::LIVE_MAP_ENV) {
        // Opt-in: absent means the live map endpoint reports "not configured".
        state = state.with_live_map_file(&PathBuf::from(path))?;
    }
    let attachment_export = orkestr_v2_server::message_attachments::export_dir_from_env(&home);
    // A Core-owned WhatsApp route carries output only with its own egress
    // credential, configured like the timer credential and never shared with it.
    #[cfg(unix)]
    let whatsapp_egress = orkestr_v2_server::whatsapp_route::EgressOptions {
        credential: std::env::var_os(orkestr_v2_server::whatsapp_egress::runtime::CONFIG_ENV).map(
            |path| orkestr_v2_server::whatsapp_egress::runtime::EgressCredential::Config {
                home: home.clone(),
                path: PathBuf::from(path),
                timer_config: timer_config.clone(),
            },
        ),
        export_root: attachment_export.dir.clone(),
        home: home.clone(),
        // Set to the finished server state when the route starts.
        app: None,
    };
    let recovered =
        orkestr_v2_server::encrypted_upload_ingest::recover_export_temporaries(&attachment_export)?;
    if recovered.removed > 0 {
        eprintln!(
            "attachment recovery: removed {} abandoned private temporary files",
            recovered.removed
        );
    }
    state = state.with_attachment_export(attachment_export);
    if let Some(path) = std::env::var_os("ORKESTR_V2_ATTACHMENT_INGEST_IDENTITY_FILE") {
        state = state.with_attachment_ingest_file(&PathBuf::from(path))?;
    } else {
        state = state.with_attachment_ingest_home(&home)?;
    }
    if let Ok(sources) = std::env::var(orkestr_v2_server::provider_quota_http::SOURCES_ENV) {
        state = state.with_provider_quota_sources(&sources)?;
        if let Some((owner, account)) = state.codex_quota_identity() {
            orkestr_v2_server::owned_execution::set_parallel_deep_quota_identity(owner, account);
        }
    }
    if let Some(path) = std::env::var_os("ORKESTR_V2_DESKTOP_BROKER_CONFIG") {
        state = state.with_saved_v1_threads(&PathBuf::from(path));
    }
    if let Some(path) = std::env::var_os(orkestr_v2_server::whatsapp_chats::CONFIG_ENV) {
        state = state.with_whatsapp_chats_file(&PathBuf::from(path))?;
    }
    // Shared by the Core WhatsApp route and the new-chat routes.
    let whatsapp_leaf = orkestr_v2_server::whatsapp_leaf_link::LeafHandle::default();
    #[cfg(unix)]
    if std::env::var_os(orkestr_v2_server::whatsapp_route::ROUTE_ENV).is_some() {
        state = state.with_whatsapp_leaf(whatsapp_leaf.clone());
    }
    // Deep turns without chat rules (web-created conversations) learn the
    // reply attachment command and never link host paths (ORK-794).
    if let Some(mut rules) = state.deep_house_rules() {
        let index = store.file_index_path();
        rules.file_index = index.and_then(|path| path.to_str().map(str::to_owned));
        orkestr_runtime::execution::house_rules::set(rules);
    }
    if let Some(path) = std::env::var_os(orkestr_v2_server::restricted_http::CONFIG_ENV) {
        state = state.with_restricted_config_file(&PathBuf::from(path))?;
    }
    // Optional: a missing or refused file only turns stored-login reads off.
    state = state.with_vault_stored_login(&home);
    if let Some(reason) = state.vault_stored_login_rejection() {
        eprintln!(
            "vault: stored-login configuration refused ({reason}); stored-login reads are off"
        );
    }
    // Optional: without a file the credentials page manages the built-in vault.
    state = state.with_credentials_backend(&home);
    match state.credentials_backend_rejection() {
        Some(reason) => eprintln!(
            "credentials: configuration refused ({reason}); the credentials page reports it"
        ),
        None => eprintln!("credentials: store {}", state.credentials_backend()),
    }
    // Optional: Google connect (start, callback and vault grant); off without
    // its file. Grants go to the credentials store selected above.
    state = state.with_google_connect(&home);
    eprintln!("google connect: {}", state.google_connect_status());
    // Optional: the MCP OAuth authorization server; off without its file.
    state = state.with_mcp_oauth(&home);
    state.remove_mcp_end_dates().await;
    // Late voice answers, and pushes about them if Apple's key is here.
    eprintln!("voice push: {}", state.start_voice_push(&home));
    eprintln!("mcp oauth: {}", state.mcp_oauth_status());
    // Optional: the host's sites catalog (ORK-834), read per request; a
    // missing file lists no sites.
    state = state.with_sites_catalog(&home);
    // Optional: the host's desk service (desks, their ports, start and stop).
    if let Some(socket) = std::env::var_os("ORKESTR_DESKS_SOCKET")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        state = state.with_desktop_host(socket);
    }
    // Optional: the host's list of the owner's tools and apps (the Apps
    // page), read per request; a missing file lists none.
    state = state.with_app_links(&home);
    // Optional: which chat gets the weekly goals overview, and when.
    state = state.with_weekly_overview(&home);
    // Optional: the Files panel's folder view reads through the workspace
    // reader socket; without one the panel says this host cannot show it.
    state = state.with_workspace_reader_from_env();
    state.reconcile_capability_invocations().await;
    let registry_state = state.clone();
    let registry_sweep = tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            registry_state.reconcile_capability_invocations().await;
        }
    });
    let listener = tokio::net::TcpListener::bind(bind).await?;
    let catalog = match std::env::var_os("ORKESTR_V2_GOOGLE_CATALOG") {
        Some(path) => {
            orkestr_v2_server::google_registry_metadata::catalog_config::load_private_catalog(
                &PathBuf::from(path),
            )?
        }
        None => orkestr_v2_server::google_registry_metadata::RegistryCatalog::empty(),
    };
    let execution = match (execution_config, execution_set) {
        (None, None) => None,
        (Some(file), None) => {
            let execution =
                ConfiguredExecution::load(&store, &home, bind, &PathBuf::from(file)).await?;
            Some(ConfiguredExecutions::single(execution))
        }
        (None, Some(file)) => {
            Some(ConfiguredExecutions::load_set(&store, &home, bind, &PathBuf::from(file)).await?)
        }
        (Some(_), Some(_)) => return Err("select one execution configuration mode".into()),
    };
    if let Some(execution) = &execution {
        state = execution.install_control(state)?;
    }
    let timer_supervisor = match timer_config {
        Some(file) => {
            let bootstrap = orkestr_v2_server::timer_bootstrap::TimerSupervisorBootstrap::new(
                store.clone(),
                home.clone(),
                file,
            );
            let supervisor = bootstrap.acquire().await?;
            if supervisor.is_none() {
                eprintln!("timer supervisor lease busy at startup; timers disarmed");
            }
            Some((supervisor, bootstrap))
        }
        None => None,
    };
    eprintln!(
        "orkestr-v2-server schema=1 home={} bind={} execution={} connections=none",
        home.display(),
        listener.local_addr()?,
        if execution.is_some() {
            "isolated-acceptance"
        } else {
            "disabled"
        }
    );
    let beta_state = state.clone();
    let timer_state = state.clone();
    let restricted_state = state.clone();
    #[cfg(target_os = "linux")]
    let discovery = {
        let enabled = std::env::var("ORKESTR_V2_CAPABILITY_GATEWAY_ENABLED").as_deref() == Ok("1");
        match orkestr_v2_server::serve_gateway_discovery(state.clone(), &home, enabled).await {
            Ok(discovery) => discovery,
            Err(error) => {
                eprintln!(
                    "capability registry: discovery socket unavailable ({})",
                    error.kind()
                );
                None
            }
        }
    };
    // Optional host selector for the Core WhatsApp route; a refusal never stops startup.
    #[cfg(unix)]
    let whatsapp_route = orkestr_v2_server::whatsapp_route::WhatsAppRoute::from_env_with(
        store.clone(),
        whatsapp_leaf,
        orkestr_v2_server::whatsapp_route::EgressOptions {
            // The egress producer applies Core decisions through the same
            // window controller and release records as the HTTP routes.
            app: Some(state.clone()),
            ..whatsapp_egress
        },
    )
    .await;
    let mut app = router_with_google_catalog(state, catalog);
    if let Some(dist) = std::env::var_os("ORKESTR_V2_UI_DIST") {
        app = orkestr_v2_server::with_static_ui(app, &PathBuf::from(dist))?;
    }
    // Host CPU, memory, disk, network and service samples for the metrics panel.
    let host_metrics = orkestr_v2_server::host_metrics::start(&home, deploy_drain.clone());
    // Request ids, per-request logs and metrics for the API and the UI assets.
    let app = orkestr_v2_server::observability::layer(app);
    if let Ok(bind) =
        std::env::var(orkestr_v2_server::observability::metrics_http::METRICS_BIND_ENV)
    {
        // Observability never blocks serving: a bad or busy port is logged.
        match orkestr_v2_server::observability::metrics_http::parse_bind(&bind) {
            Ok(address) => {
                match orkestr_v2_server::observability::metrics_http::spawn(address).await {
                    Ok(bound) => eprintln!("orkestr-v2-server metrics=http://{bound}/metrics"),
                    Err(error) => eprintln!(
                        "orkestr-v2-server metrics=unavailable bind_error={}",
                        error.kind()
                    ),
                }
            }
            Err(reason) => eprintln!("orkestr-v2-server metrics=unavailable reason={reason:?}"),
        }
    }
    let execution = execution.map(ConfiguredExecutions::start);
    let restricted = restricted_state.start_restricted();
    // Task Ledger (ORK-888): binds the owner's own replies to ledger requests.
    let ledger_binding = orkestr_v2_server::ledger_binding_task::start(store.clone());
    let file_index = tokio::spawn(store.clone().keep_file_index());
    // ORK-902: release the queue holds of the update's cut, before this
    // process serves anything, so the dispatcher finds their intents queued
    // (or parked for the cut turn's resume).
    let started_ms = orkestr_v2_server::ledger_observer::now_ms();
    let cut_releases = timer_state.start_cut_release(started_ms).await;
    // Task Ledger: follows queued continuations to their runs (ORK-886), and
    // wakes the window dispatcher when it puts a stranded answer back in line.
    let ledger_observer = orkestr_v2_server::ledger_observer::start_waking(
        store.clone(),
        timer_state.ledger_dispatch_wake(),
        Some(cut_releases),
    );
    let mut timers = timer_supervisor
        .map(|(supervisor, bootstrap)| timer_state.start_timers(supervisor, bootstrap));
    #[cfg(target_os = "linux")]
    let postfix = orkestr_v2_server::postfix::PostfixService::from_env(store.clone());
    let (shutdown, mut requested) = tokio::sync::watch::channel(false);
    let mut serving = tokio::spawn(async move {
        // Peer addresses key the authentication limits per source.
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let _ = requested.changed().await;
        })
        .await
    });
    let completed = tokio::select! {
        result = &mut serving => Some(result),
        _ = shutdown_signal::requested() => None,
        _ = async { match &mut timers { Some(timers) => timers.stopped().await, None => std::future::pending::<()>().await } } => None,
    };
    // An open SSE connection must not delay the owned execution fence/cleanup.
    // Stop accepting HTTP and stop the supervisor before waiting for HTTP drain.
    let _ = shutdown.send(true);
    #[cfg(target_os = "linux")]
    if let Some(postfix) = postfix {
        postfix.shutdown().await;
    }
    #[cfg(unix)]
    if let Some(route) = whatsapp_route {
        route.shutdown().await;
    }
    registry_sweep.abort();
    file_index.abort();
    #[cfg(target_os = "linux")]
    if let Some(discovery) = discovery {
        discovery.abort();
    }
    if let Some(timers) = &timers {
        timers.request_shutdown();
    }
    // Open browser live channels say goodbye now; browsers reconnect to the
    // next process instead of holding this one's drain.
    beta_state.close_live_channels();
    // Kills a running `du` so the stop never waits for a disk scan.
    host_metrics.shutdown().await;
    ledger_binding.shutdown().await;
    if let Some(restricted) = restricted {
        restricted.shutdown().await;
    }
    ledger_observer.shutdown().await;
    let beta_cleanup = beta_state.shutdown_beta_window().await;
    let timer_cleanup = match timers {
        Some(timers) => timers.shutdown().await,
        None => Ok(()),
    };
    let tracker_cleanup = timer_state.shutdown_tracker_reads().await;
    let cleanup = match execution {
        Some(execution) => execution.shutdown().await,
        None => Ok(()),
    };
    if let Some(result) = completed {
        result??;
    } else {
        match tokio::time::timeout(std::time::Duration::from_secs(2), &mut serving).await {
            Ok(result) => result??,
            Err(_) => {
                serving.abort();
                let _ = serving.await;
            }
        }
    }
    beta_cleanup?;
    timer_cleanup?;
    tracker_cleanup?;
    cleanup?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        agent_timer_daily_caps, coordinator_config_path, deep_burst_quiet_ms, read_v1_mcp_import,
        steer_waiting, PathBuf, Store, V1_MCP_IMPORT_MAX_BYTES,
    };
    use std::{fmt::Write, io::Read};

    #[tokio::test]
    async fn v1_mcp_import_accepts_a_maximum_journal_window() {
        let current = 9_007_199_254_740_991_i64;
        let after = current - 10_000;
        let mut input = format!(
            "{{\"oauth\":{{}},\"grants\":[],\"v1_owner\":\"fixture\",\"resource\":\"https://example.test/mcp\",\"journal\":{{\"epoch\":\"{}\",\"after\":{after},\"current\":{current},\"changes\":[",
            "a".repeat(64)
        );
        let thread = r"\u0061".repeat(128);
        let message = r"\u003a".repeat(160);
        let agent = r"\u0062".repeat(100);
        for cursor in after + 1..=current {
            write!(
                input,
                "{{\"cursor\":{cursor},\"threadId\":\"{thread}\",\"messageId\":\"{message}\",\"type\":\"message.deleted\",\"originAgentId\":\"{agent}\"}},"
            )
            .unwrap();
        }
        input.pop();
        input.push_str("]}}");
        assert!(input.len() > 24_290_000);
        let input = read_v1_mcp_import(input.as_bytes()).unwrap();

        let home = std::env::temp_dir().join(format!("v1-mcp-import-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&home).unwrap();
        let database = home.join("core.sqlite3");
        let store = Store::open(&database).await.unwrap();
        store
            .setup("synthetic-owner", "fixture-hash")
            .await
            .unwrap();
        store.close().await;
        let report = orkestr_v2_server::import_v1_mcp_oauth(&database, &input).await;
        std::fs::remove_dir_all(home).unwrap();
        assert!(report.unwrap().ends_with("journal_changes=10000"));
    }

    #[test]
    fn v1_mcp_import_rejects_input_past_the_cap() {
        let input = std::io::repeat(b' ').take(V1_MCP_IMPORT_MAX_BYTES + 1);
        assert_eq!(
            read_v1_mcp_import(input).unwrap_err().to_string(),
            "mcp_oauth_import_input_too_large"
        );
    }

    #[test]
    fn coordinator_config_file_override() {
        const EXPECTED: &str = "ORKESTR_TEST_EXPECTED_COORDINATOR_CONFIG";
        const OVERRIDE: &str = "ORKESTR_V2_COORDINATOR_CONFIG_FILE";
        if let Some(expected) = std::env::var_os(EXPECTED) {
            assert_eq!(coordinator_config_path(), PathBuf::from(expected));
            return;
        }

        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child.args(["--exact", "tests::coordinator_config_file_override"]);
        assert!(child
            .env_remove(OVERRIDE)
            .env(
                EXPECTED,
                "/var/lib/orkestr-coordinator/pin/coordinator-pin.json"
            )
            .status()
            .unwrap()
            .success());
        let custom = "/example/operator/coordinator-config.json";
        assert!(child
            .env(OVERRIDE, custom)
            .env(EXPECTED, custom)
            .status()
            .unwrap()
            .success());
    }

    #[test]
    fn agent_timer_daily_caps_from_env() {
        let caps = agent_timer_daily_caps(None, None);
        assert_eq!((caps.default, caps.owner_only), (Some(24), Some(200)));
        let caps = agent_timer_daily_caps(Some("48"), Some("off"));
        assert_eq!((caps.default, caps.owner_only), (Some(48), None));
        let caps = agent_timer_daily_caps(Some("0"), Some("lots"));
        assert_eq!((caps.default, caps.owner_only), (Some(24), Some(200)));
    }

    #[test]
    fn a_message_joins_the_running_turn_only_where_it_is_switched_on() {
        use orkestr_v2_store_sqlite::SteerWaiting;
        for off in [None, Some(""), Some("off"), Some("yes"), Some("all,x")] {
            assert_eq!(steer_waiting(off), SteerWaiting::Off, "{off:?}");
        }
        assert_eq!(steer_waiting(Some(" all ")), SteerWaiting::All);
        let id = "6d1e0000-0000-4000-8000-000000000001";
        let SteerWaiting::Only(chats) = steer_waiting(Some(&format!("{id}, {id}"))) else {
            panic!("one conversation")
        };
        assert_eq!(
            chats.iter().map(|c| c.to_string()).collect::<Vec<_>>(),
            [id]
        );
    }

    #[test]
    fn the_deep_burst_window_defaults_to_two_and_a_half_seconds_and_is_bounded() {
        assert_eq!(deep_burst_quiet_ms(None), 2_500);
        assert_eq!(
            deep_burst_quiet_ms(Some("0")),
            0,
            "0 turns burst waiting off"
        );
        assert_eq!(deep_burst_quiet_ms(Some(" 4000 ")), 4_000);
        for bad in ["-1", "10001", "2.5", "soon", ""] {
            assert_eq!(deep_burst_quiet_ms(Some(bad)), 2_500, "{bad}");
        }
    }
}

/// Startup refusal for a database written by a newer Orkestr version.
fn newer_schema_message(recorded: usize, known: usize) -> String {
    format!(
        "store startup failed: this database was written by a newer Orkestr version \
         ({recorded} schema migrations; this version knows {known}). Start the newer version \
         again, or restore the backup of the state and credentials volumes taken before \
         upgrading. An older version cannot open upgraded data."
    )
}

#[cfg(test)]
mod newer_schema_message_tests {
    #[test]
    fn names_both_counts_and_the_restore_step() {
        let message = super::newer_schema_message(105, 84);
        assert!(message.starts_with("store startup failed: "));
        assert!(message.contains("(105 schema migrations; this version knows 84)"));
        assert!(message.contains("restore the backup"));
    }
}
