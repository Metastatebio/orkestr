use super::*;
use std::{future::Future, pin::Pin, sync::Arc, time::Duration};

/// A trusted adapter for a target with its own durable idempotency ledger.
/// The target must check the key and recorded receipt before applying, and
/// commit the mutation and receipt atomically. A transport that cannot do
/// this (or natively enforce an equivalent idempotency key) is unsupported.
pub trait EffectTarget: Sync {
    /// Stable identifier for the target's idempotency domain.
    fn id(&self) -> Uuid;

    /// Called only with a prepared key from Core. Replays return the original
    /// receipt's outcome. The target must honor the absolute deadline.
    fn apply_once(
        &self,
        effect: &PreparedEffect,
    ) -> impl Future<Output = std::result::Result<(), EffectTargetError>> + Send;
}

#[derive(Debug)]
pub struct EffectTargetError;

/// Read-only access to the original target's durable receipt, even after its
/// package qualification changes. Absence is authoritative only when the
/// target can guarantee that no in-flight operation can still commit the key.
pub trait EffectReceiptLookup: Send + Sync {
    fn committed<'a>(
        &'a self,
        target: Uuid,
        key: &'a str,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<bool, EffectTargetError>> + Send + 'a>>;
}

/// Created by Core after persisting the key, under the active claim fence.
#[derive(Debug)]
pub struct PreparedEffect {
    id: ClaimId,
    target: Uuid,
    key: String,
    deadline_at_ms: i64,
}

impl PreparedEffect {
    pub fn key(&self) -> &str {
        &self.key
    }

    pub fn deadline_at_ms(&self) -> i64 {
        self.deadline_at_ms
    }
}

fn key(seq: i64, generation: impl std::fmt::Display, slot: i64) -> String {
    format!("{seq}:{generation}:{slot}")
}

pub(super) async fn abandon_install(
    tx: &mut Transaction<'_, Sqlite>,
    seq: i64,
    now: i64,
) -> Result<()> {
    sqlx::query(
        "UPDATE capability_effects SET unconfirmed_at_ms=? WHERE capability_seq=? AND shadow=0
                 AND committed_at_ms IS NULL AND unconfirmed_at_ms IS NULL",
    )
    .bind(now)
    .bind(seq)
    .execute(&mut **tx)
    .await
    .map_err(unavailable)?;
    Ok(())
}

pub(super) async fn abandon(
    tx: &mut Transaction<'_, Sqlite>,
    seq: i64,
    generation: &str,
    slot: i64,
    now: i64,
) -> Result<()> {
    sqlx::query(
        "UPDATE capability_effects SET unconfirmed_at_ms=? WHERE effect_key=? AND shadow=0
                 AND committed_at_ms IS NULL AND unconfirmed_at_ms IS NULL",
    )
    .bind(now)
    .bind(key(seq, generation, slot))
    .execute(&mut **tx)
    .await
    .map_err(unavailable)?;
    Ok(())
}

pub(super) enum Receipt {
    Absent,
    Prepared(String),
    Committed(i64),
    Unconfirmed,
}

pub(super) async fn receipt(
    tx: &mut Transaction<'_, Sqlite>,
    seq: i64,
    generation: &str,
    slot: i64,
) -> Result<Receipt> {
    let row: Option<(String, Option<i64>, Option<i64>)> = sqlx::query_as(
        "SELECT target_id,committed_at_ms,unconfirmed_at_ms FROM capability_effects WHERE effect_key=? AND shadow=0",
    )
    .bind(key(seq, generation, slot))
    .fetch_optional(&mut **tx)
    .await
    .map_err(unavailable)?;
    Ok(match row {
        None => Receipt::Absent,
        Some((_, Some(at), _)) => Receipt::Committed(at),
        Some((_, _, Some(_))) => Receipt::Unconfirmed,
        Some((target, _, _)) => Receipt::Prepared(target),
    })
}

/// Reconcile before dropping a slot. An unavailable receipt stays uncertain,
/// so an applied effect cannot be recorded as a failed delivery.
pub(super) async fn terminal_receipt(
    store: &Store,
    tx: &mut Transaction<'_, Sqlite>,
    seq: i64,
    generation: &str,
    slot: i64,
    shadow: bool,
    now: i64,
) -> Result<Receipt> {
    if shadow {
        return Ok(Receipt::Absent);
    }
    let state = receipt(tx, seq, generation, slot).await?;
    let Receipt::Prepared(target) = state else {
        return Ok(state);
    };
    let effect_key = key(seq, generation, slot);
    let outcome = if let Some(lookup) = &store.capability_registry.effect_receipts {
        store.check_capability_lock_operations()?;
        store.check_registry_writes()?;
        tokio::time::timeout(
            Duration::from_millis(250),
            lookup.committed(parsed_uuid(&target)?, &effect_key),
        )
        .await
    } else {
        return Ok(Receipt::Unconfirmed);
    };
    match outcome {
        Ok(Ok(true)) => {
            committed(tx, &effect_key, now).await?;
            Ok(Receipt::Committed(now))
        }
        Ok(Ok(false)) => Ok(Receipt::Absent),
        _ => Ok(Receipt::Unconfirmed),
    }
}
async fn live_key(
    tx: &mut Transaction<'_, Sqlite>,
    id: ClaimId,
    now: i64,
) -> Result<Option<(String, i64)>> {
    let claim = match id.kind {
        ClaimKind::Watcher => watchers::claimed(tx, id)
            .await?
            .and_then(|row| row.scheduled_at_ms.zip(row.deadline_at_ms)),
        ClaimKind::Hook => hooks::claimed(tx, id)
            .await?
            .and_then(|row| row.event_seq.zip(row.lease_until_ms)),
    };
    Ok(claim
        .filter(|&(_, deadline)| now < deadline)
        .map(|(slot, deadline)| (key(id.capability_seq, id.generation, slot), deadline)))
}

/// Returns whether this target has already committed the effect.
async fn prepare(
    tx: &mut Transaction<'_, Sqlite>,
    id: ClaimId,
    key: &str,
    target: Option<Uuid>,
    now: i64,
) -> Result<bool> {
    let target = target.map(|uuid| uuid.to_string());
    sqlx::query(
        "INSERT INTO capability_effects(effect_key,capability_seq,shadow,target_id,prepared_at_ms)
         VALUES(?,?,?,?,?) ON CONFLICT(effect_key) DO NOTHING",
    )
    .bind(key)
    .bind(id.capability_seq)
    .bind(target.is_none())
    .bind(&target)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(unavailable)?;
    prepared_state(tx, key, target).await
}

async fn prepared_state(
    tx: &mut Transaction<'_, Sqlite>,
    key: &str,
    target: Option<String>,
) -> Result<bool> {
    let result: Option<bool> = sqlx::query_scalar(
        "SELECT committed_at_ms IS NOT NULL FROM capability_effects WHERE effect_key=? AND target_id IS ? AND unconfirmed_at_ms IS NULL",
    )
    .bind(key)
    .bind(target)
    .fetch_optional(&mut **tx)
    .await
    .map_err(unavailable)?;
    result.ok_or(ResourceError::Conflict(
        "capability_effect_not_prepared_for_target",
    ))
}

async fn committed(tx: &mut Transaction<'_, Sqlite>, key: &str, now: i64) -> Result<()> {
    sqlx::query("UPDATE capability_effects SET committed_at_ms=? WHERE effect_key=? AND committed_at_ms IS NULL AND unconfirmed_at_ms IS NULL")
        .bind(now)
        .bind(key)
        .execute(&mut **tx)
        .await
        .map_err(unavailable)?;
    Ok(())
}

pub(super) async fn require_committed(
    tx: &mut Transaction<'_, Sqlite>,
    id: ClaimId,
    slot: Option<i64>,
) -> Result<()> {
    let slot = slot.ok_or(ResourceError::Unavailable)?;
    let recorded: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM capability_effects WHERE effect_key=? AND shadow=? AND committed_at_ms IS NOT NULL)",
    )
    .bind(key(id.capability_seq, id.generation, slot))
    .bind(id.shadow)
    .fetch_one(&mut **tx)
    .await
    .map_err(unavailable)?;
    if !recorded {
        return Err(ResourceError::Conflict("capability_effect_not_committed"));
    }
    Ok(())
}

// The only shadow target. Its receipt is isolated by the shadow generation,
// and the target has no external callable or conversation side effect.
pub(super) async fn shadow(tx: &mut Transaction<'_, Sqlite>, id: ClaimId, now: i64) -> Result<()> {
    if !id.shadow {
        return Err(ResourceError::Conflict("capability_shadow_claim_required"));
    }
    let (key, _) = live_key(tx, id, now)
        .await?
        .ok_or(ResourceError::Unavailable)?;
    prepare(tx, id, &key, None, now).await?;
    committed(tx, &key, now).await
}

impl Store {
    pub fn with_capability_effect_receipts(mut self, lookup: Arc<dyn EffectReceiptLookup>) -> Self {
        Arc::make_mut(&mut self.capability_registry).effect_receipts = Some(lookup);
        self
    }

    pub async fn prepare_capability_effect(
        &self,
        id: ClaimId,
        target: Uuid,
    ) -> Result<Option<PreparedEffect>> {
        let mut tx = self.capability_runner_write().await?;
        if self.qualified_target(&mut tx, id).await? != Some(target) {
            return Ok(None);
        }
        let now = now_ms();
        let Some((key, deadline_at_ms)) = live_key(&mut tx, id, now).await? else {
            return Ok(None);
        };
        prepare(&mut tx, id, &key, Some(target), now).await?;
        self.commit_capability_runner(tx).await?;
        Ok(Some(PreparedEffect {
            id,
            target,
            key,
            deadline_at_ms,
        }))
    }

    /// Apply against the target's own durable key, then acknowledge in Core.
    /// The bounded writer transaction fences lifecycle changes during the
    /// call. Losing this transaction after target commit replays the same key.
    pub async fn commit_capability_effect(
        &self,
        effect: &PreparedEffect,
        target: &impl EffectTarget,
    ) -> Result<bool> {
        let mut tx = self.capability_runner_write().await?;
        let now = now_ms();
        if self.qualified_target(&mut tx, effect.id).await? != Some(effect.target)
            || target.id() != effect.target
            || live_key(&mut tx, effect.id, now).await?
                != Some((effect.key.clone(), effect.deadline_at_ms))
        {
            return Ok(false);
        }
        let already = prepared_state(&mut tx, &effect.key, Some(effect.target.to_string())).await?;
        if !already {
            self.check_registry_writes()?;
            let budget = (effect.deadline_at_ms - now).min(1_000) as u64;
            tokio::time::timeout(Duration::from_millis(budget), target.apply_once(effect))
                .await
                .map_err(unavailable)?
                .map_err(unavailable)?;
            let acknowledged = now_ms();
            if acknowledged >= effect.deadline_at_ms {
                return Ok(false);
            }
            committed(&mut tx, &effect.key, acknowledged).await?;
        }
        self.commit_capability_runner(tx).await?;
        Ok(true)
    }
}
