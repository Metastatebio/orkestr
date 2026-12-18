//! Durable watcher and hook claims. The timer supervisor uses the same
//! claim/effect protocol in shadow, without invoking installed packages.
use super::{schedule, *};
use orkestr_v2_contracts::capability::{CapabilityKind, ManifestV1, WatcherTrigger};
use uuid::Uuid;

mod alerts;
mod effects;
mod hooks;
mod watchers;

pub use effects::{EffectTarget, EffectTargetError, PreparedEffect};
pub use hooks::HookDelivery;
pub use watchers::WatchClaim;

const BATCH: i64 = 32;
const ACTIVE: &str = "v.current_install=1 AND v.lifecycle='active'";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureCode {
    WorkerFailed,
    DeadlineExceeded,
}

impl FailureCode {
    fn as_str(self) -> &'static str {
        match self {
            Self::WorkerFailed => "worker_failed",
            Self::DeadlineExceeded => "deadline_exceeded",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunOutcome {
    Succeeded,
    Failed(FailureCode),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Completion {
    Applied,
    Released,
    RetryAt(i64),
    DeadLettered,
}

/// Identifies exactly one attempt of a current activation. The effect key is
/// derived from the durable slot/event and remains stable across attempts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClaimId {
    capability_seq: i64,
    generation: Uuid,
    attempt_id: Uuid,
    kind: ClaimKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClaimKind {
    Watcher,
    Hook,
}

fn parsed_uuid(value: &str) -> Result<Uuid> {
    Uuid::parse_str(value).map_err(unavailable)
}

fn manifest_of(text: &str) -> Result<CapabilityManifest> {
    serde_json::from_str(text).map_err(unavailable)
}

fn watcher(manifest: &ManifestV1) -> Result<&WatcherTrigger> {
    match &manifest.kind {
        CapabilityKind::Watcher { trigger, .. } => Ok(trigger),
        _ => Err(ResourceError::Unavailable),
    }
}

#[derive(serde::Serialize)]
struct StateChanged<'a> {
    capability_id: &'a str,
    version: &'a str,
    transition: &'static str,
}

pub(super) async fn publish_state_changed(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &OwnerId,
    manifest: &ManifestV1,
    audit: i64,
    transition: &'static str,
    now: i64,
) -> Result<()> {
    let payload = json(&StateChanged {
        capability_id: manifest.id.as_str(),
        version: manifest.version.as_str(),
        transition,
    })?;
    append_event(
        tx,
        owner,
        "capability.state_changed",
        &audit.to_string(),
        &payload,
        now,
    )
    .await
}

async fn append_event(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &OwnerId,
    name: &str,
    key: &str,
    payload: &str,
    now: i64,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO capability_events(owner_id,event_name,event_key,payload,payload_sha256,at_ms)
         VALUES(?,?,?,?,?,?) ON CONFLICT(owner_id,event_name,event_key) DO NOTHING",
    )
    .bind(owner.to_string())
    .bind(name)
    .bind(key)
    .bind(payload)
    .bind(crate::digest(payload))
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(unavailable)?;
    let matches: bool = sqlx::query_scalar(
        "SELECT payload=? FROM capability_events WHERE owner_id=? AND event_name=? AND event_key=?",
    )
    .bind(payload)
    .bind(owner.to_string())
    .bind(name)
    .bind(key)
    .fetch_one(&mut **tx)
    .await
    .map_err(unavailable)?;
    if !matches {
        return Err(ResourceError::Conflict("capability_event_key_reuse"));
    }
    Ok(())
}

pub(super) async fn register(
    tx: &mut Transaction<'_, Sqlite>,
    seq: i64,
    owner: &str,
    manifest: &ManifestV1,
    now: i64,
    after_tail: bool,
) -> Result<()> {
    let generation = Uuid::new_v4().to_string();
    match &manifest.kind {
        CapabilityKind::Watcher { trigger, .. } => {
            let next = schedule::next_fire(trigger.schedule.as_str(), now);
            if next.is_none() {
                alerts::raise(
                    tx,
                    owner,
                    manifest,
                    "schedule_unsupported",
                    &generation,
                    "Core could not schedule this watcher",
                    "The calendar syntax is unsupported.",
                    true,
                    now,
                )
                .await?;
            }
            sqlx::query(
                "INSERT INTO capability_watch_timers(capability_seq,generation,next_run_at_ms)
                 VALUES(?,?,?)",
            )
            .bind(seq)
            .bind(generation)
            .bind(next.unwrap_or(i64::MAX))
            .execute(&mut **tx)
            .await
            .map_err(unavailable)?;
        }
        CapabilityKind::Hook { .. } => {
            sqlx::query(
                "INSERT INTO capability_hook_cursors(capability_seq,generation,last_seq)
                 SELECT ?,?,coalesce(max(seq),0) FROM capability_events WHERE owner_id=? AND ?",
            )
            .bind(seq)
            .bind(generation)
            .bind(owner)
            .bind(after_tail)
            .execute(&mut **tx)
            .await
            .map_err(unavailable)?;
        }
        _ => {}
    }
    Ok(())
}

pub(super) async fn release(tx: &mut Transaction<'_, Sqlite>, seq: i64) -> Result<()> {
    sqlx::query("DELETE FROM capability_watch_timers WHERE capability_seq=?")
        .bind(seq)
        .execute(&mut **tx)
        .await
        .map_err(unavailable)?;
    sqlx::query("DELETE FROM capability_hook_cursors WHERE capability_seq=?")
        .bind(seq)
        .execute(&mut **tx)
        .await
        .map_err(unavailable)?;
    Ok(())
}

async fn reconcile(tx: &mut Transaction<'_, Sqlite>, owner: &str, now: i64) -> Result<()> {
    for table in ["capability_watch_timers", "capability_hook_cursors"] {
        sqlx::query(&format!(
            "DELETE FROM {table} WHERE capability_seq IN
             (SELECT seq FROM capability_versions v WHERE owner_id=? AND NOT ({ACTIVE}))"
        ))
        .bind(owner)
        .execute(&mut **tx)
        .await
        .map_err(unavailable)?;
    }
    // Activations on 0137 register atomically. This only backfills installs
    // inherited from 0136, which predates the event stream.
    let rows: Vec<(i64, String)> = sqlx::query_as(&format!(
        "SELECT seq,manifest FROM capability_versions v
         WHERE owner_id=? AND {ACTIVE}
         AND json_extract(manifest,'$.kind') IN ('watcher','hook')
         AND NOT EXISTS(SELECT 1 FROM capability_watch_timers WHERE capability_seq=v.seq)
         AND NOT EXISTS(SELECT 1 FROM capability_hook_cursors WHERE capability_seq=v.seq)
         ORDER BY seq LIMIT ?"
    ))
    .bind(owner)
    .bind(BATCH)
    .fetch_all(&mut **tx)
    .await
    .map_err(unavailable)?;
    for (seq, text) in rows {
        register(tx, seq, owner, manifest_of(&text)?.v1(), now, false).await?;
    }
    Ok(())
}

impl Store {
    pub fn capability_runner_enabled(&self) -> bool {
        self.check_capability_lock_operations().is_ok()
    }

    pub(crate) async fn capability_runner_write(&self) -> Result<Transaction<'static, Sqlite>> {
        self.check_capability_lock_operations()?;
        self.registry_write().await
    }

    pub(crate) async fn commit_capability_runner(&self, tx: Transaction<'_, Sqlite>) -> Result<()> {
        self.check_capability_lock_operations()?;
        self.commit_registry_write(tx).await
    }

    /// Claims are consumed only by trusted Core code. A host worker must
    /// obtain a prepared effect before calling a durable idempotent target.
    pub async fn claim_watcher_runs(&self, owner: &OwnerId) -> Result<Vec<WatchClaim>> {
        let mut tx = self.capability_runner_write().await?;
        let claims = watchers::claim(&mut tx, &owner.to_string(), now_ms()).await?;
        self.commit_capability_runner(tx).await?;
        Ok(claims)
    }

    pub async fn claim_hook_deliveries(&self, owner: &OwnerId) -> Result<Vec<HookDelivery>> {
        let mut tx = self.capability_runner_write().await?;
        let claims = hooks::claim(&mut tx, &owner.to_string(), now_ms()).await?;
        self.commit_capability_runner(tx).await?;
        Ok(claims)
    }

    pub async fn complete_capability_claim(
        &self,
        id: ClaimId,
        result: RunOutcome,
    ) -> Result<Completion> {
        let mut tx = self.capability_runner_write().await?;
        let result = complete(&mut tx, id, result, now_ms()).await?;
        self.commit_capability_runner(tx).await?;
        Ok(result)
    }
}

async fn complete(
    tx: &mut Transaction<'_, Sqlite>,
    id: ClaimId,
    result: RunOutcome,
    now: i64,
) -> Result<Completion> {
    match id.kind {
        ClaimKind::Watcher => watchers::complete(tx, id, result, now).await,
        ClaimKind::Hook => hooks::complete(tx, id, result, now).await,
    }
}

pub(crate) async fn shadow_pass(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &OwnerId,
    now: i64,
) -> Result<()> {
    let owner = owner.to_string();
    reconcile(tx, &owner, now).await?;
    let watchers = watchers::claim(tx, &owner, now).await?;
    let hooks = hooks::claim(tx, &owner, now).await?;
    for claim in watchers
        .into_iter()
        .map(|run| run.id)
        .chain(hooks.into_iter().map(|hook| hook.id))
    {
        effects::shadow(tx, claim, now).await?;
        complete(tx, claim, RunOutcome::Succeeded, now).await?;
    }
    alerts::health(tx, &owner, now).await?;
    alerts::dispatch(tx, &owner, now).await
}

#[cfg(test)]
mod tests;
