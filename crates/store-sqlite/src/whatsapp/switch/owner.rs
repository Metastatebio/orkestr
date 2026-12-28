//! Core takes an account, and the fences applied when it does.
//!
//! The move opens the handover's export cut in its transaction. A restart
//! re-checks the stored cut against the handover.
use super::archived::{skipped_in, without};
use super::policies::{enroll_manifest_policies_in, EnrollFailure, PolicyEnrollment};
use super::{enroll_aliases, enroll_binding, enroll_egress, pin_change};
use super::{epoch_after, scalar, wire_id, Handover, RouteManifest, SwitchOutcome};
use crate::whatsapp::egress::{
    handover_cut_matches_in, no_cut_in, open_handover_cut_in, retire_sender, SendScope, SenderPeer,
};
use crate::{db, Store};
use orkestr_v2_application::{runtime::RuntimeStoreError, Result, StoreError};
use sqlx::{Connection, Row, SqliteConnection};

pub(super) fn runtime(error: RuntimeStoreError) -> StoreError {
    match error {
        RuntimeStoreError::InvalidInput => StoreError::Invalid,
        RuntimeStoreError::Conflict => StoreError::Conflict,
        _ => StoreError::Unavailable,
    }
}

impl Store {
    /// Take the account for Core if the handoff fences hold, without a cut.
    pub async fn take_whatsapp_route(&self, account_id: &str) -> Result<SwitchOutcome> {
        if !wire_id(account_id) {
            return Err(StoreError::Invalid);
        }
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let outcome = take_route(&mut tx, account_id).await?;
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
        let outcome = take_route(&mut tx, account).await?;
        let refused = |reason| {
            Ok((
                SwitchOutcome::Refused { reason },
                PolicyEnrollment::default(),
            ))
        };
        let moved = match outcome {
            SwitchOutcome::Switched { .. } => true,
            SwitchOutcome::Unchanged => false,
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

    /// A starting Core process retires the previous process's persisted grant.
    pub async fn retire_stale_whatsapp_sender(&self, account_id: &str) -> Result<bool> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let retired = retire_stale_sender(&mut tx, account_id).await?;
        tx.commit().await.map_err(db)?;
        Ok(retired)
    }
}

/// What a Core start with this manifest and handover would refuse, read
/// without writing anything. `None`: Core owns the account, its open cut is
/// the handover's, and the leaf pin, every binding and every policy pass the
/// checks of a start. SQLite may still create `-wal` and `-shm` beside a
/// closed database: call it as Core's user while Core runs.
pub async fn check_whatsapp_route(
    database: &std::path::Path,
    manifest: &RouteManifest,
    handover: &Handover,
) -> Result<Option<&'static str>> {
    let owner = manifest.validate()?.to_string();
    handover.validate(manifest)?;
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(database)
        .read_only(true)
        .pragma("query_only", "ON");
    let mut connection = SqliteConnection::connect_with(&options).await.map_err(db)?;
    let mut tx = connection.begin().await.map_err(db)?;
    let account = manifest.account_id.as_str();
    let current: Option<String> =
        sqlx::query_scalar("SELECT owner_kind FROM whatsapp_sender_accounts WHERE account_id=?")
            .bind(account)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
    if current.as_deref() != Some("core") {
        return Ok(Some("owner_not_core"));
    }
    let skipped = skipped_in(&mut tx, manifest, &owner).await?;
    let (manifest, handover) = without(manifest, handover, &skipped);
    if let Err(error) = replay(&mut tx, &manifest, &owner).await {
        return match error {
            StoreError::Conflict | StoreError::NotFound => Ok(Some("manifest_conflict")),
            error => Err(error),
        };
    }
    if !handover_cut_matches_in(&mut tx, account, &handover)
        .await
        .map_err(runtime)?
    {
        return Ok(Some("handover_changed"));
    }
    match enroll_manifest_policies_in(&mut tx, &manifest, false).await {
        Ok(_) => Ok(None),
        Err(EnrollFailure::Refused(reason)) => Ok(Some(reason)),
        Err(EnrollFailure::Store(error)) => Err(error),
    }
}

/// Enrollment's own steps on the read-only connection. Rows that match write
/// nothing; a row that would have to be written ends in `Unavailable`.
async fn replay(tx: &mut SqliteConnection, manifest: &RouteManifest, owner: &str) -> Result<()> {
    let account = manifest.account_id.as_str();
    pin_change(tx, manifest).await?;
    for binding in &manifest.bindings {
        enroll_binding(tx, account, owner, binding).await?;
        enroll_aliases(tx, binding).await?;
        enroll_egress(tx, account, owner, binding).await?;
    }
    Ok(())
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

async fn take_route(tx: &mut SqliteConnection, account_id: &str) -> Result<SwitchOutcome> {
    let row = sqlx::query(
        "SELECT s.owner_kind,s.peer_grant_id,t.session_epoch FROM whatsapp_sender_accounts s
         JOIN whatsapp_transport_accounts t USING(account_id) WHERE s.account_id=?",
    )
    .bind(account_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?
    .ok_or(StoreError::NotFound)?;
    match row.get::<&str, _>("owner_kind") {
        "core" => return Ok(SwitchOutcome::Unchanged),
        "legacy" => {}
        _ => return Ok(SwitchOutcome::Refused { reason: "disabled" }),
    }
    if row.get::<Option<String>, _>("peer_grant_id").is_some() {
        return Ok(SwitchOutcome::Refused {
            reason: "peer_connected",
        });
    }
    if let Some(reason) = precondition(tx, account_id).await? {
        return Ok(SwitchOutcome::Refused { reason });
    }
    let epoch = epoch_after(row.get::<&str, _>("session_epoch"))?;
    let moved = sqlx::query(
        "UPDATE whatsapp_sender_accounts SET owner_kind='core',state='inactive'
         WHERE account_id=? AND owner_kind='legacy' AND peer_grant_id IS NULL",
    )
    .bind(account_id)
    .execute(&mut *tx)
    .await
    .map_err(db)?
    .rows_affected();
    if moved != 1 {
        return Err(StoreError::Conflict);
    }
    // A fresh epoch fences every earlier session.
    sqlx::query(
        "UPDATE whatsapp_transport_accounts SET enabled=1,session_active=0,session_epoch=?
         WHERE account_id=?",
    )
    .bind(&epoch)
    .bind(account_id)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    let unsettled_ingress = scalar(
        tx,
        "SELECT count(*) FROM whatsapp_ingress_events e
         JOIN whatsapp_ingress_bindings b USING(binding_id)
         WHERE b.account_id=? AND e.state IN ('reserved','held')",
        account_id,
    )
    .await?;
    Ok(SwitchOutcome::Switched {
        transport_epoch: epoch.parse().map_err(|_| StoreError::Unavailable)?,
        unsettled_ingress,
    })
}

/// The reason Core must not take the account now, if any.
async fn precondition(tx: &mut SqliteConnection, account: &str) -> Result<Option<&'static str>> {
    // An earlier reply may still be written. Wait for its outcome.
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
    Ok(None)
}
