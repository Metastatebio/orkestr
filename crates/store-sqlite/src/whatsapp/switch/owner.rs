//! Account-wide ownership moves and the fences applied at handoff.
use super::policies::{enroll_manifest_policies_in, EnrollFailure, PolicyEnrollment};
use super::{epoch_after, scalar, wire_id, RouteManifest, RouteOwner, SwitchOutcome};
use crate::whatsapp::egress::{retire_sender, SenderPeer};
use crate::{db, Store};
use orkestr_v2_application::{runtime::RuntimeStoreError, Result, StoreError};
use sqlx::{Row, SqliteConnection};

#[derive(Debug, PartialEq, Eq)]
pub enum ReversalOutcome {
    Reversed {
        cancelled_sends: u64,
        unsettled_ingress: i64,
    },
    Refused {
        reason: &'static str,
    },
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

    /// Give the manifest's account to Core and enroll the manifest's egress
    /// policies in the same transaction. A refused move writes nothing, and a
    /// policy the Store refuses (`policy_invalid`, `policy_conflict`) refuses
    /// the whole move.
    pub async fn switch_whatsapp_route_to_core(
        &self,
        manifest: &RouteManifest,
    ) -> Result<(SwitchOutcome, PolicyEnrollment)> {
        manifest.validate()?;
        let account = manifest.account_id.as_str();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let outcome = switch_route(&mut tx, account, RouteOwner::Legacy, RouteOwner::Core).await?;
        let moved = match outcome {
            SwitchOutcome::Switched { .. } => true,
            SwitchOutcome::Unchanged { .. } => false,
            SwitchOutcome::Refused { .. } => return Ok((outcome, PolicyEnrollment::default())),
        };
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
    /// in one transaction. This needs only the requested owner.
    pub async fn switch_all_whatsapp_routes_to_legacy(&self) -> Result<ReversalOutcome> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let accounts: Vec<String> = sqlx::query_scalar(
            "SELECT account_id FROM whatsapp_sender_accounts WHERE owner_kind='core' ORDER BY account_id",
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        let (mut cancelled_sends, mut unsettled_ingress) = (0, 0);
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
        }
        tx.commit().await.map_err(db)?;
        Ok(ReversalOutcome::Reversed {
            cancelled_sends,
            unsettled_ingress,
        })
    }

    /// A starting Core process retires the previous process's persisted grant.
    pub async fn retire_stale_whatsapp_sender(&self, account_id: &str) -> Result<bool> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let retired = retire_stale_sender(&mut tx, account_id).await?;
        tx.commit().await.map_err(db)?;
        Ok(retired)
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
