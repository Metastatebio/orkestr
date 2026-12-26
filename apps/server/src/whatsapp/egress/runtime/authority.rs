//! The egress authority: a reserved supervisor context and the automatic
//! reply route of every manifest binding.
//!
//! The egress service has its own private machine credential, configured
//! like the timer credential and never shared with it. A live predecessor
//! lease is waited out. A lost lease drops the authority, so nothing is
//! dispatched until a fresh incarnation re-binds the routes.
//!
//! The same credential is lent to the execution window dispatcher, so a
//! WhatsApp input starts with nobody signed in. Lending does not wait for the
//! egress lease: opening a window sends nothing.

use super::renewal::{FileWatch, Renewal};
use super::{EgressHandle, EgressShared};
use crate::window_runtime::Controller;
use orkestr_v2_application::runtime::RuntimeStoreError;
use orkestr_v2_contracts::ConversationId;
use orkestr_v2_store_sqlite::{AutomaticReplyProducer, Store};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::watch;

/// Private egress configuration, delivered like the timer configuration.
pub const CONFIG_ENV: &str = "ORKESTR_V2_WHATSAPP_EGRESS_CONFIG";

/// The egress files are checked with the timer's reader; its messages name the
/// timer, so every file refusal is reported under the egress name instead.
const EGRESS_FILE: &str =
    "egress configuration and credential files must be canonical, private (0600), unaliased and owned by the data-home owner";

const HEARTBEAT: Duration = Duration::from_secs(20);
const RETRY: Duration = Duration::from_secs(5);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    schema_version: u32,
    machine_token_file: PathBuf,
}

/// Where the egress machine credential comes from.
#[derive(Clone)]
pub enum EgressCredential {
    /// `ORKESTR_V2_WHATSAPP_EGRESS_CONFIG`, checked like the timer files and
    /// refused when it names the timer's own credential.
    Config {
        home: PathBuf,
        path: PathBuf,
        timer_config: Option<PathBuf>,
    },
    /// A credential supplied by trusted composition.
    Token(String),
}

impl EgressCredential {
    pub(super) fn read(&self) -> Result<String, &'static str> {
        match self {
            Self::Token(token) => Ok(token.clone()),
            Self::Config {
                home,
                path,
                timer_config,
            } => {
                let config: Config = serde_json::from_slice(
                    &crate::timer_bootstrap::private_file(path, home, 4096)
                        .map_err(|_| EGRESS_FILE)?,
                )
                .map_err(|_| "invalid egress configuration")?;
                if config.schema_version != 1 {
                    return Err("unsupported egress configuration");
                }
                let bytes =
                    crate::timer_bootstrap::private_file(&config.machine_token_file, home, 128)
                        .map_err(|_| EGRESS_FILE)?;
                let token = String::from_utf8(bytes)
                    .map_err(|_| "invalid egress machine credential")?
                    .trim()
                    .to_owned();
                if let Some(timer) = timer_config {
                    let shared =
                        crate::timer_bootstrap::TimerSupervisorBootstrap::read_token(home, timer)
                            .is_ok_and(|timer| timer.trim() == token);
                    if shared {
                        return Err("egress credential must not be the timer credential");
                    }
                }
                Ok(token)
            }
        }
    }
}

/// The bound egress context and the route of each manifest binding.
pub struct EgressAuthority {
    store: Store,
    credential: String,
    producers: std::sync::RwLock<HashMap<String, Arc<AutomaticReplyProducer>>>,
}

impl EgressAuthority {
    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn credential(&self) -> &str {
        &self.credential
    }

    pub fn producer(&self, binding_id: &str) -> Option<Arc<AutomaticReplyProducer>> {
        self.producers.read().unwrap().get(binding_id).cloned()
    }

    /// Drop a binding's producer.
    pub(super) fn release(&self, binding_id: &str) {
        self.producers.write().unwrap().remove(binding_id);
    }

    pub fn route_count(&self) -> usize {
        self.producers.read().unwrap().len()
    }

    /// Bind every binding's route to `bound`, the authorized egress context,
    /// under the handover's fence. A binding whose route cannot be bound gets
    /// none.
    pub async fn bind(bound: Store, credential: String, shared: &EgressHandle) -> Self {
        let authority = Self {
            store: bound,
            credential,
            producers: std::sync::RwLock::new(HashMap::new()),
        };
        for (binding, conversation) in shared.bindings() {
            let _ = authority.bind_one(shared, &binding, &conversation).await;
        }
        authority
    }

    /// Bind and grant one binding's route and keep its producer.
    pub(super) async fn bind_one(
        &self,
        shared: &EgressShared,
        binding: &str,
        conversation: &ConversationId,
    ) -> Result<(), &'static str> {
        let (bound, credential) = (&self.store, &self.credential);
        let route = match bound
            .bind_whatsapp_egress_route(
                credential,
                conversation,
                binding,
                shared.account(),
                shared.fence(),
            )
            .await
        {
            Ok(route) => route,
            Err(error) => {
                eprintln!(
                    "ALERT whatsapp_egress_route_refused binding={} reason={error:?}",
                    short(binding)
                );
                return Err("route_refused");
            }
        };
        // The reviewed handover is the owner's approval of the cut: enable
        // the route under its fence and cut. A route whose grant was revoked
        // under this fence stays off.
        if let Err(error) = bound
            .grant_whatsapp_egress_route(
                credential,
                &route.producer,
                binding,
                shared.cut_generation(),
                shared.fence(),
            )
            .await
        {
            eprintln!(
                "ALERT whatsapp_egress_grant_refused binding={} reason={error:?}",
                short(binding)
            );
            return Err("grant_refused");
        }
        if route.refused > 0 {
            eprintln!(
                "ALERT whatsapp_egress_sends_refused binding={} sends={} reason=handover_changed",
                short(binding),
                route.refused
            );
        }
        if route.carried > 0 {
            eprintln!(
                "whatsapp_egress sends_carried binding={} sends={}",
                short(binding),
                route.carried
            );
        }
        self.producers
            .write()
            .unwrap()
            .insert(binding.to_owned(), Arc::new(route.producer));
        Ok(())
    }
}

pub(super) fn short(binding: &str) -> String {
    binding.chars().take(8).collect()
}

async fn sleep_or_stop(duration: Duration, stop: &mut watch::Receiver<bool>) -> bool {
    tokio::select! {
        _ = stop.changed() => true,
        _ = tokio::time::sleep(duration) => *stop.borrow(),
    }
}

/// Acquire, keep and finally release the egress authority.
pub(super) async fn run(
    shared: EgressHandle,
    store: Store,
    credential: EgressCredential,
    window: Option<Weak<Controller>>,
    mut stop: watch::Receiver<bool>,
) {
    let window = || window.as_ref().and_then(Weak::upgrade);
    while !*stop.borrow() {
        let token = match credential.read() {
            Ok(token) => token,
            Err(reason) => {
                eprintln!("ALERT whatsapp_egress_authority_refused reason={reason}");
                if let Some(window) = window() {
                    window.take_back_dispatch_credential();
                }
                if sleep_or_stop(RETRY * 6, &mut stop).await {
                    break;
                }
                continue;
            }
        };
        if let Some(window) = window() {
            window.lend_dispatch_credential(&token, shared.account());
        }
        let bound = match store.authorize_whatsapp_egress_supervisor(&token).await {
            Ok(bound) => bound,
            Err(RuntimeStoreError::Busy) => {
                // A predecessor's lease is still live; it expires within a minute.
                if sleep_or_stop(RETRY, &mut stop).await {
                    break;
                }
                continue;
            }
            Err(error) => {
                eprintln!("ALERT whatsapp_egress_authority_refused reason={error:?}");
                if let (RuntimeStoreError::Unauthorized, Some(window)) = (&error, window()) {
                    window.refuse_dispatch_credential(&token);
                }
                if sleep_or_stop(RETRY * 6, &mut stop).await {
                    break;
                }
                continue;
            }
        };
        let authority = Arc::new(EgressAuthority::bind(bound, token, &shared).await);
        eprintln!(
            "whatsapp_egress authority=ready routes={}/{}",
            authority.route_count(),
            shared.bindings().len()
        );
        shared.install(Some(authority.clone()));
        let mut renewal = Renewal::new();
        let mut file = FileWatch::new();
        let stopped = loop {
            if let Some(alert) = renewal.keep(&authority.store).await {
                eprintln!("{alert}");
            }
            if let Some(alert) = file.check(&credential, authority.credential()) {
                eprintln!("{alert}");
            }
            if sleep_or_stop(HEARTBEAT, &mut stop).await {
                break true;
            }
            if let Err(error) = authority.store.heartbeat_supervisor().await {
                if !matches!(
                    error,
                    RuntimeStoreError::Busy | RuntimeStoreError::Unavailable
                ) {
                    eprintln!("ALERT whatsapp_egress_authority_lost reason={error:?}");
                    break false;
                }
            }
        };
        shared.install(None);
        if stopped {
            let _ = authority.store.retire_whatsapp_egress_supervisor().await;
            break;
        }
    }
    if let Some(window) = window() {
        window.take_back_dispatch_credential();
    }
    shared.install(None);
}
