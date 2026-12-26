//! Core's WhatsApp route at startup, from the host's route file.
//!
//! Core enrolls the manifest and binds the leaf listener before it takes the
//! account; taking it opens the route file's `handover` export cut in the same
//! transaction, and a restart re-checks that cut. The file is read only when
//! its environment variable is set. Any other `mode` than `core` is refused:
//! WhatsApp then stays off and an alert says so.
//! The `LeafHandle` shares the manifest's account and the listener's leaf
//! sessions with the HTTP routes. The account's egress runtime starts only
//! with a configured egress credential.
use crate::whatsapp::egress::runtime::{EgressCredential, EgressRuntime, EgressShared};
use crate::whatsapp::leaf_link::LeafHandle;
use crate::whatsapp::listener::{ListenerConfig, WhatsAppListener};
use orkestr_v2_application::{Result as StoreResult, StoreError};
use orkestr_v2_contracts::OwnerId;
use orkestr_v2_store_sqlite::whatsapp_switch::{
    EnrollReceipt, Handover, PolicyEnrollment, RouteManifest, SwitchOutcome,
};
use orkestr_v2_store_sqlite::Store;
use serde::Deserialize;
use serde_json::{Map, Value};
use std::future::Future;
use std::path::Path;
use std::time::Duration;

#[cfg(test)]
mod tests;

pub const ROUTE_ENV: &str = "ORKESTR_V2_WHATSAPP_ROUTE";
pub const ROUTE_FORMAT: &str = "orkestr-whatsapp-route-v1";
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Deserialize)]
struct RouteConfig {
    format: Option<Value>,
    mode: Option<Value>,
    manifest: Option<Value>,
    listener: Option<Value>,
    handover: Option<Value>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

impl RouteConfig {
    fn manifest_path(&self) -> Option<&Path> {
        self.manifest.as_ref()?.as_str().map(Path::new)
    }
}

/// The startup result as logged.
#[derive(Debug, PartialEq, Eq)]
pub struct Applied {
    pub enrollment: EnrollReceipt,
    pub drained: usize,
    pub unsettled_ingress: i64,
}

/// What Core needs to carry the account's output.
#[derive(Clone, Default)]
pub struct EgressOptions {
    /// The egress machine credential; without it no egress runtime starts.
    pub credential: Option<EgressCredential>,
    /// Core's message attachment export directory, for reply files.
    pub export_root: std::path::PathBuf,
    /// Core's home directory, which keeps the start of task updates.
    pub home: std::path::PathBuf,
    /// The server state the egress producer applies Core decisions through
    /// (execution windows, release records, attachment export). Without it
    /// the producer uses the store alone.
    pub app: Option<crate::AppState>,
}

pub struct WhatsAppRoute {
    listener: Option<WhatsAppListener>,
    egress: Option<EgressRuntime>,
}

impl WhatsAppRoute {
    pub async fn from_env(store: Store, leaf: LeafHandle) -> Option<Self> {
        Self::from_env_with(store, leaf, EgressOptions::default()).await
    }

    pub async fn from_env_with(
        store: Store,
        leaf: LeafHandle,
        egress: EgressOptions,
    ) -> Option<Self> {
        let path = std::env::var_os(ROUTE_ENV)?;
        Some(Self::start_with_egress(store, Path::new(&path), leaf, egress).await)
    }

    pub async fn start(store: Store, path: &Path) -> Self {
        Self::start_with(store, path, LeafHandle::default()).await
    }

    pub async fn start_with(store: Store, path: &Path, leaf: LeafHandle) -> Self {
        Self::start_with_egress(store, path, leaf, EgressOptions::default()).await
    }

    pub async fn start_with_egress(
        store: Store,
        path: &Path,
        leaf: LeafHandle,
        options: EgressOptions,
    ) -> Self {
        match apply_with_egress(&store, path, &leaf, &options).await {
            Ok((applied, listener, shared)) => {
                let receipt = &applied.enrollment;
                eprintln!(
                    "whatsapp_route owner=core bindings={} created={} unchanged={} drained={} manifest={} listener=on unsettled_ingress={}",
                    receipt.bindings,
                    receipt.created,
                    receipt.unchanged,
                    applied.drained,
                    &receipt.manifest_sha256[..12],
                    applied.unsettled_ingress,
                );
                let egress = match options.credential {
                    Some(credential) => Some(EgressRuntime::start(
                        shared,
                        store.clone(),
                        leaf.links().clone(),
                        credential,
                        options.app,
                    )),
                    None => {
                        eprintln!("ALERT whatsapp_egress_off reason=credential_unconfigured");
                        None
                    }
                };
                Self {
                    listener: Some(listener),
                    egress,
                }
            }
            Err(reason) => {
                eprintln!("ALERT whatsapp_route_refused reason={reason}");
                Self {
                    listener: None,
                    egress: None,
                }
            }
        }
    }

    pub fn listening(&self) -> bool {
        self.listener.is_some()
    }

    /// The account's egress runtime, while Core owns the account.
    pub fn egress(&self) -> Option<&EgressRuntime> {
        self.egress.as_ref()
    }

    pub async fn shutdown(self) {
        if let Some(egress) = self.egress {
            egress.shutdown().await;
        }
        if let Some(listener) = self.listener {
            listener.shutdown().await;
        }
    }
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    if !path.is_absolute() {
        return None;
    }
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return None;
    }
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn store_reason(error: StoreError) -> &'static str {
    match error {
        StoreError::Invalid => "manifest_invalid",
        StoreError::Conflict | StoreError::NotFound => "manifest_conflict",
        _ => "store_unavailable",
    }
}

async fn retry_store<T, F: Future<Output = StoreResult<T>>>(
    mut operation: impl FnMut() -> F,
) -> StoreResult<T> {
    for seconds in [1, 2, 4] {
        match operation().await {
            Err(StoreError::Unavailable) => tokio::time::sleep(Duration::from_secs(seconds)).await,
            result => return result,
        }
    }
    operation().await
}

async fn enroll(store: &Store, manifest: &RouteManifest) -> Result<EnrollReceipt, &'static str> {
    manifest.validate().map_err(store_reason)?;
    let receipt = retry_store(|| store.enroll_whatsapp_route(manifest))
        .await
        .map_err(store_reason)?;
    for binding in &receipt.skipped {
        let short: String = binding.chars().take(8).collect();
        eprintln!("whatsapp_route skipped an archived chat without a link binding={short}");
    }
    Ok(receipt)
}

pub async fn apply(
    store: &Store,
    path: &Path,
) -> Result<(Applied, WhatsAppListener), &'static str> {
    apply_with(store, path, &LeafHandle::default()).await
}

/// `apply`, naming the manifest's account in `leaf` and registering the
/// listener's granted sessions there.
pub async fn apply_with(
    store: &Store,
    path: &Path,
    leaf: &LeafHandle,
) -> Result<(Applied, WhatsAppListener), &'static str> {
    apply_with_egress(store, path, leaf, &EgressOptions::default())
        .await
        .map(|(applied, listener, _)| (applied, listener))
}

type Started = (
    Applied,
    WhatsAppListener,
    crate::whatsapp::egress::runtime::EgressHandle,
);

/// The route file's validated parts.
struct Route {
    listener: ListenerConfig,
    manifest: RouteManifest,
    owner: OwnerId,
    handover: Handover,
}

fn read_route(path: &Path) -> Result<Route, &'static str> {
    let mut config: RouteConfig = read_json(path).ok_or("config_invalid")?;
    // Earlier releases wrote this field as null when there was no way back.
    config
        .extra
        .retain(|name, value| name != "handback" || !value.is_null());
    if config.format.as_ref().and_then(Value::as_str) != Some(ROUTE_FORMAT)
        || config.mode.as_ref().and_then(Value::as_str) != Some("core")
        || !config.extra.is_empty()
    {
        return Err("config_invalid");
    }
    let listener = config
        .listener
        .take()
        .and_then(|value| serde_json::from_value(value).ok())
        .filter(ListenerConfig::valid)
        .ok_or("config_invalid")?;
    let path = config
        .manifest_path()
        .filter(|path| path.is_absolute())
        .ok_or("config_invalid")?;
    let manifest: RouteManifest = read_json(path).ok_or("manifest_invalid")?;
    let handover: Handover = config
        .handover
        .take()
        .and_then(|value| serde_json::from_value(value).ok())
        .ok_or("handover_invalid")?;
    let owner = manifest.validate().map_err(store_reason)?;
    handover
        .validate(&manifest)
        .map_err(|_| "handover_invalid")?;
    Ok(Route {
        listener,
        manifest,
        owner,
        handover,
    })
}

/// Whether Core would start with this route file on this database, without
/// writing to either: `Ok` holds the number of bindings. It reads the TLS
/// files too, so it must run as Core's user.
pub async fn check(database: &Path, path: &Path) -> Result<usize, &'static str> {
    let route = read_route(path)?;
    let refusal = orkestr_v2_store_sqlite::whatsapp_switch::check_whatsapp_route(
        database,
        &route.manifest,
        &route.handover,
    )
    .await
    .map_err(|_| "store_unavailable")?;
    if let Some(reason) = refusal {
        return Err(reason);
    }
    route.listener.check().map_err(|_| "listener_failed")?;
    Ok(route.manifest.bindings.len())
}

/// `apply_with`, also returning the egress state Core shares with the
/// listener's leaf connections.
pub async fn apply_with_egress(
    store: &Store,
    path: &Path,
    leaf: &LeafHandle,
    options: &EgressOptions,
) -> Result<Started, &'static str> {
    let Route {
        listener,
        manifest,
        owner,
        handover,
    } = read_route(path)?;
    // The readers use `OwnerId::to_string()`; an uppercase or simple-form
    // UUID in the manifest must find the same entry.
    orkestr_v2_store_sqlite::whatsapp_switch::register_default_egress_policy(
        &owner.to_string(),
        &manifest.account_id,
        manifest.default_egress_policy.clone(),
    );
    let enrollment = enroll(store, &manifest).await?;
    store
        .configure_whatsapp_route_rules(&manifest)
        .map_err(store_reason)?;
    let account = manifest.account_id.as_str();
    leaf.set_account(account);
    retry_store(|| store.retire_stale_whatsapp_sender(account))
        .await
        .map_err(|error| match error {
            StoreError::Conflict => "peer_connected",
            _ => "store_unavailable",
        })?;
    // An archived chat has no route until the owner takes it back.
    let archived = store
        .archived_whatsapp_links(account)
        .await
        .map_err(|_| "store_unavailable")?;
    let bindings = manifest
        .bindings
        .iter()
        .filter(|binding| {
            !archived.contains(&binding.binding_id)
                && !enrollment.skipped.contains(&binding.binding_id)
        })
        .filter_map(|binding| {
            let conversation = binding.conversation_id.parse().ok()?;
            Some((
                binding.binding_id.clone(),
                orkestr_v2_contracts::ConversationId(conversation),
            ))
        })
        .collect();
    let fence = orkestr_v2_store_sqlite::whatsapp_egress_fence(
        &owner,
        account,
        &enrollment.manifest_sha256,
        handover.cut_generation,
    );
    let egress = EgressShared::new(
        account,
        fence,
        handover.cut_generation,
        options.export_root.clone(),
        options.home.clone(),
        bindings,
    );
    let listener = WhatsAppListener::bind_with_egress(
        &listener,
        store.clone(),
        leaf.links().clone(),
        Some(egress.clone()),
    )
    .await
    .map_err(|_| "listener_failed")?;
    let switched = retry_store(|| store.switch_whatsapp_route_with_cut(&manifest, &handover)).await;
    let unsettled = match switched {
        Ok((
            SwitchOutcome::Switched {
                unsettled_ingress, ..
            },
            policies,
        )) => {
            log_policies(&policies);
            Ok(unsettled_ingress)
        }
        Ok((SwitchOutcome::Unchanged, policies)) => {
            log_policies(&policies);
            Ok(0)
        }
        Ok((SwitchOutcome::Refused { reason }, _)) => Err(reason),
        Err(error) => Err(switch_error(error)),
    };
    let unsettled_ingress = match unsettled {
        Ok(count) => count,
        Err(reason) => {
            listener.shutdown().await;
            return Err(reason);
        }
    };
    // Core carries the account only under the handover's open cut.
    let opened = store.whatsapp_open_export_cut(account).await;
    if !matches!(&opened, Ok(Some(cut)) if cut.generation == handover.cut_generation) {
        listener.shutdown().await;
        return Err("cut_missing");
    }
    // The bound set is the open cut's members, not the manifest alone: chats
    // created after the cut belong to it.
    if let Ok(members) = store.whatsapp_export_cut_members(account).await {
        for (binding, conversation) in members {
            if archived.contains(&binding) {
                continue;
            }
            if let Ok(id) = conversation.parse() {
                let _ = egress
                    .add_binding(&binding, orkestr_v2_contracts::ConversationId(id))
                    .await;
            }
        }
    }
    leaf.set_egress(Some(egress.clone()));
    let drained = drain(store, account).await;
    Ok((
        Applied {
            enrollment,
            drained,
            unsettled_ingress,
        },
        listener,
        egress,
    ))
}

/// One line for the manifest's egress policies, and one alert per binding
/// whose policy is missing or differs from the stored one.
fn log_policies(policies: &PolicyEnrollment) {
    eprintln!(
        "whatsapp_egress policies created={} kept={} owner_edited={} drifted={} missing={}",
        policies.created,
        policies.kept,
        policies.owner_edited,
        policies.drifted.len(),
        policies.missing.len()
    );
    for (reason, bindings) in [
        ("missing", &policies.missing),
        ("drifted", &policies.drifted),
    ] {
        for binding in bindings {
            let short: String = binding.chars().take(8).collect();
            eprintln!("ALERT whatsapp_egress_policy_{reason} binding={short}");
        }
    }
}

fn switch_error(error: StoreError) -> &'static str {
    match error {
        StoreError::Conflict => "concurrent_switch",
        _ => "store_unavailable",
    }
}

async fn drain(store: &Store, account: &str) -> usize {
    let bindings = match retry_store(|| store.whatsapp_route_bindings(account)).await {
        Ok(bindings) => bindings,
        Err(_) => {
            eprintln!("ALERT whatsapp_route_drain_failed binding=unknown");
            return 0;
        }
    };
    let mut drained = 0;
    for (owner, binding) in bindings {
        match retry_store(|| store.drain_whatsapp_ingress(&owner, &binding)).await {
            Ok(settled) => drained += settled.len(),
            Err(_) => {
                let short: String = binding.chars().take(8).collect();
                eprintln!("ALERT whatsapp_route_drain_failed binding={short}");
            }
        }
    }
    drained
}
