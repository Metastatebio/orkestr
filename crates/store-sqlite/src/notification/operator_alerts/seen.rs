//! What is new in the alert inbox. Core numbers every opening of an alert, and
//! the owner's "seen up to here" mark is one of those numbers. A late, reopened
//! or equally timed alert therefore always has a higher number than anything
//! the owner could have seen. The numbers and the mark are forward-only read
//! marks beside those of the chats.
use super::WriteError;
use crate::*;

const SEEN: &str = "inbox:alerts";
const OPENED: &str = "inbox:open:";
/// The first key after every `inbox:open:<alert id>`.
const OPENED_END: &str = "inbox:open;";

type Tx<'a> = sqlx::Transaction<'a, sqlx::Sqlite>;

async fn write(tx: &mut Tx<'_>, owner: &str, key: &str, marker: i64, now: i64) -> Result<()> {
    sqlx::query(
        "INSERT INTO sidebar_read_marks(owner_id,entry_key,marker,updated_at_ms) VALUES(?,?,?,?)
         ON CONFLICT(owner_id,entry_key) DO UPDATE SET marker=excluded.marker,updated_at_ms=excluded.updated_at_ms
         WHERE excluded.marker>sidebar_read_marks.marker",
    )
    .bind(owner)
    .bind(key)
    .bind(marker)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

/// The highest number given out so far.
async fn newest(tx: &mut Tx<'_>, owner: &str) -> Result<i64> {
    sqlx::query_scalar(
        "SELECT coalesce(max(marker),0) FROM sidebar_read_marks
         WHERE owner_id=? AND entry_key>=? AND entry_key<?",
    )
    .bind(owner)
    .bind(OPENED)
    .bind(OPENED_END)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)
}

/// Gives this opening the next number, also when the clock went back or the
/// alert with the highest number was pruned after the owner saw it.
pub(super) async fn open(tx: &mut Tx<'_>, owner: &str, alert: &str, now: i64) -> Result<()> {
    let last = newest(tx, owner).await?.max(read(tx, owner).await?);
    write(
        tx,
        owner,
        &format!("{OPENED}{alert}"),
        now.max(last + 1),
        now,
    )
    .await
}

/// Forgets the numbers of alerts that no longer exist.
pub(super) async fn prune(tx: &mut Tx<'_>, owner: &str) -> Result<()> {
    sqlx::query(
        "DELETE FROM sidebar_read_marks WHERE owner_id=?1 AND entry_key>=?2 AND entry_key<?3
           AND substr(entry_key,?4) NOT IN (SELECT id FROM operator_alerts WHERE owner_id=?1)",
    )
    .bind(owner)
    .bind(OPENED)
    .bind(OPENED_END)
    .bind(OPENED.len() as i64 + 1)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

pub(super) async fn read(tx: &mut Tx<'_>, owner: &str) -> Result<i64> {
    sqlx::query_scalar(
        "SELECT coalesce(max(marker),0) FROM sidebar_read_marks WHERE owner_id=? AND entry_key=?",
    )
    .bind(owner)
    .bind(SEEN)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)
}

impl Store {
    /// Moves the mark forward to `seen`, the `opened` of an alert the owner was
    /// shown, never past the newest opening or one that was left out. Returns the stored mark.
    pub async fn mark_operator_alerts_seen(
        &self,
        browser: &str,
        seen: i64,
    ) -> std::result::Result<i64, WriteError> {
        if seen < 0 {
            return Err(StoreError::Invalid.into());
        }
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let owner: String = sqlx::query_scalar(
            "SELECT owner_id FROM auth_sessions WHERE token_hash=? AND kind='browser' AND expires_at>unixepoch()",
        )
        .bind(digest(browser))
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
        .ok_or(WriteError::Unauthorized)?;
        // Not over an entry that was left out of the list.
        let left_out: Option<i64> = sqlx::query_scalar(&format!(
            "SELECT min(opened) FROM (SELECT * FROM ({}) LIMIT -1 OFFSET {})
             WHERE state='firing' AND opened>?2",
            super::ranked(),
            super::shown()
        ))
        .bind(&owner)
        .bind(read(&mut tx, &owner).await?)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        let newest = newest(&mut tx, &owner).await?;
        let marker = seen.min(left_out.map_or(newest, |opened| newest.min(opened - 1)));
        let now = crate::conversation_resources::now_ms();
        write(&mut tx, &owner, SEEN, marker, now).await?;
        let stored = read(&mut tx, &owner).await?;
        tx.commit().await.map_err(db)?;
        Ok(stored)
    }
}
