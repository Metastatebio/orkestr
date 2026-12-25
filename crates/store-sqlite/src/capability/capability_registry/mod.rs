//! Core owns capability versions, scoped grants and audit. Trusted issuers
//! sign lifecycle actions and keep the referenced records in their custody.
mod access;
pub mod core_calls;
pub mod dispatch;
mod governance;
mod lifecycle;
pub mod read;
#[cfg(test)]
pub(crate) mod rollback_fixture;
pub mod runner;
pub(crate) use runner::alerts::INPUT_PREFIX as ALERT_INPUT_PREFIX;
mod schedule;
#[cfg(test)]
pub(crate) mod tests;
mod view;

pub use access::RegistryViewer;
#[cfg(test)]
pub use access::{CapabilityCall, InvocationAuthorization};
pub use governance::CapabilityIssuers;

use crate::{
    conversation_resources::{now_ms, unavailable, Result},
    ResourceError, Store,
};
use orkestr_v2_contracts::{
    capability::{
        registry::*, CapabilityId, CapabilityKind, CapabilityManifest, ManifestV1, PackageVersion,
    },
    ConversationId, OwnerId,
};
use serde::de::{value, DeserializeOwned};
use sqlx::{FromRow, Sqlite, Transaction};

const TRANSITION: ResourceError = ResourceError::Conflict("capability_invalid_transition");
const EVIDENCE: ResourceError = ResourceError::Conflict("capability_evidence_mismatch");
const LOCK_OPERATIONS_DISABLED: ResourceError =
    ResourceError::Conflict("capability_lock_operations_disabled");
const INACTIVE_MS: i64 = 30 * 24 * 60 * 60 * 1_000;

#[derive(FromRow)]
struct VersionRow {
    seq: i64,
    #[sqlx(default)]
    audit_sequence: i64,
    manifest: String,
    manifest_sha256: String,
    proposing_conversation_id: Option<String>,
    required_tier: i64,
    lifecycle: String,
    review: Option<String>,
    package: Option<String>,
    current_install: bool,
    rolled_back: bool,
    previous_install_seq: Option<i64>,
    installed_at_ms: Option<i64>,
    health_observed_at_ms: Option<i64>,
    health_ok: Option<bool>,
    health_failures: i64,
    retirement_reason: Option<String>,
    finalizer: Option<String>,
    last_run_at_ms: Option<i64>,
}

impl VersionRow {
    fn manifest(&self) -> Result<CapabilityManifest> {
        serde_json::from_str(&self.manifest).map_err(unavailable)
    }

    fn lifecycle(&self) -> Result<CapabilityLifecycle> {
        parse_text(&self.lifecycle)
    }

    fn package(&self) -> Result<Option<PackageEvidence>> {
        self.package.as_deref().map(parse_json).transpose()
    }

    fn status(&self, manifest: &ManifestV1, now: i64) -> Result<CapabilityStatus> {
        let (kind, probe) = match &manifest.kind {
            CapabilityKind::Skill { .. } => (CapabilityKindName::Skill, None),
            CapabilityKind::Watcher { health, .. } => (CapabilityKindName::Watcher, Some(health)),
            CapabilityKind::Hook { health, .. } => (CapabilityKindName::Hook, Some(health)),
            CapabilityKind::HostTool { health, .. } => (CapabilityKindName::HostTool, Some(health)),
        };
        let health = match (probe, self.health_ok, self.health_observed_at_ms) {
            (None, _, _) => CapabilityHealth::NotRequired,
            (Some(probe), Some(ok), Some(at)) => {
                if at > now || now - at >= millis(probe.stale_after.as_str()) {
                    CapabilityHealth::Stale
                } else if ok {
                    CapabilityHealth::Healthy
                } else {
                    CapabilityHealth::Failed
                }
            }
            _ => CapabilityHealth::Unknown,
        };
        Ok(CapabilityStatus {
            id: manifest.id.clone(),
            version: manifest.version.clone(),
            owner: manifest.owner.thread.clone(),
            kind,
            lifecycle: self.lifecycle()?,
            health,
            last_run_at_ms: self.last_run_at_ms,
        })
    }

    fn registered(&self, now: i64) -> Result<RegisteredCapability> {
        let manifest = self.manifest()?;
        let status = self.status(manifest.v1(), now)?;
        let retirement_candidate =
            if !self.current_install || status.lifecycle == CapabilityLifecycle::Retired {
                None
            } else if let Some(reason) = &self.retirement_reason {
                Some(parse_text(reason)?)
            } else if self
                .last_run_at_ms
                .or(self.installed_at_ms)
                .is_some_and(|at| now - at >= INACTIVE_MS)
            {
                Some(RetirementReason::Inactive)
            } else {
                None
            };
        Ok(RegisteredCapability {
            status,
            audit_sequence: self.audit_sequence,
            manifest_sha256: self
                .manifest_sha256
                .clone()
                .try_into()
                .map_err(unavailable)?,
            required_tier: match self.required_tier {
                0 => ReviewTier::T0,
                1 => ReviewTier::T1,
                2 => ReviewTier::T2,
                _ => return Err(ResourceError::Unavailable),
            },
            current_install: self.current_install,
            review: self.review.as_deref().map(parse_json).transpose()?,
            package: self.package()?,
            retirement_candidate,
            finalizer: self.finalizer.as_deref().map(parse_json).transpose()?,
        })
    }
}

/// Manifest durations are validated by the contracts parser.
fn millis(value: &str) -> i64 {
    let split = value
        .find(|c: char| !c.is_ascii_digit())
        .expect("validated duration");
    let amount: i64 = value[..split].parse().expect("validated duration");
    amount
        * match &value[split..] {
            "ms" => 1,
            "s" => 1_000,
            "m" => 60_000,
            "h" => 3_600_000,
            "d" => 86_400_000,
            _ => unreachable!("validated duration"),
        }
}

fn parse_json<T: DeserializeOwned>(value: &str) -> Result<T> {
    serde_json::from_str(value).map_err(unavailable)
}

fn parse_text<T: DeserializeOwned>(text: &str) -> Result<T> {
    T::deserialize(value::StrDeserializer::<value::Error>::new(text)).map_err(unavailable)
}

fn json<T: serde::Serialize>(value: &T) -> Result<String> {
    serde_json::to_string(value).map_err(unavailable)
}

fn chat_ref(conversation: &ConversationId) -> String {
    format!("chat:{conversation}")
}

async fn version(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &OwnerId,
    id: &CapabilityId,
    version: &PackageVersion,
) -> Result<VersionRow> {
    sqlx::query_as(
        "SELECT v.*, (SELECT coalesce(max(seq),0) FROM capability_audit WHERE capability_seq=v.seq) AS audit_sequence
         FROM capability_versions v WHERE owner_id=? AND capability_id=? AND version=?",
    )
    .bind(owner.to_string())
    .bind(id.as_str())
    .bind(version.as_str())
    .fetch_optional(&mut **tx)
    .await
    .map_err(unavailable)?
    .ok_or(ResourceError::NotFound)
}

async fn current(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &OwnerId,
    id: &CapabilityId,
) -> Result<Option<VersionRow>> {
    sqlx::query_as("SELECT * FROM capability_versions WHERE owner_id=? AND capability_id=? AND current_install=1")
        .bind(owner.to_string())
        .bind(id.as_str())
        .fetch_optional(&mut **tx)
        .await
        .map_err(unavailable)
}

async fn event(
    tx: &mut Transaction<'_, Sqlite>,
    seq: i64,
    chat: Option<&ConversationId>,
    event: &'static str,
) -> Result<()> {
    sqlx::query("INSERT INTO capability_audit(capability_seq,conversation_id,event,outcome,at_ms) VALUES(?,?,?,'accepted',?)")
        .bind(seq)
        .bind(chat.map(ToString::to_string))
        .bind(event)
        .bind(now_ms())
        .execute(&mut **tx)
        .await
        .map_err(unavailable)?;
    Ok(())
}

impl Store {
    pub fn with_capability_lock_operations(mut self, enabled: bool) -> Self {
        std::sync::Arc::make_mut(&mut self.capability_registry).lock_operations = enabled;
        self
    }

    fn check_capability_lock_operations(&self) -> Result<()> {
        if !self.capability_registry.lock_operations {
            return Err(LOCK_OPERATIONS_DISABLED);
        }
        Ok(())
    }

    pub fn check_capability_action(&self, action: &LifecycleAction) -> Result<()> {
        match action {
            LifecycleAction::Install { .. }
            | LifecycleAction::Activate
            | LifecycleAction::Rollback { .. }
            | LifecycleAction::Retire { .. } => self.check_capability_lock_operations(),
            LifecycleAction::Review { .. }
            | LifecycleAction::ReportHealth { .. }
            | LifecycleAction::Disable
            | LifecycleAction::NominateRetirement => Ok(()),
        }
    }

    pub fn with_capability_write_fence(
        self,
        held: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        self.capability_registry
            .writes_held
            .get_or_init(|| Box::new(held));
        self
    }

    fn check_registry_writes(&self) -> Result<()> {
        if self
            .capability_registry
            .writes_held
            .get()
            .is_some_and(|held| held())
        {
            return Err(ResourceError::Conflict("capability_maintenance"));
        }
        Ok(())
    }

    async fn registry_write(&self) -> Result<Transaction<'static, Sqlite>> {
        self.check_registry_writes()?;
        let tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(unavailable)?;
        self.check_registry_writes()?;
        Ok(tx)
    }

    async fn commit_registry_write(&self, tx: Transaction<'_, Sqlite>) -> Result<()> {
        self.check_registry_writes()?;
        tx.commit().await.map_err(unavailable)
    }

    async fn registry_owner(
        &self,
        credential: &str,
        write: bool,
    ) -> Result<(Transaction<'_, Sqlite>, OwnerId)> {
        let mut tx = if write {
            self.registry_write().await?
        } else {
            self.pool.begin().await.map_err(unavailable)?
        };
        let owner = crate::vault::browser_owner(&mut tx, credential)
            .await
            .map_err(|error| match error {
                crate::vault::VaultError::Unauthorized => ResourceError::Unauthorized,
                _ => ResourceError::Unavailable,
            })?;
        Ok((tx, owner))
    }

    pub async fn capability_registry(&self, credential: &str, after: i64) -> Result<RegistryPage> {
        if after < 0 {
            return Err(ResourceError::Invalid);
        }
        let (mut tx, owner) = self.registry_owner(credential, false).await?;
        let mut rows: Vec<VersionRow> = sqlx::query_as(
            "SELECT v.*, (SELECT coalesce(max(seq),0) FROM capability_audit WHERE capability_seq=v.seq) AS audit_sequence
             FROM capability_versions v WHERE owner_id=? AND seq>? ORDER BY seq LIMIT ?",
        )
        .bind(owner.to_string())
        .bind(after)
        .bind(REGISTRY_PAGE_SIZE as i64 + 1)
        .fetch_all(&mut *tx)
        .await
        .map_err(unavailable)?;
        tx.commit().await.map_err(unavailable)?;
        let next_after = page_cursor(&mut rows);
        let now = now_ms();
        let entries = rows
            .iter()
            .map(|row| {
                Ok(RegistryEntry {
                    cursor: row.seq,
                    capability: row.registered(now)?,
                })
            })
            .collect::<Result<_>>()?;
        Ok(RegistryPage {
            entries,
            next_after,
        })
    }
}

fn page_cursor(rows: &mut Vec<VersionRow>) -> Option<i64> {
    if rows.len() > REGISTRY_PAGE_SIZE {
        rows.pop();
        rows.last().map(|row| row.seq)
    } else {
        None
    }
}
