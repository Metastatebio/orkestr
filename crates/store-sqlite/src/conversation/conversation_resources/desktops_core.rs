//! Leases Core issues itself for desks the host routes to Core. Same rows, fences and desk
//! reservations as brokered leases; the lease id starts with `core:` and Core owns expiry,
//! idle release and the fencing version.

// A Core lease ends in four ways: the holder releases it, it passes its expiry, nobody
// heartbeats it for the idle window (released the next time anyone asks for the desk or the
// holder heartbeats), or a newer lease takes the desk after one of those. Every later call with
// the old token is refused because the row it names is no longer active.

use super::desktop_sharing::shared;
use super::desktops::{
    binding, fence_hash, lease_of, lease_row, CoreLease, DesktopCaller, DesktopFence, LeaseSource,
    PreparedAcquire,
};
use super::{now_ms, unavailable, ResourceError, Result};
use crate::Store;
use orkestr_v2_contracts::*;
use sqlx::Row;

const CORE_PREFIX: &str = "core:%";

impl Store {
    /// Ends the owner's active Core lease on `slug` (held by any conversation) whose last
    /// heartbeat is older than `idle_before_ms`. True when a lease ended. Only a caller whose
    /// binding reaches the desk may do this (`desktop_binding_required`, `desktop_not_granted`).
    /// A brokered lease is never touched: the older runtime decides those.
    pub async fn release_idle_core_desktop_lease(
        &self,
        caller: DesktopCaller<'_>,
        conversation: &ConversationId,
        slug: &str,
        idle_before_ms: i64,
    ) -> Result<bool> {
        if !desktop_slug_valid(slug) {
            return Err(ResourceError::Invalid);
        }
        let (mut tx, owner) = self.desktop_scope(caller, conversation, true).await?;
        let reach = binding(&mut tx, conversation)
            .await?
            .ok_or(ResourceError::Conflict("desktop_binding_required"))?;
        if !reach.desktop_slugs.iter().any(|s| s == slug) && !shared(&mut tx, &owner).await? {
            return Err(ResourceError::Conflict("desktop_not_granted"));
        }
        let now = now_ms();
        let idle = sqlx::query(
            "SELECT row_sequence,conversation_id FROM desktop_leases
             WHERE owner_id=? AND desktop_slug=? AND state='active' AND v1_lease_id LIKE ? AND heartbeat_at_ms<?",
        )
        .bind(owner.to_string())
        .bind(slug)
        .bind(CORE_PREFIX)
        .bind(idle_before_ms)
        .fetch_optional(&mut *tx)
        .await
        .map_err(unavailable)?;
        let Some(idle) = idle else {
            tx.commit().await.map_err(unavailable)?;
            return Ok(false);
        };
        sqlx::query("UPDATE desktop_leases SET state='lost',ended_at_ms=?,end_reason='idle_released' WHERE row_sequence=? AND state='active'")
            .bind(now)
            .bind(idle.get::<i64, _>("row_sequence"))
            .execute(&mut *tx)
            .await
            .map_err(unavailable)?;
        // The silent holder's step is over: its task ends like after any ended lease.
        let holder = uuid::Uuid::parse_str(idle.get::<String, _>("conversation_id").as_str())
            .map(ConversationId)
            .map_err(unavailable)?;
        super::desktop_reservations::release_touch(&mut tx, &owner, &holder, slug, now).await?;
        tx.commit().await.map_err(unavailable)?;
        Ok(true)
    }

    /// Records a lease Core issued. Its fencing version is one past every version recorded for
    /// the desk and past the lease's fence floor. Binding, sharing and desk reservations are
    /// checked as for a brokered lease.
    pub async fn record_core_desktop_acquired(
        &self,
        caller: DesktopCaller<'_>,
        conversation: &ConversationId,
        prepared: &PreparedAcquire,
        slug: &str,
        lease: CoreLease<'_>,
        ttl_ms: u64,
    ) -> Result<DesktopLeaseGranted> {
        if !lease.lease_id.starts_with("core:") || lease.fence_floor < 0 {
            return Err(ResourceError::Invalid);
        }
        self.record_lease(
            caller,
            conversation,
            prepared,
            slug,
            LeaseSource::Core(lease),
            ttl_ms,
        )
        .await
    }

    /// The highest fencing version recorded for each desk, from either authority, and whether a
    /// Core lease is active on it. The host writes these as the fence floor when desks leave
    /// Core, so the older runtime starts above them. Owner credential only.
    pub async fn desktop_fences(
        &self,
        credential: &str,
        owner: &OwnerId,
    ) -> Result<Vec<(String, i64, bool)>> {
        let mut tx = self.owner_only_scope(credential, owner, false).await?;
        let rows = sqlx::query(
            "SELECT desktop_slug,max(fencing_version) AS highest,
                    max(state='active' AND v1_lease_id LIKE 'core:%') AS core_active
             FROM desktop_leases GROUP BY desktop_slug ORDER BY desktop_slug",
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(unavailable)?;
        tx.commit().await.map_err(unavailable)?;
        Ok(rows
            .iter()
            .map(|row| {
                (
                    row.get::<String, _>("desktop_slug"),
                    row.get::<i64, _>("highest"),
                    row.get::<i64, _>("core_active") == 1,
                )
            })
            .collect())
    }

    /// The live Core lease on `slug` whose token is `fencing_token`, for a process that holds
    /// the token but no grant (a held desk tool's child). The token is the proof: it is
    /// 256 random bits shown only to the lease's acquirer.
    pub async fn core_desktop_lease_by_token(
        &self,
        slug: &str,
        fencing_token: &str,
        idle_before_ms: i64,
    ) -> Result<DesktopLeaseView> {
        if !desktop_slug_valid(slug) || !fencing_token_valid(fencing_token) {
            return Err(ResourceError::Invalid);
        }
        let row = sqlx::query(
            "SELECT * FROM desktop_leases WHERE desktop_slug=? AND state='active' AND token_hash=?
             AND v1_lease_id LIKE ? AND expires_at_ms>? AND heartbeat_at_ms>=?",
        )
        .bind(slug)
        .bind(fence_hash(fencing_token))
        .bind(CORE_PREFIX)
        .bind(now_ms())
        .bind(idle_before_ms)
        .fetch_optional(&self.pool)
        .await
        .map_err(unavailable)?
        .ok_or(ResourceError::Conflict("desktop_lease_not_live"))?;
        lease_of(&row)
    }

    /// Heartbeat of a Core lease, optionally moving its expiry to `extend_ttl_ms` from now. A
    /// lease past its expiry or idle since `idle_before_ms` ends as lost instead and the call is
    /// refused with `desktop_lease_lost`.
    pub async fn core_desktop_heartbeat(
        &self,
        caller: DesktopCaller<'_>,
        conversation: &ConversationId,
        fence: &DesktopFence,
        idle_before_ms: i64,
        extend_ttl_ms: Option<u64>,
    ) -> Result<DesktopLeaseView> {
        if !fence.v1_lease_id.starts_with("core:") {
            return Err(ResourceError::Invalid);
        }
        let (mut tx, owner) = self.desktop_scope(caller, conversation, true).await?;
        let now = now_ms();
        let row = sqlx::query(
            "SELECT expires_at_ms,heartbeat_at_ms,desktop_slug FROM desktop_leases
             WHERE row_sequence=? AND conversation_id=? AND state='active' AND token_hash=?",
        )
        .bind(fence.row)
        .bind(conversation.to_string())
        .bind(&fence.token_hash)
        .fetch_optional(&mut *tx)
        .await
        .map_err(unavailable)?
        .ok_or(ResourceError::Conflict("desktop_fence_rejected"))?;
        let ended = if row.get::<i64, _>("expires_at_ms") <= now {
            Some("expired")
        } else if row.get::<i64, _>("heartbeat_at_ms") < idle_before_ms {
            Some("idle_released")
        } else {
            None
        };
        if let Some(reason) = ended {
            sqlx::query("UPDATE desktop_leases SET state='lost',ended_at_ms=?,end_reason=? WHERE row_sequence=? AND state='active'")
                .bind(now).bind(reason).bind(fence.row)
                .execute(&mut *tx).await.map_err(unavailable)?;
            super::desktop_reservations::release_touch(
                &mut tx,
                &owner,
                conversation,
                row.get::<String, _>("desktop_slug").as_str(),
                now,
            )
            .await?;
            tx.commit().await.map_err(unavailable)?;
            return Err(ResourceError::Conflict("desktop_lease_lost"));
        }
        let expires_ms = extend_ttl_ms.map(|ttl| now.saturating_add(ttl as i64));
        let changed = sqlx::query(
            "UPDATE desktop_leases SET heartbeat_at_ms=?,
                expires_at_ms=coalesce(?,expires_at_ms),
                expires_at=CASE WHEN ? IS NULL THEN expires_at
                    ELSE strftime('%Y-%m-%dT%H:%M:%fZ',?/1000.0,'unixepoch') END
             WHERE row_sequence=? AND conversation_id=? AND state='active' AND token_hash=?",
        )
        .bind(now)
        .bind(expires_ms)
        .bind(expires_ms)
        .bind(expires_ms)
        .bind(fence.row)
        .bind(conversation.to_string())
        .bind(&fence.token_hash)
        .execute(&mut *tx)
        .await
        .map_err(unavailable)?
        .rows_affected();
        if changed != 1 {
            return Err(ResourceError::Conflict("desktop_fence_rejected"));
        }
        let lease = lease_row(&mut tx, fence.row).await?;
        // A step that keeps its lease longer keeps the chat's existing task with it.
        if let Some(until) = expires_ms {
            super::desktop_reservations::touch(
                &mut tx,
                &owner,
                conversation,
                &lease.desktop_slug,
                now,
                until,
            )
            .await?;
        }
        tx.commit().await.map_err(unavailable)?;
        Ok(lease)
    }

    /// The conversation's live Core lease on `slug` for this token: active, not expired and
    /// heartbeated since `idle_before_ms`. Anything else is refused (the view proxy's check).
    pub async fn core_desktop_lease_live(
        &self,
        caller: DesktopCaller<'_>,
        conversation: &ConversationId,
        slug: &str,
        fencing_token: &str,
        idle_before_ms: i64,
    ) -> Result<DesktopLeaseView> {
        if !desktop_slug_valid(slug) || !fencing_token_valid(fencing_token) {
            return Err(ResourceError::Invalid);
        }
        let (mut tx, _) = self.desktop_scope(caller, conversation, false).await?;
        let row = sqlx::query(
            "SELECT * FROM desktop_leases WHERE conversation_id=? AND desktop_slug=? AND state='active'
             AND token_hash=? AND v1_lease_id LIKE ? AND expires_at_ms>? AND heartbeat_at_ms>=?",
        )
        .bind(conversation.to_string())
        .bind(slug)
        .bind(fence_hash(fencing_token))
        .bind(CORE_PREFIX)
        .bind(now_ms())
        .bind(idle_before_ms)
        .fetch_optional(&mut *tx)
        .await
        .map_err(unavailable)?
        .ok_or(ResourceError::Conflict("desktop_lease_not_live"))?;
        let lease = lease_of(&row)?;
        tx.commit().await.map_err(unavailable)?;
        Ok(lease)
    }
}
