//! Host selector for the Core WhatsApp route, applied once at startup.
//!
//! `ORKESTR_V2_WHATSAPP_ROUTE` names a private JSON file. Core enrolls the
//! manifest it references, moves the account to the configured owner and
//! starts the leaf listener only while Core owns the account. Without the
//! variable nothing changes. A refusal never stops the server: it logs one
//! `ALERT whatsapp_route_refused` line and leaves the account where it was.
use crate::whatsapp::listener::{ListenerConfig, WhatsAppListener};
use orkestr_v2_application::StoreError;
use orkestr_v2_store_sqlite::whatsapp_switch::{RouteManifest, RouteOwner, SwitchOutcome};
use orkestr_v2_store_sqlite::Store;
use serde::Deserialize;
use std::path::{Path, PathBuf};

#[cfg(test)]
mod tests;

pub const ROUTE_ENV: &str = "ORKESTR_V2_WHATSAPP_ROUTE";
pub const ROUTE_FORMAT: &str = "orkestr-whatsapp-route-v1";
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteConfig {
    pub format: String,
    pub mode: RouteOwner,
    pub manifest: PathBuf,
    pub listener: ListenerConfig,
}

/// The startup result as logged.
#[derive(Debug, PartialEq, Eq)]
pub struct Applied {
    pub owner: RouteOwner,
    pub manifest_sha256: String,
    pub bindings: usize,
    pub created: usize,
    pub unchanged: usize,
    pub drained: usize,
    pub listening: bool,
}

pub struct WhatsAppRoute {
    listener: Option<WhatsAppListener>,
}

impl WhatsAppRoute {
    pub async fn from_env(store: Store) -> Option<Self> {
        let path = std::env::var_os(ROUTE_ENV)?;
        Some(Self::start(store, Path::new(&path)).await)
    }

    pub async fn start(store: Store, path: &Path) -> Self {
        match apply(&store, path).await {
            Ok((applied, listener)) => {
                eprintln!(
                    "whatsapp_route owner={} bindings={} created={} unchanged={} drained={} manifest={} listener={}",
                    applied.owner.as_str(),
                    applied.bindings,
                    applied.created,
                    applied.unchanged,
                    applied.drained,
                    &applied.manifest_sha256[..12],
                    if applied.listening { "on" } else { "off" },
                );
                Self { listener }
            }
            Err(reason) => {
                eprintln!("ALERT whatsapp_route_refused reason={reason}");
                Self { listener: None }
            }
        }
    }

    pub fn listening(&self) -> bool {
        self.listener.is_some()
    }

    pub async fn shutdown(self) {
        if let Some(listener) = self.listener {
            listener.shutdown().await;
        }
    }
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    let meta = std::fs::metadata(path).ok()?;
    if !path.is_absolute() || !meta.is_file() || meta.len() > MAX_FILE_BYTES {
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

/// Enroll, retire a stale peer, bind the listener for Core, then move the
/// owner. The listener binds before the move so a bad certificate refuses the
/// switch instead of leaving Core in charge with no transport.
pub async fn apply(
    store: &Store,
    path: &Path,
) -> Result<(Applied, Option<WhatsAppListener>), &'static str> {
    let config: RouteConfig = read_json(path).ok_or("config_invalid")?;
    if config.format != ROUTE_FORMAT || !config.manifest.is_absolute() || !config.listener.valid() {
        return Err("config_invalid");
    }
    let manifest: RouteManifest = read_json(&config.manifest).ok_or("manifest_invalid")?;
    let receipt = store
        .enroll_whatsapp_route(&manifest)
        .await
        .map_err(store_reason)?;
    let account = manifest.account_id.as_str();
    store
        .retire_stale_whatsapp_sender(account)
        .await
        .map_err(|_| "peer_connected")?;
    let listener = match config.mode {
        RouteOwner::Core => Some(
            WhatsAppListener::bind(&config.listener, store.clone())
                .await
                .map_err(|_| "listener_failed")?,
        ),
        RouteOwner::Legacy => None,
    };
    let from = match config.mode {
        RouteOwner::Core => RouteOwner::Legacy,
        RouteOwner::Legacy => RouteOwner::Core,
    };
    let refused = match store
        .switch_whatsapp_route(account, from, config.mode)
        .await
    {
        Ok(SwitchOutcome::Switched { .. } | SwitchOutcome::Unchanged { .. }) => None,
        Ok(SwitchOutcome::Refused { reason }) => Some(reason),
        Err(StoreError::Conflict) => Some("concurrent_switch"),
        Err(_) => Some("store_unavailable"),
    };
    if let Some(reason) = refused {
        if let Some(listener) = listener {
            listener.shutdown().await;
        }
        return Err(reason);
    }
    let mut drained = 0;
    if config.mode == RouteOwner::Core {
        // Inputs held while Legacy owned the account are admitted in sequence.
        for (owner, binding) in store
            .whatsapp_route_bindings(account)
            .await
            .map_err(|_| "store_unavailable")?
        {
            drained += store
                .drain_whatsapp_ingress(&owner, &binding)
                .await
                .map(|settled| settled.len())
                .unwrap_or(0);
        }
    }
    let applied = Applied {
        owner: config.mode,
        manifest_sha256: receipt.manifest_sha256,
        bindings: receipt.bindings,
        created: receipt.created,
        unchanged: receipt.unchanged,
        drained,
        listening: listener.is_some(),
    };
    Ok((applied, listener))
}
