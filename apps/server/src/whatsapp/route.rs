//! Apply the host's WhatsApp ownership selector at Core startup.
//!
//! A Core cut enrolls the manifest and binds the leaf listener before moving
//! ownership; the move opens the route file's `handover` export cut in the
//! same transaction. A reversal moves every Core-owned route before reading
//! the manifest and seals the cut's inventory with the route file's
//! `handback`; a refused seal leaves the reversal in place and every later
//! adapter start retries it. The selector is active only when its environment
//! variable is set.
//! The `LeafHandle` shares the manifest's account and the listener's leaf
//! sessions with the HTTP routes. Only a Core owner starts the account's
//! egress runtime, and only with a configured egress credential.
use crate::whatsapp::egress::runtime::{EgressCredential, EgressRuntime, EgressShared};
use crate::whatsapp::leaf_link::LeafHandle;
use crate::whatsapp::listener::{ListenerConfig, WhatsAppListener};
use orkestr_v2_application::{Result as StoreResult, StoreError};
use orkestr_v2_store_sqlite::whatsapp_egress::SealStatus;
use orkestr_v2_store_sqlite::whatsapp_switch::{
    EnrollReceipt, Handback, Handover, PolicyEnrollment, ReversalOutcome, RouteManifest,
    RouteOwner, SwitchOutcome,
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
    mode: RouteOwner,
    manifest: Option<Value>,
    listener: Option<Value>,
    /// The cut's handover, required with `mode=core`.
    handover: Option<Value>,
    /// The rollback's handback, read with `mode=legacy`.
    handback: Option<Value>,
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
    pub owner: RouteOwner,
    pub enrollment: Option<EnrollReceipt>,
    pub drained: usize,
    pub cancelled_sends: u64,
    pub unsettled_ingress: i64,
    pub listening: bool,
    /// The reversal seal of the manifest's account, when it has an export cut.
    pub seal: Option<SealStatus>,
}

/// What a Core owner needs to carry the account's output.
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
            Ok((applied, listener, egress)) => {
                let (bindings, created, unchanged, manifest) =
                    applied
                        .enrollment
                        .as_ref()
                        .map_or((0, 0, 0, "none"), |receipt| {
                            (
                                receipt.bindings,
                                receipt.created,
                                receipt.unchanged,
                                &receipt.manifest_sha256[..12],
                            )
                        });
                eprintln!(
                    "whatsapp_route owner={} bindings={bindings} created={created} unchanged={unchanged} drained={} manifest={manifest} listener={} cancelled_sends={} unsettled_ingress={}",
                    applied.owner.as_str(),
                    applied.drained,
                    if applied.listening { "on" } else { "off" },
                    applied.cancelled_sends,
                    applied.unsettled_ingress,
                );
                let egress = match (egress, applied.owner) {
                    (Some(shared), RouteOwner::Core) => match options.credential {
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
                    },
                    _ => None,
                };
                Self { listener, egress }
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
    if !store
        .check_whatsapp_route_rules(manifest)
        .await
        .map_err(store_reason)?
    {
        return Err("instructions_unreadable");
    }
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
) -> Result<(Applied, Option<WhatsAppListener>), &'static str> {
    apply_with(store, path, &LeafHandle::default()).await
}

/// `apply`, naming the manifest's account in `leaf` and registering the
/// listener's granted sessions there.
pub async fn apply_with(
    store: &Store,
    path: &Path,
    leaf: &LeafHandle,
) -> Result<(Applied, Option<WhatsAppListener>), &'static str> {
    apply_with_egress(store, path, leaf, &EgressOptions::default())
        .await
        .map(|(applied, listener, _)| (applied, listener))
}

type Started = (
    Applied,
    Option<WhatsAppListener>,
    Option<crate::whatsapp::egress::runtime::EgressHandle>,
);

/// `apply_with`, also returning the egress state a Core owner shares with
/// the listener's leaf connections.
pub async fn apply_with_egress(
    store: &Store,
    path: &Path,
    leaf: &LeafHandle,
    options: &EgressOptions,
) -> Result<Started, &'static str> {
    let mut config: RouteConfig = read_json(path).ok_or("config_invalid")?;
    if config.mode == RouteOwner::Core {
        return apply_core(store, config, leaf, options).await;
    }

    leaf.set_egress(None);
    if let Err(error) = crate::whatsapp::egress::runtime::since::clear(&options.home) {
        eprintln!(
            "ALERT whatsapp_egress_host_result_start_kept reason={:?}",
            error.kind()
        );
    }
    let handback = match config.handback.take() {
        None => None,
        Some(value) => match serde_json::from_value::<Handback>(value) {
            Ok(handback) if handback.valid() => Some(handback),
            _ => {
                eprintln!("ALERT whatsapp_route_handback_invalid");
                None
            }
        },
    };
    let (cancelled_sends, unsettled_ingress, seals) =
        match retry_store(|| store.switch_all_whatsapp_routes_to_legacy(handback.as_ref()))
            .await
            .map_err(switch_error)?
        {
            ReversalOutcome::Reversed {
                cancelled_sends,
                unsettled_ingress,
                seals,
            } => (cancelled_sends, unsettled_ingress, seals),
            ReversalOutcome::Refused { reason } => return Err(reason),
        };
    let manifest = config.manifest_path().and_then(read_json::<RouteManifest>);
    let enrollment = match &manifest {
        Some(manifest) => {
            leaf.set_account(&manifest.account_id);
            enroll(store, manifest).await
        }
        None => Err("manifest_invalid"),
    };
    let enrollment = match enrollment {
        Ok(receipt) => Some(receipt),
        Err(reason) => {
            eprintln!("ALERT whatsapp_route_refused reason={reason}");
            None
        }
    };
    let seal = match manifest
        .as_ref()
        .map(|manifest| manifest.account_id.as_str())
    {
        Some(account) => match seals.into_iter().find(|(sealed, _)| sealed == account) {
            Some((_, status)) => Some(status),
            // A Legacy start after a refused seal retries it under the
            // unchanged fence.
            None => match retry_store(|| store.seal_whatsapp_reversal(account, handback.as_ref()))
                .await
            {
                Ok(SealStatus::NoCut) => None,
                Ok(status) => Some(status),
                Err(_) => {
                    eprintln!("ALERT whatsapp_reversal_seal_failed reason=store_unavailable");
                    None
                }
            },
        },
        None => None,
    };
    if let Some(status) = &seal {
        log_seal(status);
    }
    Ok((
        Applied {
            owner: RouteOwner::Legacy,
            enrollment,
            drained: 0,
            cancelled_sends,
            unsettled_ingress,
            listening: false,
            seal,
        },
        None,
        None,
    ))
}

/// `whatsapp_reversal_seal generation=… seal=sealed:<digest12>|refused:<reason>`;
/// a refusal also raises an alert and keeps Legacy stopped on the host.
fn log_seal(status: &SealStatus) {
    let generation = match status {
        SealStatus::Sealed { generation, .. } | SealStatus::Refused { generation, .. } => {
            *generation
        }
        SealStatus::NoCut => return,
    };
    eprintln!(
        "whatsapp_reversal_seal generation={generation} seal={}",
        status.label()
    );
    if let SealStatus::Refused { reason, .. } = status {
        eprintln!("ALERT whatsapp_reversal_seal_refused reason={reason}");
    }
}

async fn apply_core(
    store: &Store,
    mut config: RouteConfig,
    leaf: &LeafHandle,
    options: &EgressOptions,
) -> Result<Started, &'static str> {
    if config.format.as_ref().and_then(Value::as_str) != Some(ROUTE_FORMAT)
        || !config.extra.is_empty()
        || config.handback.is_some()
    {
        return Err("config_invalid");
    }
    let listener: ListenerConfig = config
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
    let canonical_owner = manifest.validate().map_err(store_reason)?;
    handover
        .validate(&manifest)
        .map_err(|_| "handover_invalid")?;
    // The readers use `OwnerId::to_string()`; an uppercase or simple-form
    // UUID in the manifest must find the same entry.
    orkestr_v2_store_sqlite::whatsapp_switch::register_default_egress_policy(
        &canonical_owner.to_string(),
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
    let owner = manifest.validate().map_err(store_reason)?;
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
    let counts = match switched {
        Ok((
            SwitchOutcome::Switched {
                cancelled_sends,
                unsettled_ingress,
                ..
            },
            policies,
        )) => {
            log_policies(&policies);
            Ok((cancelled_sends, unsettled_ingress))
        }
        Ok((SwitchOutcome::Unchanged { .. }, policies)) => {
            log_policies(&policies);
            Ok((0, 0))
        }
        Ok((SwitchOutcome::Refused { reason }, _)) => Err(reason),
        Err(error) => Err(switch_error(error)),
    };
    let (cancelled_sends, unsettled_ingress) = match counts {
        Ok(counts) => counts,
        Err(reason) => {
            listener.shutdown().await;
            return Err(reason);
        }
    };
    // The cut the switch opened must be the handover's, or the account has no
    // sealed-inventory basis and Core must not carry it.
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
            owner: RouteOwner::Core,
            enrollment: Some(enrollment),
            drained,
            cancelled_sends,
            unsettled_ingress,
            listening: true,
            seal: None,
        },
        Some(listener),
        Some(egress),
    ))
}

/// One line for the manifest's egress policies, and one alert per binding
/// whose policy is missing or differs from the stored one.
fn log_policies(policies: &PolicyEnrollment) {
    eprintln!(
        "whatsapp_egress policies created={} restarted={} kept={} owner_edited={} drifted={} overridden={} missing={}",
        policies.created,
        policies.restarted,
        policies.kept,
        policies.owner_edited,
        policies.drifted.len(),
        policies.overridden.len(),
        policies.missing.len()
    );
    for (reason, bindings) in [
        ("missing", &policies.missing),
        ("drifted", &policies.drifted),
        ("manifest_overridden", &policies.overridden),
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
