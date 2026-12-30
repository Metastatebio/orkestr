//! The project row of a session, kept current for the previous release only.
//!
//! This release never reads these rows. The previous one opens a chat that has a
//! project only when the row of the chat's session names the supervisor that
//! opened the session last. Without this write, going back would lock such a chat
//! out. It can go once no way back leads to a release that reads the rows.
use super::*;

impl Store {
    pub(super) async fn keep_project_row(
        &self,
        tx: &mut SqliteConnection,
        binding: &Binding,
    ) -> Result<()> {
        // Upgrade fixtures open a session on a schema without these tables.
        #[cfg(test)]
        {
            let present: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM sqlite_master WHERE name='workspace_session_projects'",
            )
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
            if present == 0 {
                return Ok(());
            }
        }
        let c = self.context()?;
        sqlx::query("INSERT INTO workspace_session_projects(session_id,project_id,generation,context_id,incarnation_id) SELECT ?,id,generation,?,? FROM workspace_projects WHERE owner_id=? AND conversation_id=? AND active=1 ON CONFLICT(session_id) DO UPDATE SET context_id=excluded.context_id,incarnation_id=excluded.incarnation_id")
            .bind(binding.session_id.to_string()).bind(&c.id).bind(&c.incarnation)
            .bind(c.owner.to_string()).bind(binding.conversation_id.to_string())
            .execute(tx).await.map_err(db)?;
        Ok(())
    }
}
