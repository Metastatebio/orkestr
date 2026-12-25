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
    /// window is only ever extended. Opened from a chat (`watching`), the owner
    /// watches that chat: unless another chat holds the desk, the chat's task
    /// lasts as long as the window, so it keeps working there.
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
        if let Some(conversation) = watching {
            owned(&mut tx, owner, conversation).await?;
            let found = desk_reservations(&mut tx, owner, slug, conversation, now).await?;
            // The window's end counts as an explicit reserve of the chat's
            // task, so the release of its next step does not cut it back to
            // 10 minutes while the owner still watches.
            let task = match &found.claim {
                None => Some((now, until, Some(until))),
                Some(c) if c.mine && c.kind == DesktopReservationKind::Task => Some((
                    c.since_ms,
                    c.until_ms.max(until),
                    Some(c.reserved_until_ms.unwrap_or(0).max(until)),
                )),
                Some(_) => None,
            };
            if let Some((since_ms, until_ms, reserved_until_ms)) = task {
                let claim = Claim {
                    conversation,
                    kind: DesktopReservationKind::Task,
                    since_ms,
                    until_ms,
                    reserved_until_ms,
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
