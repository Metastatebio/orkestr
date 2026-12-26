//! Account-wide ownership moves and the fences applied at handoff.
//!
//! The move to Core opens the handover's export cut in its transaction. The
//! reversal seals the cut's inventory in its transaction; a refused seal
//! still commits the reversal, and every later adapter start retries the seal
//! under the unchanged fence.
use super::archived::{skipped_in, without};
use super::policies::{enroll_manifest_policies_in, EnrollFailure, PolicyEnrollment};
use super::{
    epoch_after, scalar, wire_id, Handback, Handover, RouteManifest, RouteOwner, SwitchOutcome,
};
use crate::whatsapp::egress::{
    handover_cut_matches_in, no_cut_in, open_cut_in, open_handover_cut_in, retire_sender,
    seal_latest_cut_in, unchanged_handback_in, ExportDisposition, ReversalInventory, SealStatus,
    SendScope, SenderPeer,
};
use crate::{db, Store};
use orkestr_v2_application::{runtime::RuntimeStoreError, Result, StoreError};
use sqlx::{Row, SqliteConnection};

#[derive(Debug, PartialEq, Eq)]
pub enum ReversalOutcome {
    Reversed {
        cancelled_sends: u64,
        unsettled_ingress: i64,
        /// The seal attempt of every reversed account that had an export cut.
        seals: Vec<(String, SealStatus)>,
    },
    Refused {
        reason: &'static str,
    },
}

/// What a reversal now would seal, computed in a writer transaction that is
/// always rolled back.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Preseal {
    pub seal_ready: bool,
    /// The refusal of the would-be reversal or seal, when not ready.
    pub reason: Option<&'static str>,
    pub cut_generation: Option<i64>,
    pub sent: usize,
    pub silent: usize,
    pub unsent: usize,
}

pub(super) fn runtime(error: RuntimeStoreError) -> StoreError {
    match error {
        RuntimeStoreError::InvalidInput => StoreError::Invalid,
        RuntimeStoreError::Conflict => StoreError::Conflict,
        _ => StoreError::Unavailable,
    }
}

impl Store {
    /// Move the account if the expected owner and handoff fences still hold.
    pub async fn switch_whatsapp_route(
        &self,
        account_id: &str,
        from: RouteOwner,
        to: RouteOwner,
    ) -> Result<SwitchOutcome> {
        if !wire_id(account_id) {
            return Err(StoreError::Invalid);
        }
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let outcome = switch_route(&mut tx, account_id, from, to).await?;
        tx.commit().await.map_err(db)?;
        Ok(outcome)
    }

    /// Give the manifest's account to Core, open the handover's export cut
    /// and enroll the manifest's egress policies in one transaction. A
    /// restart while Core owns the account re-checks the stored cut against
    /// the handover. A refused move writes nothing.
    pub async fn switch_whatsapp_route_with_cut(
        &self,
        manifest: &RouteManifest,
        handover: &Handover,
    ) -> Result<(SwitchOutcome, PolicyEnrollment)> {
        let owner = manifest.validate()?.to_string();
        handover.validate(manifest)?;
        let account = manifest.account_id.as_str();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let skipped = skipped_in(&mut tx, manifest, &owner).await?;
        let (manifest, handover) = &without(manifest, handover, &skipped);
        let outcome = switch_route(&mut tx, account, RouteOwner::Legacy, RouteOwner::Core).await?;
        let refused = |reason| {
            Ok((
                SwitchOutcome::Refused { reason },
                PolicyEnrollment::default(),
            ))
        };
        let moved = match outcome {
            SwitchOutcome::Switched { .. } => true,
            SwitchOutcome::Unchanged { .. } => false,
            SwitchOutcome::Refused { .. } => return Ok((outcome, PolicyEnrollment::default())),
        };
        // A restart under unchanged ownership re-checks the stored cut; an
        // account Core owned before any cut existed opens the handover's cut
        // now, which refuses (`handover_conflict`) while sends are unaccounted.
        let open_now = moved || no_cut_in(&mut tx, account).await.map_err(runtime)?;
        if open_now {
            let routes: Vec<(SendScope, String)> = manifest
                .bindings
                .iter()
                .map(|binding| {
                    (
                        SendScope {
                            binding_id: binding.binding_id.clone(),
                            account_id: account.to_owned(),
                            chat_id: binding.chat_id.clone(),
                            chat_kind: binding.chat_kind.as_str().into(),
                        },
                        binding.conversation_id.clone(),
                    )
                })
                .collect();
            match open_handover_cut_in(&mut tx, account, handover, &routes).await {
                Ok(()) => {}
                Err(RuntimeStoreError::InvalidInput) => return refused("handover_invalid"),
                Err(RuntimeStoreError::Conflict) => return refused("handover_conflict"),
                Err(RuntimeStoreError::Fenced) => return refused("cut_unsealed"),
                Err(error) => return Err(runtime(error)),
            }
        } else if !handover_cut_matches_in(&mut tx, account, handover)
            .await
            .map_err(runtime)?
        {
            return refused("handover_changed");
        }
        let policies = match enroll_manifest_policies_in(&mut tx, manifest, moved).await {
            Ok(policies) => policies,
            // A policy the Store refuses rolls the whole move back and says why,
            // so it is not mistaken for a concurrent switch.
            Err(EnrollFailure::Refused(reason)) => {
                return Ok((
                    SwitchOutcome::Refused { reason },
                    PolicyEnrollment::default(),
                ))
            }
            Err(EnrollFailure::Store(error)) => return Err(error),
        };
        tx.commit().await.map_err(db)?;
        Ok((outcome, policies))
    }

    /// Retire the previous process's grants and reverse every Core-owned route
    /// in one transaction, sealing each account's export cut with
    /// `handback`. This needs only the requested owner.
    pub async fn switch_all_whatsapp_routes_to_legacy(
        &self,
        handback: Option<&Handback>,
    ) -> Result<ReversalOutcome> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let accounts: Vec<String> = sqlx::query_scalar(
            "SELECT account_id FROM whatsapp_sender_accounts WHERE owner_kind='core' ORDER BY account_id",
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        let (mut cancelled_sends, mut unsettled_ingress) = (0, 0);
        let mut seals = Vec::new();
        for account in accounts {
            retire_stale_sender(&mut tx, &account).await?;
            match switch_route(&mut tx, &account, RouteOwner::Core, RouteOwner::Legacy).await? {
                SwitchOutcome::Switched {
                    cancelled_sends: cancelled,
                    unsettled_ingress: unsettled,
                    ..
                } => {
                    cancelled_sends += cancelled;
                    unsettled_ingress += unsettled;
                }
                SwitchOutcome::Refused { reason } => {
                    return Ok(ReversalOutcome::Refused { reason })
                }
                SwitchOutcome::Unchanged { .. } => return Err(StoreError::Conflict),
            }
            let status = seal_latest_cut_in(&mut tx, &account, handback)
                .await
                .map_err(runtime)?;
            if status != SealStatus::NoCut {
                seals.push((account, status));
            }
        }
        tx.commit().await.map_err(db)?;
        Ok(ReversalOutcome::Reversed {
            cancelled_sends,
            unsettled_ingress,
            seals,
        })
    }

    /// Seal the account's latest cut under the unchanged reversal fence, for
    /// a Legacy start after a refused seal. An already sealed cut returns its
    /// digest; a Core-owned account is refused `not_fenced`.
    pub async fn seal_whatsapp_reversal(
        &self,
        account: &str,
        handback: Option<&Handback>,
    ) -> Result<SealStatus> {
        if !wire_id(account) {
            return Err(StoreError::Invalid);
        }
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let status = seal_latest_cut_in(&mut tx, account, handback)
            .await
            .map_err(runtime)?;
        tx.commit().await.map_err(db)?;
        Ok(status)
    }

    /// Rehearse the reversal and its seal for a Core-owned account with the
    /// cut's own outbox starts as the handback, then roll everything back.
    pub async fn whatsapp_preseal(&self, account: &str) -> Result<Preseal> {
        if !wire_id(account) {
            return Err(StoreError::Invalid);
        }
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let result = preseal_in(&mut tx, account).await;
        tx.rollback().await.map_err(db)?;
        result
    }

    /// A starting Core process retires the previous process's persisted grant.
    pub async fn retire_stale_whatsapp_sender(&self, account_id: &str) -> Result<bool> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let retired = retire_stale_sender(&mut tx, account_id).await?;
        tx.commit().await.map_err(db)?;
        Ok(retired)
    }
}

async fn preseal_in(tx: &mut SqliteConnection, account: &str) -> Result<Preseal> {
    let not_ready = |reason, cut_generation| {
        Ok(Preseal {
            reason: Some(reason),
            cut_generation,
            ..Preseal::default()
        })
    };
    let owner: Option<String> =
        sqlx::query_scalar("SELECT owner_kind FROM whatsapp_sender_accounts WHERE account_id=?")
            .bind(account)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
    if owner.as_deref() != Some("core") {
        return not_ready("owner_not_core", None);
    }
    let Some(cut) = open_cut_in(tx, account).await.map_err(runtime)? else {
        return not_ready("cut_missing", None);
    };
    let generation = Some(cut.generation);
    if retire_stale_sender(tx, account).await.is_err() {
        return not_ready("peer_conflict", generation);
    }
    match switch_route(tx, account, RouteOwner::Core, RouteOwner::Legacy).await? {
        SwitchOutcome::Switched { .. } => {}
        SwitchOutcome::Refused { reason } => return not_ready(reason, generation),
        SwitchOutcome::Unchanged { .. } => return not_ready("owner_not_core", generation),
    }
    let handback = unchanged_handback_in(tx, account).await.map_err(runtime)?;
    match seal_latest_cut_in(tx, account, handback.as_ref())
        .await
        .map_err(runtime)?
    {
        SealStatus::Sealed { generation, .. } => {
            let json: String = sqlx::query_scalar(
                "SELECT inventory_json FROM whatsapp_reversal_inventories
                 WHERE account_id=? AND cut_generation=?",
            )
            .bind(account)
            .bind(generation)
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
            let inventory: ReversalInventory =
                serde_json::from_str(&json).map_err(|_| StoreError::Unavailable)?;
            let mut preseal = Preseal {
                seal_ready: true,
                cut_generation: Some(generation),
                ..Preseal::default()
            };
            for receipt in &inventory.receipts {
                match receipt.disposition {
                    ExportDisposition::Sent { .. } => preseal.sent += 1,
                    ExportDisposition::Silent { .. } => preseal.silent += 1,
                    ExportDisposition::Unsent { .. } => preseal.unsent += 1,
                }
            }
            Ok(preseal)
        }
        SealStatus::Refused { reason, .. } => not_ready(reason, generation),
        SealStatus::NoCut => not_ready("cut_missing", None),
    }
}

pub(in crate::whatsapp) async fn retire_stale_sender(
    tx: &mut SqliteConnection,
    account_id: &str,
) -> Result<bool> {
    let row: Option<(String, i64)> = sqlx::query_as(
        "SELECT peer_grant_id,epoch FROM whatsapp_sender_accounts
         WHERE account_id=? AND peer_grant_id IS NOT NULL",
    )
    .bind(account_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    let Some((grant_id, epoch)) = row else {
        return Ok(false);
    };
    let peer = SenderPeer {
        account_id: account_id.to_owned(),
        grant_id,
        epoch,
    };
    retire_sender(tx, &peer)
        .await
        .map_err(|error| match error {
            RuntimeStoreError::Fenced => StoreError::Conflict,
            _ => StoreError::Unavailable,
        })?;
    Ok(true)
}

async fn switch_route(
    tx: &mut SqliteConnection,
    account_id: &str,
    from: RouteOwner,
    to: RouteOwner,
) -> Result<SwitchOutcome> {
    let row = sqlx::query(
        "SELECT s.owner_kind,s.peer_grant_id,t.session_epoch FROM whatsapp_sender_accounts s
         JOIN whatsapp_transport_accounts t USING(account_id) WHERE s.account_id=?",
    )
    .bind(account_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?
    .ok_or(StoreError::NotFound)?;
    let current = match row.get::<&str, _>("owner_kind") {
        "legacy" => RouteOwner::Legacy,
        "core" => RouteOwner::Core,
        _ => return Ok(SwitchOutcome::Refused { reason: "disabled" }),
    };
    if current == to {
        return Ok(SwitchOutcome::Unchanged { owner: to });
    }
    if current != from || from == to {
        return Err(StoreError::Conflict);
    }
    if row.get::<Option<String>, _>("peer_grant_id").is_some() {
        return Ok(SwitchOutcome::Refused {
            reason: "peer_connected",
        });
    }
    if let Some(reason) = precondition(tx, account_id, to).await? {
        return Ok(SwitchOutcome::Refused { reason });
    }
    let epoch = epoch_after(row.get::<&str, _>("session_epoch"))?;
    let moved = sqlx::query(
        "UPDATE whatsapp_sender_accounts SET owner_kind=?,state='inactive'
         WHERE account_id=? AND owner_kind=? AND peer_grant_id IS NULL",
    )
    .bind(to.as_str())
    .bind(account_id)
    .bind(from.as_str())
    .execute(&mut *tx)
    .await
    .map_err(db)?
    .rows_affected();
    if moved != 1 {
        return Err(StoreError::Conflict);
    }
    // A fresh epoch fences every earlier session in both directions.
    sqlx::query(
        "UPDATE whatsapp_transport_accounts SET enabled=?,session_active=0,session_epoch=?
         WHERE account_id=?",
    )
    .bind(to == RouteOwner::Core)
    .bind(&epoch)
    .bind(account_id)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    let cancelled_sends = match to {
        RouteOwner::Core => 0,
        RouteOwner::Legacy => cancel_pending_sends(tx, account_id).await?,
    };
    let unsettled_ingress = scalar(
        tx,
        "SELECT count(*) FROM whatsapp_ingress_events e
         JOIN whatsapp_ingress_bindings b USING(binding_id)
         WHERE b.account_id=? AND e.state IN ('reserved','held')",
        account_id,
    )
    .await?;
    Ok(SwitchOutcome::Switched {
        owner: to,
        transport_epoch: epoch.parse().map_err(|_| StoreError::Unavailable)?,
        cancelled_sends,
        unsettled_ingress,
    })
}

async fn cancel_pending_sends(tx: &mut SqliteConnection, account: &str) -> Result<u64> {
    // Queued sends can lack attempts. The switch receipt includes those
    // cancellations, since evidence has to reference an actual attempt.
    sqlx::query(
        "INSERT INTO whatsapp_send_evidence(evidence_id,account_id,chat_id,observed_epoch,
          attempt_id,kind,outcome,observation_json,observed_ms,received_ms)
         SELECT 'route-reversed:' || s.send_id,s.account_id,s.chat_id,a.sender_epoch,a.attempt_id,
                'failure','not_attempted',?,unixepoch()*1000,unixepoch()*1000
         FROM whatsapp_sends s JOIN whatsapp_send_attempts a ON a.attempt_id=(
             SELECT attempt_id FROM whatsapp_send_attempts WHERE send_id=s.send_id
             ORDER BY attempt_number DESC LIMIT 1
         )
         WHERE s.account_id=? AND s.state IN ('queued','retry_wait')",
    )
    .bind(r#"{"reason":"route_reversed"}"#)
    .bind(account)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    // Output still queued at the reversal was neither delivered nor refused
    // by policy; the seal must hand it back, not settle it silently.
    sqlx::query(
        "UPDATE whatsapp_export_plans SET plan_json=json_set(plan_json,'$.pending_at_reversal',json('true'))
         WHERE account_id=? AND plan_id IN (
             SELECT m.plan_id FROM whatsapp_export_parts m JOIN whatsapp_sends s USING(send_id)
             WHERE s.account_id=? AND s.state IN ('queued','retry_wait'))",
    )
    .bind(account)
    .bind(account)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    let cancelled = sqlx::query(
        "UPDATE whatsapp_sends SET state='refused',retry_at_ms=NULL,
            updated_ms=max(updated_ms,unixepoch()*1000)
         WHERE account_id=? AND state IN ('queued','retry_wait')",
    )
    .bind(account)
    .execute(tx)
    .await
    .map_err(db)?
    .rows_affected();
    Ok(cancelled)
}

/// The reason a move must not happen now, if any.
async fn precondition(
    tx: &mut SqliteConnection,
    account: &str,
    to: RouteOwner,
) -> Result<Option<&'static str>> {
    match to {
        RouteOwner::Core => {
            // Legacy may be about to write these bytes. Wait for its outcome.
            if scalar(
                tx,
                "SELECT count(*) FROM automatic_reply_sends WHERE account_scope=? AND state='reserved'",
                account,
            )
            .await?
                > 0
            {
                return Ok(Some("legacy_in_flight"));
            }
            let routable = scalar(
                tx,
                "SELECT count(*) FROM whatsapp_ingress_bindings i
                 JOIN whatsapp_egress_bindings e USING(binding_id)
                 WHERE i.account_id=? AND i.state='enabled' AND e.enabled=1
                   AND e.generation=i.grant_generation AND e.account_id=i.account_id
                   AND e.chat_id=i.chat_id AND e.chat_kind=i.chat_kind
                   AND e.owner_id=i.owner_id AND e.conversation_id=i.conversation_id
                   AND EXISTS(SELECT 1 FROM whatsapp_ingress_aliases a
                              WHERE a.binding_id=i.binding_id AND a.role='owner' AND a.active=1)",
                account,
            )
            .await?;
            let enabled = scalar(
                tx,
                "SELECT count(*) FROM whatsapp_ingress_bindings WHERE account_id=? AND state='enabled'",
                account,
            )
            .await?;
            if routable == 0 || routable != enabled {
                return Ok(Some("bindings_incomplete"));
            }
        }
        RouteOwner::Legacy => {
            // Retiring the peer turns in-flight attempts into unknown ones.
            if scalar(
                tx,
                "SELECT count(*) FROM whatsapp_send_attempts WHERE account_id=? AND state='in_flight'",
                account,
            )
            .await?
                > 0
            {
                return Ok(Some("attempts_in_flight"));
            }
        }
    }
    Ok(None)
}
