//! The owner's side of desk reservations: the inventory with the holding
//! conversations, the owner's viewing window when a link is opened, and
//! freeing a desk. Owner session only; a chat's desktop grant cannot reach it.
use super::desktop_reservations::{desk_reservations, sweep, view_of, write_claim, Claim, SELECT};
use super::{now_ms, owned, unavailable, ResourceError, Result};
use crate::Store;
use orkestr_v2_contracts::*;

impl Store {
    /// The owner's inventory: every reservation that still holds, with the
    /// holding conversation's id.
    pub async fn owner_desktop_reservations(
        &self,
        credential: &str,
        owner: &OwnerId,
    ) -> Result<Vec<DesktopReservationView>> {
        let mut tx = self.owner_only_scope(credential, owner, false).await?;
        let rows = sqlx::query(&format!(
            "{SELECT} WHERE r.owner_id=? AND r.until_ms>? ORDER BY r.desktop_slug,r.kind LIMIT 1000"
        ))
        .bind(owner.to_string())
        .bind(now_ms())
        .fetch_all(&mut *tx)
        .await
        .map_err(unavailable)?;
        let reservations = rows
            .iter()
            .map(|row| view_of(row, None, true))
            .collect::<Result<Vec<_>>>()?;
        tx.commit().await.map_err(unavailable)?;
        Ok(reservations)
    }

    /// The owner opened the desk's view, for [`DESK_VIEWER_DEFAULT_MS`]. An open
    /// window is only ever extended, and the task of the chat that holds the desk
    /// lasts as long, so that chat keeps working there. Opened from a chat
    /// (`watching`), that chat gets such a task on a desk nobody holds.
    pub async fn record_owner_viewer(
        &self,
        credential: &str,
        owner: &OwnerId,
        slug: &str,
        watching: Option<&ConversationId>,
    ) -> Result<DesktopReservationView> {
        if !desktop_slug_valid(slug) {
            return Err(ResourceError::Invalid);
        }
        let mut tx = self.owner_only_scope(credential, owner, true).await?;
        let now = now_ms();
        let until = now + DESK_VIEWER_DEFAULT_MS;
        sweep(&mut tx, owner, now).await?;
        let before: Option<(i64, i64)> = sqlx::query_as(
            "SELECT since_ms,until_ms FROM desktop_reservations WHERE owner_id=? AND desktop_slug=? AND kind='owner_viewer'",
        )
        .bind(owner.to_string())
        .bind(slug)
        .fetch_optional(&mut *tx)
        .await
        .map_err(unavailable)?;
        let (since, until) = before.map_or((now, until), |(since, open)| (since, open.max(until)));
        sqlx::query("DELETE FROM desktop_reservations WHERE owner_id=? AND desktop_slug=? AND kind='owner_viewer'")
            .bind(owner.to_string())
            .bind(slug)
            .execute(&mut *tx)
            .await
            .map_err(unavailable)?;
        sqlx::query("INSERT INTO desktop_reservations(owner_id,desktop_slug,kind,conversation_id,since_ms,until_ms,updated_at_ms) VALUES(?,?,'owner_viewer',NULL,?,?,?)")
            .bind(owner.to_string())
            .bind(slug)
            .bind(since)
            .bind(until)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(unavailable)?;
        // The chat whose task holds the desk goes on working while the owner watches: its task lasts
        // as long as the window. The window's end counts as an explicit reserve, so the release of
        // its next step does not cut it back to 10 minutes.
        sqlx::query("UPDATE desktop_reservations SET until_ms=MAX(until_ms,?),reserved_until_ms=MAX(COALESCE(reserved_until_ms,0),?),updated_at_ms=? WHERE owner_id=? AND desktop_slug=? AND kind='task'")
            .bind(until)
            .bind(until)
            .bind(now)
            .bind(owner.to_string())
            .bind(slug)
            .execute(&mut *tx)
            .await
            .map_err(unavailable)?;
        if let Some(conversation) = watching {
            owned(&mut tx, owner, conversation).await?;
            let found = desk_reservations(&mut tx, owner, slug, conversation, now).await?;
            if found.claim.is_none() {
                let claim = Claim {
                    conversation,
                    kind: DesktopReservationKind::Task,
                    since_ms: now,
                    until_ms: until,
                    reserved_until_ms: Some(until),
                };
                write_claim(&mut tx, owner, slug, claim, now).await?;
            }
        }
        tx.commit().await.map_err(unavailable)?;
        Ok(DesktopReservationView {
            desk: slug.to_owned(),
            kind: DesktopReservationKind::OwnerViewer,
            chat: None,
            mine: false,
            conversation_id: None,
            since_ms: since,
            until_ms: until,
            reserved_until_ms: None,
        })
    }

    /// The owner frees the desk: the chat's claim on it (a task or a handoff)
    /// ends now. The owner's own viewing window is ended separately
    /// ([`Store::end_owner_viewer`]). Returns how many claims ended.
    pub async fn clear_desktop_reservations(
        &self,
        credential: &str,
        owner: &OwnerId,
        slug: &str,
    ) -> Result<u64> {
        if !desktop_slug_valid(slug) {
            return Err(ResourceError::Invalid);
        }
        let mut tx = self.owner_only_scope(credential, owner, true).await?;
        let now = now_ms();
        sweep(&mut tx, owner, now).await?;
        let ended = sqlx::query(
            "DELETE FROM desktop_reservations WHERE owner_id=? AND desktop_slug=? AND kind IN ('task','owner_handoff')",
        )
        .bind(owner.to_string())
        .bind(slug)
        .execute(&mut *tx)
        .await
        .map_err(unavailable)?
        .rows_affected();
        tx.commit().await.map_err(unavailable)?;
        Ok(ended)
    }

    /// The owner ends viewing the desk now. Returns whether a window held.
    pub async fn end_owner_viewer(
        &self,
        credential: &str,
        owner: &OwnerId,
        slug: &str,
    ) -> Result<bool> {
        if !desktop_slug_valid(slug) {
            return Err(ResourceError::Invalid);
        }
        let mut tx = self.owner_only_scope(credential, owner, true).await?;
        let now = now_ms();
        sweep(&mut tx, owner, now).await?;
        // A task that lasted as long as the window gets the normal time between two steps.
        sqlx::query("UPDATE desktop_reservations SET until_ms=MIN(until_ms,?),reserved_until_ms=NULL,updated_at_ms=? WHERE owner_id=? AND desktop_slug=? AND kind='task' AND reserved_until_ms=(SELECT v.until_ms FROM desktop_reservations v WHERE v.owner_id=desktop_reservations.owner_id AND v.desktop_slug=desktop_reservations.desktop_slug AND v.kind='owner_viewer')")
            .bind(now + DESK_TASK_GRACE_MS)
            .bind(now)
            .bind(owner.to_string())
            .bind(slug)
            .execute(&mut *tx)
            .await
            .map_err(unavailable)?;
        let ended = sqlx::query("DELETE FROM desktop_reservations WHERE owner_id=? AND desktop_slug=? AND kind='owner_viewer'")
            .bind(owner.to_string())
            .bind(slug)
            .execute(&mut *tx)
            .await
            .map_err(unavailable)?
            .rows_affected();
        tx.commit().await.map_err(unavailable)?;
        Ok(ended > 0)
    }
}
