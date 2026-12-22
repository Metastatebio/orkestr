//! Provider-reported model metadata, separate from canonical run transitions.
use super::*;
use crate::runtime::ledger::hash;
use orkestr_v2_contracts::ExecutionModelObservation;

impl Store {
    /// The exact issued provider envelope authenticates this metadata. It grants
    /// no dispatch, cancellation, acceptance, native continuity or cleanup proof.
    pub async fn observe_provider_model(
        &self,
        provider: &ProviderAdmission,
        observation: &ExecutionModelObservation,
        request_key: &str,
    ) -> Result<()> {
        if !observation.is_valid() {
            return Err(RuntimeStoreError::InvalidInput);
        }
        self.record_model_evidence(provider, Some(observation), request_key)
            .await
    }

    /// Clear a superseded Codex attempt's published evidence through its last
    /// observation. Runtime drains this update before publishing any evidence
    /// from the next attempt. Repeating the clear leaves newer evidence intact.
    pub async fn clear_provider_model_evidence(
        &self,
        provider: &ProviderAdmission,
        request_key: &str,
    ) -> Result<()> {
        if provider.binding.provider_kind != ProviderKind::Codex {
            return Err(RuntimeStoreError::InvalidInput);
        }
        self.record_model_evidence(provider, None, request_key)
            .await
    }

    async fn record_model_evidence(
        &self,
        provider: &ProviderAdmission,
        observation: Option<&ExecutionModelObservation>,
        request_key: &str,
    ) -> Result<()> {
        if request_key.is_empty()
            || request_key.len() > 128
            || !request_key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
            || provider.run.purpose != AdmissionPurpose::Execution
        {
            return Err(RuntimeStoreError::InvalidInput);
        }
        let context = self.context()?;
        if provider.run.owner_id != context.owner {
            return Err(RuntimeStoreError::Unauthorized);
        }
        #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
        let workspace = self.check_binding_before_writer(&provider.binding).await?;
        #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
        let store = &*workspace;
        #[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
        let store = self;
        let mut tx = store.begin_writer().await?;
        context.authenticate(&mut tx).await?;
        let row =
            sqlx::query("SELECT * FROM production_runs WHERE id=? AND owner_id=? AND context_id=?")
                .bind(provider.run.run_id.to_string())
                .bind(context.owner.to_string())
                .bind(&context.id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db)?
                .ok_or(RuntimeStoreError::NotFound)?;
        super::leases::authenticate(&mut tx, &row, provider).await?;
        let run_id = provider.run.run_id.to_string();
        let prior: Option<(String, i64)> = sqlx::query_as(
            "SELECT semantic_digest,sequence FROM production_run_models WHERE run_id=? AND request_key=?",
        )
        .bind(&run_id)
        .bind(request_key)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let digest = observation.map(|value| observation_digest(provider, value, request_key));
        match (&prior, &digest) {
            (Some((prior, _)), Some(digest)) => {
                return if prior == digest {
                    Ok(())
                } else {
                    Err(RuntimeStoreError::Conflict)
                };
            }
            (None, None) => return Ok(()),
            _ => {}
        }
        let row = store.production_authorized_run(&mut tx, provider).await?;
        if !matches!(row.get::<&str, _>("state"), "starting" | "running") {
            return Err(RuntimeStoreError::Fenced);
        }
        store.require_observed_native(&mut tx, provider).await?;
        if let Some((observation, digest)) = observation.zip(digest) {
            let last_sequence: i64 = sqlx::query_scalar(
                "SELECT COALESCE(MAX(sequence), 0) FROM production_run_models WHERE run_id=?",
            )
            .bind(&run_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
            if last_sequence >= 64 {
                return Err(RuntimeStoreError::InvalidInput);
            }
            let observed_at = now(&mut tx).await?;
            sqlx::query("INSERT INTO production_run_models(id,run_id,source,model,request_key,semantic_digest,sequence,observed_at_ms,reasoning_effort) VALUES(?,?,?,?,?,?,?,?,?)")
                .bind(Uuid::new_v4().to_string()).bind(&run_id).bind(observation.source_name())
                .bind(&observation.model).bind(request_key).bind(digest).bind(last_sequence+1).bind(observed_at)
                .bind(&observation.reasoning_effort)
                .execute(&mut *tx).await.map_err(db)?;
        } else if let Some((_, through)) = prior {
            sqlx::query("DELETE FROM production_run_models WHERE run_id=? AND sequence<=?")
                .bind(&run_id)
                .bind(through)
                .execute(&mut *tx)
                .await
                .map_err(db)?;
            sqlx::query(
                "UPDATE execution_revisions SET revision=revision+1 WHERE conversation_id=?",
            )
            .bind(row.get::<&str, _>("conversation_id"))
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        }
        tx.commit().await.map_err(db)?;
        Ok(())
    }
}

fn observation_digest(
    provider: &ProviderAdmission,
    observation: &ExecutionModelObservation,
    request_key: &str,
) -> String {
    let digest = hash(
        "production-model-evidence-v1",
        &[
            &provider.run.run_id.to_string(),
            &provider.run.session_id.to_string(),
            &provider.run.lease_generation.to_string(),
            &provider.run.dispatch_fence.to_string(),
            observation.source_name(),
            &observation.model,
            request_key,
        ],
    );
    // Preserve pre-effort replay identities and bind effort when reported.
    match observation.reasoning_effort.as_deref() {
        Some(effort) => hash("production-model-effort-evidence-v1", &[&digest, effort]),
        None => digest,
    }
}
