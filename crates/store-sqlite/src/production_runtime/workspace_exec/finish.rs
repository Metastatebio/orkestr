use super::*;

impl Store {
    /// Trusted owned-child kill/reap evidence is required before this call. The
    /// exact Core-issued parent control authenticates acknowledgement, never launch.
    pub async fn acknowledge_workspace_exec_cancel(
        &self,
        credential: &str,
        launch: &ConsumedWorkspaceExec,
        control: &ProviderAdmission,
    ) -> Result<WorkspaceExecReceipt> {
        let checked_workspace = if control.run.purpose == AdmissionPurpose::Execution {
            Some(launch.profile.workspace.check_before_writer(self).await?)
        } else {
            None
        };
        let store = checked_workspace.as_deref().unwrap_or(self);
        let mut tx = store.begin_writer().await?;
        authority::credential(store, credential)?;
        let parent_row = store.production_authorized_run(&mut tx, control).await?;
        if control.run.purpose != AdmissionPurpose::CancellationAcknowledgement
            || parent_row.get::<&str, _>("state") != "cancel_requested"
            || control.run.run_id != launch.parent.run.run_id
            || !launch.spawn_spent.load(Ordering::Acquire)
        {
            return Err(RuntimeStoreError::Fenced);
        }
        // Authenticate the original issued envelope despite the new cancel fence;
        // immutable scope/session identity must still match the original launch.
        super::super::leases::authenticate(&mut tx, &parent_row, &launch.parent).await?;
        let row = load(
            store,
            &mut tx,
            launch.id(),
            &launch.parent,
            &launch.context_id,
            &launch.incarnation,
            &launch.profile,
        )
        .await?;
        if row.get::<&str, _>("source_digest") != launch.source_digest()
            || row.get::<i64, _>("expires_at_ms") != launch.expires_at_ms
        {
            return Err(RuntimeStoreError::Conflict);
        }
        let result = match row.get::<&str, _>("state") {
            "delivery_unknown" => {
                let row = sqlx::query("UPDATE workspace_exec_delegations SET state='cancelled',revision=revision+1 WHERE id=? AND state='delivery_unknown' RETURNING *")
                    .bind(launch.id().to_string()).fetch_one(&mut *tx).await.map_err(db)?;
                receipt(&row)?
            }
            "cancelled" => receipt(&row)?,
            _ => return Err(RuntimeStoreError::Conflict),
        };
        tx.commit().await.map_err(db)?;
        Ok(result)
    }
}
