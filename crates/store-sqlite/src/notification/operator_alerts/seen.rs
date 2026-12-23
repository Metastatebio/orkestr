//! The owner's "seen up to here" mark of the alert inbox. It is one more
//! forward-only read mark beside those of the chats.
use super::WriteError;
use crate::*;

const ENTRY: &str = "inbox:alerts";

pub(super) async fn read(tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>, owner: &str) -> Result<i64> {
    sqlx::query_scalar(
        "SELECT coalesce(max(marker),0) FROM sidebar_read_marks WHERE owner_id=? AND entry_key=?",
    )
    .bind(owner)
    .bind(ENTRY)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)
}

impl Store {
    /// Moves the mark forward, never past now; returns the stored mark.
    pub async fn mark_operator_alerts_seen(
        &self,
        browser: &str,
        seen_ms: i64,
    ) -> std::result::Result<i64, WriteError> {
        if seen_ms < 0 {
            return Err(StoreError::Invalid.into());
        }
        let now = crate::conversation_resources::now_ms();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let owner: String = sqlx::query_scalar(
            "SELECT owner_id FROM auth_sessions WHERE token_hash=? AND kind='browser' AND expires_at>unixepoch()",
        )
        .bind(digest(browser))
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
        .ok_or(WriteError::Unauthorized)?;
        sqlx::query(
            "INSERT INTO sidebar_read_marks(owner_id,entry_key,marker,updated_at_ms) VALUES(?,?,?,?)
             ON CONFLICT(owner_id,entry_key) DO UPDATE SET marker=excluded.marker,updated_at_ms=excluded.updated_at_ms
             WHERE excluded.marker>sidebar_read_marks.marker",
        )
        .bind(&owner)
        .bind(ENTRY)
        // An alert may be stamped up to a minute ahead of this clock.
        .bind(seen_ms.min(now + 60_000))
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        let stored = read(&mut tx, &owner).await?;
        tx.commit().await.map_err(db)?;
        Ok(stored)
    }
}
