//! Durable timers and the authenticated transaction they share.
mod auth;
pub mod timers;

use crate::Store;
use orkestr_v2_contracts::OwnerId;
use sqlx::{Sqlite, Transaction};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryError {
    Invalid,
    Unauthorized,
    NotFound,
    Conflict,
    Unavailable,
}
pub type Result<T> = std::result::Result<T, HistoryError>;
pub(crate) fn unavailable(error: impl std::any::Any) -> HistoryError {
    crate::store_diagnostics::unavailable(&error, concat!(module_path!(), "::unavailable"));
    HistoryError::Unavailable
}

impl Store {
    async fn history_transaction(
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
        if !auth::authorized(&mut tx, credential, owner)
            .await
            .map_err(unavailable)?
        {
            return Err(HistoryError::Unauthorized);
        }
        Ok(tx)
    }
}
