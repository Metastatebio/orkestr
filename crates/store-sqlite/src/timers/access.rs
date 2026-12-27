//! Shared error type and authenticated transaction of the timer store.
use crate::Store;
use orkestr_v2_contracts::OwnerId;
use sqlx::{Sqlite, Transaction};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryError {
    Invalid,
    Unauthorized,
    NotFound,
    Conflict,
    /// The timer's conversation is archived.
    Archived,
    /// No mail was ever copied from this mailbox.
    UnknownMailbox,
    Unavailable,
}
pub type Result<T> = std::result::Result<T, HistoryError>;
pub(crate) fn unavailable(error: impl std::any::Any) -> HistoryError {
    crate::store_diagnostics::unavailable(&error, concat!(module_path!(), "::unavailable"));
    HistoryError::Unavailable
}

impl Store {
    pub(super) async fn timer_transaction(
        &self,
        credential: &str,
        owner: &OwnerId,
        write: bool,
    ) -> Result<Transaction<'_, Sqlite>> {
        if self.authority.is_some() {
            return Err(HistoryError::Unauthorized);
        }
        let mut tx = self
            .pool
            .begin_with(if write { "BEGIN IMMEDIATE" } else { "BEGIN" })
            .await
            .map_err(unavailable)?;
        if !authorized(&mut tx, credential, owner)
            .await
            .map_err(unavailable)?
        {
            return Err(HistoryError::Unauthorized);
        }
        Ok(tx)
    }
}

/// Call inside the transaction before reading timer rows.
/// BEGIN IMMEDIATE serializes writes with credential revocation.
async fn authorized(
    tx: &mut Transaction<'_, Sqlite>,
    token: &str,
    owner: &OwnerId,
) -> std::result::Result<bool, sqlx::Error> {
    if token.is_empty() || token.len() > 1024 {
        return Ok(false);
    }
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM auth_sessions WHERE token_hash=? AND owner_id=? AND expires_at>unixepoch()",
    )
    .bind(crate::digest(token))
    .bind(owner.to_string())
    .fetch_one(&mut **tx)
    .await?;
    Ok(count == 1)
}
