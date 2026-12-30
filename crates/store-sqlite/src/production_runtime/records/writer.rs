//! Core's single SQLite writer for production operations.
use super::*;

impl Store {
    /// `BEGIN IMMEDIATE`.
    pub(crate) async fn begin_writer(&self) -> Result<sqlx::Transaction<'static, sqlx::Sqlite>> {
        self.pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|error| {
                crate::store_diagnostics::unavailable(
                    &error,
                    concat!(module_path!(), "::begin_writer"),
                );
                RuntimeStoreError::Unavailable
            })
    }
}
