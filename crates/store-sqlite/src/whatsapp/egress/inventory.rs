use super::{
    plan::{cut_in, decode, CutBinding, Plan},
    policy::{cut_binding_in, policy_in},
    *,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Result of a stopped source enumerator. The caller must take these from
/// independently enumerated, frozen sources, including Legacy's journals and
/// rediscovery inputs. Each export in the covered interval must have a plan.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ProducerCoverage {
    pub binding_id: String,
    pub producer: String,
    pub through: i64,
    pub source_digest: String,
    pub exports: BTreeSet<String>,
}

impl ProducerCoverage {
    /// Digest the authoritative export identities in this fenced source interval.
    /// The frozen source enumerator computes this before filtering or adoption.
    pub fn export_digest(&self, after: i64) -> Result<String> {
        canonical_digest(&(
            1,
            &self.binding_id,
            &self.producer,
            after,
            self.through,
            &self.exports,
        ))
    }
}

/// End cursor and snapshot identity sampled from a frozen producer
/// independently of the enumerator's replay progress.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ProducerFence {
    pub binding_id: String,
    pub producer: String,
    pub through: i64,
    pub source_digest: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReversalPolicy {
    pub scope: SendScope,
    pub binding_generation: i64,
    pub policy: EgressPolicy,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExportDisposition {
    Sent {
        provider_ids: Vec<String>,
        confirmed_ms: i64,
    },
    Unsent {
        adoption_ref: String,
    },
    Silent {
        terminal: Silence,
        cause: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportReceipt {
    pub scope: SendScope,
    pub binding_generation: i64,
    pub legacy_thread: String,
    pub source: ExportSource,
    pub outbox_job_id: String,
    pub disposition: ExportDisposition,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReversalInventory {
    pub version: i64,
    pub account_id: String,
    pub cut_generation: i64,
    pub manifest_digest: String,
    pub fenced_epoch: i64,
    pub producer_fences: Vec<ProducerFence>,
    pub coverage: Vec<ProducerCoverage>,
    pub policies: Vec<ReversalPolicy>,
    pub receipts: Vec<ExportReceipt>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SealedReversal {
    pub inventory: ReversalInventory,
    pub digest: String,
}

/// Why a seal was refused. Every reason leaves the reversal itself in place.
pub type SealRefusal = &'static str;

/// Seal inside the same writer transaction that retires the sender, cancels
/// pending sends and advances the transport epoch for the Legacy route.
pub async fn seal_whatsapp_reversal_in(
    tx: &mut SqliteConnection,
    account: &str,
    generation: i64,
    manifest_digest: &str,
    fenced_epoch: i64,
    producer_fences: &[ProducerFence],
    coverage: &[ProducerCoverage],
) -> Result<SealedReversal> {
    seal_with_reason_in(
        tx,
        account,
        generation,
        manifest_digest,
        fenced_epoch,
        producer_fences,
        coverage,
    )
    .await
    .map_err(|reason| match reason {
        "not_fenced" | "binding_moved" | "cut_missing" => RuntimeStoreError::Fenced,
        "store_unavailable" => RuntimeStoreError::Unavailable,
        _ => RuntimeStoreError::Conflict,
    })
}

/// [`seal_whatsapp_reversal_in`], naming the first refused condition.
pub async fn seal_with_reason_in(
    tx: &mut SqliteConnection,
    account: &str,
    generation: i64,
    manifest_digest: &str,
    fenced_epoch: i64,
    producer_fences: &[ProducerFence],
    coverage: &[ProducerCoverage],
) -> std::result::Result<SealedReversal, SealRefusal> {
    require_fence(tx, account, fenced_epoch)
        .await
        .map_err(|_| "not_fenced")?;
    let inventory = inventory_in(
        tx,
        account,
        generation,
        manifest_digest,
        fenced_epoch,
        producer_fences,
        coverage,
    )
    .await?;
    if let Some(sealed) = read_seal(tx, account, generation).await.map_err(store)? {
        if sealed.inventory.fenced_epoch != fenced_epoch
            || sealed.inventory.coverage != inventory.coverage
            || sealed.inventory.producer_fences != inventory.producer_fences
        {
            return Err("seal_conflict");
        }
        return Ok(sealed);
    }
    let encoded = canonical(&inventory).map_err(store)?;
    let digest = crate::digest(&encoded);
    sqlx::query("INSERT INTO whatsapp_reversal_inventories VALUES(?,?,?,?,?)")
        .bind(account)
        .bind(generation)
        .bind(fenced_epoch)
        .bind(&digest)
        .bind(&encoded)
        .execute(tx)
        .await
        .map_err(|_| "store_unavailable")?;
    Ok(SealedReversal { inventory, digest })
}

/// The inventory a seal would write now, without the reversal fence. A
/// generation that is already sealed returns its stored inventory.
pub(crate) async fn inventory_in(
    tx: &mut SqliteConnection,
    account: &str,
    generation: i64,
    manifest_digest: &str,
    fenced_epoch: i64,
    producer_fences: &[ProducerFence],
    coverage: &[ProducerCoverage],
) -> std::result::Result<ReversalInventory, SealRefusal> {
    let (reviewed, cohort) = cut_in(tx, account, generation)
        .await
        .map_err(|_| "cut_missing")?;
    if reviewed != manifest_digest {
        return Err("manifest_mismatch");
    }
    let mut coverage = coverage.to_vec();
    coverage.sort();
    let mut producer_fences = producer_fences.to_vec();
    producer_fences.sort();
    if let Some(sealed) = read_seal(tx, account, generation).await.map_err(store)? {
        if sealed.inventory.coverage != coverage
            || sealed.inventory.producer_fences != producer_fences
        {
            return Err("seal_conflict");
        }
        return Ok(sealed.inventory);
    }
    let mut windows =
        checked_coverage(&cohort, &producer_fences, &coverage).map_err(|_| "coverage_invalid")?;
    let mut policies = Vec::with_capacity(cohort.len());
    for binding in &cohort {
        require_mapped_sends(tx, account, generation, binding).await?;
        let route = &binding.cohort.route;
        let current = cut_binding_in(tx, route)
            .await
            .map_err(|_| "binding_moved")?;
        if current.get::<i64, _>("generation") != binding.generation
            || current.get::<&str, _>("owner_id") != binding.owner
            || current.get::<&str, _>("conversation_id") != binding.conversation
        {
            return Err("binding_moved");
        }
        policies.push(ReversalPolicy {
            scope: route.clone(),
            binding_generation: binding.generation,
            policy: policy_in(tx, &current).await.map_err(store)?,
        });
    }
    let plans: Vec<(String, String)> = sqlx::query_as(
        "SELECT plan_id,plan_json FROM whatsapp_export_plans WHERE account_id=?
         AND cut_generation=? ORDER BY binding_id,producer,export_id",
    )
    .bind(account)
    .bind(generation)
    .fetch_all(&mut *tx)
    .await
    .map_err(|_| "store_unavailable")?;
    let mut receipts = Vec::with_capacity(plans.len());
    let mut legacy_keys = BTreeSet::new();
    for (id, json) in plans {
        let plan: Plan = decode(&json).map_err(|_| "plan_invalid")?;
        let key = &plan.source.key;
        let (window, missing) = windows
            .get_mut(&(key.binding_id.clone(), key.producer.clone()))
            .ok_or("export_uncovered")?;
        if plan.version != 1
            || plan.source.cut_generation != generation
            || !cohort.contains(&plan.binding)
            || id != canonical_digest(&(1, account, key)).map_err(store)?
            || !legacy_keys.insert((
                key.binding_id.clone(),
                plan.source.parent_public_message_id.clone(),
                key.export_id.clone(),
            ))
        {
            return Err("plan_invalid");
        }
        if plan.source.source_cursor <= plan.binding.cohort.producer_starts[&key.producer]
            || plan.source.source_cursor > window.through
            || !missing.remove(&key.export_id)
        {
            return Err("export_uncovered");
        }
        let disposition = whole_export(tx, &id, &plan).await?;
        receipts.push(ExportReceipt {
            scope: plan.binding.cohort.route,
            binding_generation: plan.binding.generation,
            legacy_thread: plan.binding.cohort.legacy_thread,
            outbox_job_id: format!("core-reversal:{generation}:{id}"),
            source: plan.source,
            disposition,
        });
    }
    if windows.values().any(|(_, missing)| !missing.is_empty()) {
        return Err("export_unplanned");
    }
    Ok(ReversalInventory {
        version: 1,
        account_id: account.to_owned(),
        cut_generation: generation,
        manifest_digest: reviewed,
        fenced_epoch,
        producer_fences,
        coverage,
        policies,
        receipts,
    })
}

fn store(_: RuntimeStoreError) -> SealRefusal {
    "store_unavailable"
}

impl Store {
    pub async fn whatsapp_reversal_inventory(
        &self,
        account: &str,
        generation: i64,
        fenced_epoch: i64,
    ) -> Result<SealedReversal> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        require_fence(&mut tx, account, fenced_epoch).await?;
        let sealed = read_seal(&mut tx, account, generation)
            .await?
            .ok_or(RuntimeStoreError::NotFound)?;
        if sealed.inventory.fenced_epoch != fenced_epoch {
            return Err(RuntimeStoreError::Fenced);
        }
        Ok(sealed)
    }
}

type CoverageWindows<'a> = BTreeMap<(String, String), (&'a ProducerCoverage, BTreeSet<String>)>;

fn checked_coverage<'a>(
    cohort: &[CutBinding],
    producer_fences: &[ProducerFence],
    coverage: &'a [ProducerCoverage],
) -> Result<CoverageWindows<'a>> {
    let expected = cohort
        .iter()
        .flat_map(|binding| {
            binding
                .cohort
                .producer_starts
                .iter()
                .map(|(producer, start)| {
                    (
                        (binding.cohort.route.binding_id.clone(), producer.clone()),
                        start,
                    )
                })
        })
        .collect::<BTreeMap<_, _>>();
    let mut frozen = BTreeMap::new();
    for fence in producer_fences {
        let key = (fence.binding_id.clone(), fence.producer.clone());
        if !valid_digest(&fence.source_digest)
            || expected
                .get(&key)
                .is_none_or(|start| fence.through < **start)
            || frozen.insert(key, fence).is_some()
        {
            return Err(RuntimeStoreError::Conflict);
        }
    }
    if frozen.len() != expected.len() {
        return Err(RuntimeStoreError::Conflict);
    }
    let mut actual = BTreeMap::new();
    for window in coverage {
        let key = (window.binding_id.clone(), window.producer.clone());
        let after = **expected.get(&key).ok_or(RuntimeStoreError::Conflict)?;
        if window.source_digest != window.export_digest(after)?
            || frozen.get(&key).is_none_or(|fence| {
                window.through != fence.through || window.source_digest != fence.source_digest
            })
            || actual
                .insert(key, (window, window.exports.clone()))
                .is_some()
        {
            return Err(RuntimeStoreError::Conflict);
        }
    }
    if actual.len() != expected.len() {
        return Err(RuntimeStoreError::Conflict);
    }
    Ok(actual)
}

async fn require_fence(tx: &mut SqliteConnection, account: &str, epoch: i64) -> Result<()> {
    let fenced: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM whatsapp_sender_accounts a
         JOIN whatsapp_transport_accounts t USING(account_id)
         WHERE a.account_id=? AND a.owner_kind='legacy' AND a.peer_grant_id IS NULL
           AND a.epoch<? AND t.session_epoch=? AND t.enabled=0 AND t.session_active=0)
         AND NOT EXISTS(SELECT 1 FROM automatic_reply_sends WHERE account_scope=? AND state='reserved')",
    )
    .bind(account).bind(epoch).bind(format!("{epoch:019}")).bind(account)
    .fetch_one(tx).await.map_err(db)?;
    if epoch <= 0 || !fenced {
        return Err(RuntimeStoreError::Fenced);
    }
    Ok(())
}

async fn read_seal(
    tx: &mut SqliteConnection,
    account: &str,
    generation: i64,
) -> Result<Option<SealedReversal>> {
    let row: Option<(i64, String, String)> = sqlx::query_as(
        "SELECT fenced_epoch,inventory_digest,inventory_json FROM whatsapp_reversal_inventories
         WHERE account_id=? AND cut_generation=?",
    )
    .bind(account)
    .bind(generation)
    .fetch_optional(tx)
    .await
    .map_err(db)?;
    row.map(|(epoch, digest, json)| {
        let inventory: ReversalInventory = decode(&json)?;
        if crate::digest(&json) != digest
            || inventory.account_id != account
            || inventory.cut_generation != generation
            || inventory.fenced_epoch != epoch
            || inventory.version != 1
        {
            return Err(RuntimeStoreError::Conflict);
        }
        Ok(SealedReversal { inventory, digest })
    })
    .transpose()
}

async fn require_mapped_sends(
    tx: &mut SqliteConnection,
    account: &str,
    generation: i64,
    binding: &CutBinding,
) -> std::result::Result<(), SealRefusal> {
    let (unmapped, pending): (bool, bool) = sqlx::query_as(
        "SELECT EXISTS(SELECT 1 FROM whatsapp_sends s
             LEFT JOIN whatsapp_export_parts m USING(send_id)
             LEFT JOIN whatsapp_export_plans p USING(plan_id)
             WHERE s.binding_id=?1 AND s.sequence>?2 AND
                (p.plan_id IS NULL OR (p.account_id,p.cut_generation,p.binding_id,p.binding_generation)
                                     !=(?3,?4,s.binding_id,s.binding_generation)
                 OR s.binding_generation!=?5)),
                EXISTS(SELECT 1 FROM whatsapp_sends s WHERE s.binding_id=?1 AND s.sequence>?2
                 AND s.state IN ('queued','retry_wait','in_flight'))",
    )
    .bind(&binding.cohort.route.binding_id)
    .bind(binding.after_send_sequence)
    .bind(account)
    .bind(generation)
    .bind(binding.generation)
    .fetch_one(tx)
    .await
    .map_err(|_| "store_unavailable")?;
    if unmapped {
        return Err("unmapped_send");
    }
    if pending {
        return Err("sends_pending");
    }
    Ok(())
}

async fn whole_export(
    tx: &mut SqliteConnection,
    id: &str,
    plan: &Plan,
) -> std::result::Result<ExportDisposition, SealRefusal> {
    let rows = sqlx::query(
        "SELECT m.ordinal,s.*,f.source_reference_id,f.object_key,f.content_ref,f.byte_length,f.sha256
         FROM whatsapp_export_parts m JOIN whatsapp_sends s USING(send_id)
         LEFT JOIN whatsapp_send_files f USING(send_id) WHERE m.plan_id=? ORDER BY m.ordinal",
    ).bind(id).fetch_all(&mut *tx).await.map_err(|_| "store_unavailable")?;
    if rows.len() != plan.slots.len() {
        return Err("export_partial");
    }
    if rows.is_empty() {
        let (terminal, cause) = plan.silence.clone().ok_or("plan_invalid")?;
        return Ok(ExportDisposition::Silent { terminal, cause });
    }
    if plan.silence.is_some() {
        return Err("plan_invalid");
    }
    let mut provider_ids = Vec::new();
    let mut confirmed_ms = 0;
    for (ordinal, (row, slot)) in rows.iter().zip(&plan.slots).enumerate() {
        let file = row
            .get::<Option<String>, _>("source_reference_id")
            .map(|source_reference_id| FileCustody {
                source_reference_id,
                object_key: row.get("object_key"),
                content_ref: row.get("content_ref"),
                byte_length: row.get("byte_length"),
                sha256: row.get("sha256"),
            });
        if row.get::<i64, _>("ordinal") != ordinal as i64
            || scope(row) != plan.binding.cohort.route
            || row.get::<i64, _>("binding_generation") != plan.binding.generation
            || row.get::<&str, _>("owner_id") != plan.binding.owner
            || row.get::<&str, _>("conversation_id") != plan.binding.conversation
            || row.get::<i64, _>("sequence") <= plan.binding.after_send_sequence
            || row.get::<&str, _>("source_effect_id") != slot.group
            || row.get::<&str, _>("automatic_reply_input_id") != slot.input.to_string()
            || row.get::<i64, _>("part_index") != slot.part_index
            || row.get::<&str, _>("action_sha256") != slot.action_digest
            || crate::digest(row.get("action_json")) != slot.action_digest
            || file != slot.file
        {
            return Err("plan_invalid");
        }
        if row.get::<bool, _>("evidence_conflict") {
            return Err("evidence_conflict");
        }
        if let Some((id, ms)) = part_acceptance(tx, row).await? {
            provider_ids.push(id);
            confirmed_ms = confirmed_ms.max(ms);
        }
    }
    if provider_ids.len() == rows.len() {
        return Ok(ExportDisposition::Sent {
            provider_ids,
            confirmed_ms,
        });
    }
    if !provider_ids.is_empty() {
        return Err("export_partial");
    }
    let current: Option<i64> =
        sqlx::query_scalar("SELECT revision FROM whatsapp_egress_policies WHERE binding_id=?")
            .bind(&plan.source.key.binding_id)
            .fetch_optional(tx)
            .await
            .map_err(|_| "store_unavailable")?;
    if current.unwrap_or(0) != plan.policy_revision {
        return Err("policy_moved");
    }
    if plan.pending_at_reversal {
        // Queued at the reversal: not delivered, not refused by policy. Legacy
        // regenerates a rediscoverable source itself; Core-only output has no
        // Legacy payload, so the seal refuses rather than lose it.
        return match (&plan.source.adoption_ref, plan.source.key.producer.as_str()) {
            (Some(adoption_ref), _) => Ok(ExportDisposition::Unsent {
                adoption_ref: adoption_ref.clone(),
            }),
            (None, super::LEGACY_REDISCOVERY) => Ok(ExportDisposition::Unsent {
                adoption_ref: format!("rediscover:{}", plan.source.key.export_id),
            }),
            // Legacy never produces an answer to a host result, so nothing
            // there could send it: the reversal drops it, and says so.
            (None, _)
                if parse_effect(&plan.source.key.export_id)
                    .is_some_and(|(kind, _)| kind == HOST_RESULT_ANSWER) =>
            {
                Ok(ExportDisposition::Silent {
                    terminal: Silence::Suppressed,
                    cause: "core_only_answer".into(),
                })
            }
            (None, _) => Err("export_pending_core"),
        };
    }
    match plan.source.adoption_ref.clone() {
        Some(adoption_ref) => Ok(ExportDisposition::Unsent { adoption_ref }),
        // D1: a send refused by policy before the reversal is settled: Legacy
        // must not send it later, so the receipt is silent.
        None => Ok(ExportDisposition::Silent {
            terminal: Silence::Suppressed,
            cause: "refused".into(),
        }),
    }
}

async fn part_acceptance(
    tx: &mut SqliteConnection,
    row: &SqliteRow,
) -> std::result::Result<Option<(String, i64)>, SealRefusal> {
    let attempts = sqlx::query(
        "SELECT a.state,a.provider_message_id,
            (SELECT min(e.received_ms) FROM whatsapp_send_evidence e
             WHERE (e.attempt_id,e.account_id,e.chat_id,e.provider_message_id)
                  =(a.attempt_id,a.account_id,a.chat_id,a.provider_message_id)
               AND e.outcome IN ('accepted','delivered','read')) AS accepted_ms,
            EXISTS(SELECT 1 FROM whatsapp_send_evidence e
             WHERE (e.attempt_id,e.account_id,e.chat_id,e.observed_epoch)
                  =(a.attempt_id,a.account_id,a.chat_id,a.sender_epoch)
               AND e.kind='failure' AND e.outcome=a.state) AS definite_failure
         FROM whatsapp_send_attempts a WHERE a.send_id=? ORDER BY a.attempt_number",
    )
    .bind(row.get::<&str, _>("send_id"))
    .fetch_all(tx)
    .await
    .map_err(|_| "store_unavailable")?;
    let mut acceptance = None;
    for attempt in attempts {
        match attempt.get::<&str, _>("state") {
            "not_attempted" | "confirmed_not_sent"
                if attempt.get::<bool, _>("definite_failure") => {}
            "accepted" | "delivered" | "read" if acceptance.is_none() => {
                let (Some(provider), Some(ms)) = (
                    attempt.get("provider_message_id"),
                    attempt.get("accepted_ms"),
                ) else {
                    return Err("evidence_conflict");
                };
                acceptance = Some((provider, ms));
            }
            _ => return Err("unknown_attempt"),
        }
    }
    match (row.get::<&str, _>("state"), acceptance) {
        ("accepted" | "delivered" | "read", Some(evidence)) => Ok(Some(evidence)),
        ("refused", None) => Ok(None),
        _ => Err("unknown_attempt"),
    }
}
