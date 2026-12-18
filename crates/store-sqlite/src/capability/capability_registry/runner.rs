//! Durable watcher and hook claims. The timer supervisor uses the same
//! claim protocol in shadow with independent progress and a no-op target.
use super::{schedule, *};
use orkestr_v2_contracts::capability::{CapabilityKind, ManifestV1, WatcherTrigger};
use std::collections::HashMap;
use uuid::Uuid;

pub(super) mod alerts;
mod dispatch;
mod effects;
mod hooks;
mod watchers;

pub use effects::{EffectReceiptLookup, EffectTarget, EffectTargetError, PreparedEffect};
pub use hooks::HookDelivery;
pub use watchers::WatchClaim;

const BATCH: i64 = 32;
const ACTIVE: &str = "v.current_install=1 AND v.lifecycle='active'";
const STATE_CHANGED: &str = "capability.state_changed";

// A prepared effect may be replayed by its qualified target on retry.
// Bound the orphaned retry window when no worker comes back to reconcile it.
const EFFECT_REPLAY_GRACE_MS: i64 = 60_000;

// A replacement qualifies independently even when it uses the same ID.
const QUALIFIED: &str = "JOIN json_each(?1) q ON q.key=v.capability_id
    AND json_extract(q.value,'$.package_sha256')=json_extract(v.package,'$.package_sha256')";
const OPTIONAL_QUALIFIED: &str = "LEFT JOIN json_each(?1) q ON q.key=v.capability_id
    AND json_extract(q.value,'$.package_sha256')=json_extract(v.package,'$.package_sha256')";

pub type LiveRunners = HashMap<CapabilityId, LiveRunner>;

#[derive(Clone, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct LiveRunner {
    pub package_sha256: EvidenceDigest,
    pub target: Uuid,
}

fn producer_registered(event: &str) -> bool {
    if cfg!(test) && event == "fixture.received" {
        return true;
    }
    event == STATE_CHANGED
}

pub(super) fn check_producers(manifest: &ManifestV1) -> Result<()> {
    if let CapabilityKind::Hook { subscribes, .. } = &manifest.kind {
        if subscribes
            .iter()
            .any(|name| !producer_registered(name.as_str()))
        {
            return Err(ResourceError::Conflict(
                "capability_event_producer_unregistered",
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureCode {
    WorkerFailed,
    DeadlineExceeded,
    TargetChanged,
    EffectUnconfirmed,
}

impl FailureCode {
    fn as_str(self) -> &'static str {
        match self {
            Self::WorkerFailed => "worker_failed",
            Self::DeadlineExceeded => "deadline_exceeded",
            Self::TargetChanged => "effect_target_changed",
            Self::EffectUnconfirmed => "effect_unconfirmed",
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
    EffectUnconfirmed,
}

/// Identifies exactly one attempt of a current activation. The effect key is
/// derived from the durable slot/event and remains stable across attempts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClaimId {
    capability_seq: i64,
    generation: Uuid,
    attempt_id: Uuid,
    kind: ClaimKind,
    shadow: bool,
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
    append_event(tx, owner, STATE_CHANGED, &audit.to_string(), &payload, now).await
}

pub(super) async fn append_event(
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
    row: &VersionRow,
    owner: &str,
    manifest: &ManifestV1,
    now: i64,
    after_tail: bool,
) -> Result<()> {
    check_producers(manifest)?;
    if matches!(manifest.kind, CapabilityKind::Skill { .. }) {
        return Ok(());
    }
    let next = match &manifest.kind {
        CapabilityKind::Watcher { trigger, .. } => Some(
            schedule::next_fire(trigger.schedule.as_str(), now)
                .ok_or(ResourceError::Conflict("capability_schedule_unsupported"))?,
        ),
        _ => None,
    };
    alerts::bind_route(tx, owner, row, manifest).await?;
    register_lane(tx, row.seq, owner, manifest, next, after_tail, true).await?;
    register_lane(tx, row.seq, owner, manifest, next, after_tail, false).await
}

fn unsupported_schedule(id: &str) -> alerts::Incident<'_> {
    alerts::Incident {
        name: "schedule_unsupported",
        id,
        summary: "Core could not schedule this watcher",
        detail: "The calendar syntax is unsupported.",
        urgent: true,
    }
}

async fn register_lane(
    tx: &mut Transaction<'_, Sqlite>,
    seq: i64,
    owner: &str,
    manifest: &ManifestV1,
    next: Option<i64>,
    after_tail: bool,
    shadow: bool,
) -> Result<()> {
    let generation = Uuid::new_v4().to_string();
    match &manifest.kind {
        CapabilityKind::Watcher { .. } => {
            sqlx::query(
                "INSERT INTO capability_watch_timers(capability_seq,shadow,generation,next_run_at_ms)
                 VALUES(?,?,?,?)",
            )
            .bind(seq)
            .bind(shadow)
            .bind(generation)
            .bind(next.ok_or(ResourceError::Unavailable)?)
            .execute(&mut **tx)
            .await
            .map_err(unavailable)?;
        }
        CapabilityKind::Hook { .. } => {
            sqlx::query(
                "INSERT INTO capability_hook_cursors(capability_seq,shadow,generation,last_seq)
                 SELECT ?,?,?,coalesce(max(seq),0) FROM capability_events WHERE owner_id=? AND ?",
            )
            .bind(seq)
            .bind(shadow)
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

pub(super) async fn release(tx: &mut Transaction<'_, Sqlite>, seq: i64, now: i64) -> Result<()> {
    effects::abandon_install(tx, seq, now).await?;
    for table in [
        "capability_watch_timers",
        "capability_hook_cursors",
        "capability_alert_routes",
    ] {
        sqlx::query(&format!("DELETE FROM {table} WHERE capability_seq=?"))
            .bind(seq)
            .execute(&mut **tx)
            .await
            .map_err(unavailable)?;
    }
    Ok(())
}

async fn backfill(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &str,
    now: i64,
    shadow: bool,
    qualified: &str,
) -> Result<()> {
    // Older installs may lack registrations or have a placeholder watcher
    // timer. Re-evaluate those calendars before either lane can run them.
    let mut after = 0;
    loop {
        let rows: Vec<VersionRow> = sqlx::query_as(&format!(
            "SELECT v.* FROM capability_versions v {OPTIONAL_QUALIFIED}
             WHERE owner_id=?2 AND {ACTIVE} AND (?3 OR q.key IS NOT NULL) AND v.seq>?6
             AND ((json_extract(manifest,'$.kind')='watcher' AND NOT EXISTS(
                      SELECT 1 FROM capability_watch_timers WHERE capability_seq=v.seq AND shadow=?3
                        AND next_run_at_ms<>9223372036854775807))
               OR (json_extract(manifest,'$.kind')='hook' AND NOT EXISTS(
                      SELECT 1 FROM capability_hook_cursors WHERE capability_seq=v.seq AND shadow=?3))
               OR (json_extract(manifest,'$.kind')='host_tool' AND NOT EXISTS(
                      SELECT 1 FROM capability_alert_routes WHERE capability_seq=v.seq)))
             AND NOT EXISTS(SELECT 1 FROM json_each(v.manifest,'$.subscribes') WHERE value<>?4 AND value<>?5)
             ORDER BY v.seq LIMIT ?7"
        ))
        .bind(qualified)
        .bind(owner)
        .bind(shadow)
        .bind(STATE_CHANGED)
        .bind(if cfg!(test) { "fixture.received" } else { STATE_CHANGED })
        .bind(after)
        .bind(BATCH)
        .fetch_all(&mut **tx)
        .await
        .map_err(unavailable)?;
        let more = rows.len() == BATCH as usize;
        for row in rows {
            after = row.seq;
            let manifest = row.manifest()?;
            let manifest = manifest.v1();
            alerts::bind_route(tx, owner, &row, manifest).await?;
            let next = if let CapabilityKind::Watcher { trigger, .. } = &manifest.kind {
                sqlx::query(
                    "DELETE FROM capability_watch_timers WHERE capability_seq=? AND shadow=? AND next_run_at_ms=?",
                )
                .bind(row.seq)
                .bind(shadow)
                .bind(i64::MAX)
                .execute(&mut **tx)
                .await
                .map_err(unavailable)?;
                let next = schedule::next_fire(trigger.schedule.as_str(), now);
                if next.is_none() {
                    let id = format!("schedule-unsupported:{}", row.seq);
                    alerts::raise(
                        tx,
                        owner,
                        row.seq,
                        manifest,
                        unsupported_schedule(&id),
                        shadow,
                        now,
                    )
                    .await?;
                    continue;
                }
                next
            } else {
                None
            };
            register_lane(tx, row.seq, owner, manifest, next, false, shadow).await?;
        }
        if !more {
            return Ok(());
        }
    }
}

impl Store {
    pub fn with_live_capability_runners(mut self, runners: LiveRunners) -> Self {
        std::sync::Arc::make_mut(&mut self.capability_registry).live_runners = runners;
        self
    }

    pub(super) fn live_runner(
        &self,
        row: &VersionRow,
        manifest: &ManifestV1,
    ) -> Result<Option<&LiveRunner>> {
        let Some(runner) = self.capability_registry.live_runners.get(&manifest.id) else {
            return Ok(None);
        };
        Ok(row
            .package()?
            .filter(|pkg| pkg.package_sha256 == runner.package_sha256)
            .map(|_| runner))
    }

    fn live_runners_json(&self) -> Result<String> {
        json(&self.capability_registry.live_runners)
    }

    async fn qualified_target(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
        id: ClaimId,
    ) -> Result<Option<Uuid>> {
        if id.shadow {
            return Ok(None);
        }
        let target: Option<String> = sqlx::query_scalar(&format!(
            "SELECT json_extract(q.value,'$.target') FROM capability_versions v
             {QUALIFIED} WHERE {ACTIVE} AND v.seq=?2"
        ))
        .bind(self.live_runners_json()?)
        .bind(id.capability_seq)
        .fetch_optional(&mut **tx)
        .await
        .map_err(unavailable)?;
        target.as_deref().map(parsed_uuid).transpose()
    }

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
        let claims = watchers::claim(
            self,
            &mut tx,
            &owner.to_string(),
            now_ms(),
            false,
            &self.live_runners_json()?,
            None,
        )
        .await?;
        self.commit_capability_runner(tx).await?;
        Ok(claims)
    }

    pub async fn claim_hook_deliveries(&self, owner: &OwnerId) -> Result<Vec<HookDelivery>> {
        let mut tx = self.capability_runner_write().await?;
        let claims = hooks::claim(
            self,
            &mut tx,
            &owner.to_string(),
            now_ms(),
            false,
            &self.live_runners_json()?,
        )
        .await?;
        self.commit_capability_runner(tx).await?;
        Ok(claims)
    }

    pub async fn complete_capability_claim(
        &self,
        id: ClaimId,
        result: RunOutcome,
    ) -> Result<Completion> {
        let mut tx = self.capability_runner_write().await?;
        if self.qualified_target(&mut tx, id).await?.is_none() {
            return Ok(Completion::Released);
        }
        let result = complete(self, &mut tx, id, result, now_ms()).await?;
        self.commit_capability_runner(tx).await?;
        Ok(result)
    }
}

async fn record_last_run(tx: &mut Transaction<'_, Sqlite>, seq: i64, at: i64) -> Result<()> {
    sqlx::query("UPDATE capability_versions SET last_run_at_ms=max(coalesce(last_run_at_ms,?),?) WHERE seq=?")
        .bind(at).bind(at).bind(seq).execute(&mut **tx).await.map_err(unavailable)?;
    Ok(())
}

async fn complete(
    store: &Store,
    tx: &mut Transaction<'_, Sqlite>,
    id: ClaimId,
    result: RunOutcome,
    now: i64,
) -> Result<Completion> {
    match id.kind {
        ClaimKind::Watcher => watchers::complete(store, tx, id, result, now).await,
        ClaimKind::Hook => hooks::complete(store, tx, id, result, now).await,
    }
}

pub(crate) async fn shadow_pass(
    store: &Store,
    tx: &mut Transaction<'_, Sqlite>,
    owner: &OwnerId,
    now: i64,
) -> Result<()> {
    let owner = owner.to_string();
    backfill(tx, &owner, now, true, "{}").await?;
    let watchers = watchers::claim(store, tx, &owner, now, true, "{}", None).await?;
    let hooks = hooks::claim(store, tx, &owner, now, true, "{}").await?;
    for claim in watchers
        .into_iter()
        .map(|run| run.id)
        .chain(hooks.into_iter().map(|hook| hook.id))
    {
        effects::shadow(tx, claim, now).await?;
        complete(store, tx, claim, RunOutcome::Succeeded, now).await?;
    }
    alerts::health(tx, &owner, now, true, "{}").await
}

pub(crate) async fn supervise_live_alerts(
    store: &Store,
    tx: &mut Transaction<'_, Sqlite>,
    owner: &OwnerId,
    now: i64,
) -> Result<Vec<ConversationId>> {
    let qualified = store.live_runners_json()?;
    if qualified != "{}" {
        let owner = owner.to_string();
        backfill(tx, &owner, now, false, &qualified).await?;
        watchers::reap(store, tx, &owner, now, &qualified).await?;
        hooks::reap(store, tx, &owner, now, &qualified).await?;
        alerts::health(tx, &owner, now, false, &qualified).await?;
        return alerts::dispatch(tx, &owner, now, &qualified).await;
    }
    Ok(Vec::new())
}

#[cfg(test)]
mod tests;
