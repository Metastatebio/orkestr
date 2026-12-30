//! The supervisor's own credential, and the project check its writes start with.
use super::*;
use orkestr_v2_contracts::{ConversationId, RunId};

impl Store {
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    pub(in crate::production_runtime) async fn check_run_workspace_before_writer(
        &self,
        run: &RunId,
    ) -> Result<WorkspacePreflight> {
        let c = self.context()?;
        let conversation: String = sqlx::query_scalar(
            "SELECT conversation_id FROM production_runs WHERE id=? AND owner_id=? AND context_id=?",
        )
        .bind(run.to_string())
        .bind(c.owner.to_string())
        .bind(&c.id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?
        .ok_or(RuntimeStoreError::NotFound)?;
        let conversation = ConversationId(conversation.parse().map_err(db)?);
        self.check_workspace_before_writer(&c.owner, &conversation, None)
            .await
    }

    pub(crate) fn supervisor_credential(&self, credential: &str) -> Result<()> {
        if credential.len() != 64
            || !credential.bytes().all(|b| b.is_ascii_hexdigit())
            || crate::digest(credential) != self.context()?.token_hash
        {
            return Err(RuntimeStoreError::Unauthorized);
        }
        Ok(())
    }
}
