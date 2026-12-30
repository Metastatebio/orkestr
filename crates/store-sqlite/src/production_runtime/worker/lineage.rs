use super::*;
use crate::production_runtime::dispatch_authority::RunAuthorityCheck;
use sqlx::sqlite::SqliteRow;

impl Store {
    pub(in crate::production_runtime) async fn worker_lineage_in(
        &self,
        conn: &mut SqliteConnection,
        run: &SqliteRow,
        check: RunAuthorityCheck,
    ) -> Result<()> {
        let acknowledging_cancel = run.get::<&str, _>("state") == "cancel_requested";
        let d=sqlx::query("SELECT * FROM worker_provider_delegations WHERE id=? AND admitted_run_id=? AND state='admitted'")
            .bind(run.get::<&str,_>("worker_delegation_id")).bind(run.get::<&str,_>("id"))
            .fetch_optional(&mut *conn).await.map_err(db)?.ok_or(RuntimeStoreError::Fenced)?;
        if d.get::<&str, _>("worker_session_id") != run.get::<&str, _>("session_id")
            || d.get::<&str, _>("parent_session_id") != run.get::<&str, _>("parent_session_id")
            || d.get::<&str, _>("source_message_id") != run.get::<&str, _>("message_id")
            || d.get::<&str, _>("source_event_id") != run.get::<&str, _>("event_id")
            || (!acknowledging_cancel
                && d.get::<i64, _>("expires_at_ms") < run.get::<i64, _>("lease_deadline_ms"))
        {
            return Err(RuntimeStoreError::Fenced);
        }
        // This delegation still identifies the exact child and live parent.
        // Its execution expiry does not time the separate stop acknowledgement.
        if !acknowledging_cancel && d.get::<i64, _>("expires_at_ms") <= now(conn).await? {
            return Err(RuntimeStoreError::Expired);
        }
        self.worker_delegation_parent_in(
            conn,
            &d,
            run.get::<&str, _>("dispatch_state") == "delivery_unknown",
            check,
        )
        .await
    }
    async fn worker_delegation_parent_in(
        &self,
        conn: &mut SqliteConnection,
        d: &SqliteRow,
        retained: bool,
        check: RunAuthorityCheck,
    ) -> Result<()> {
        let c = self.context()?;
        if d.get::<&str, _>("owner_id") != c.owner.to_string()
            || d.get::<&str, _>("context_id") != c.id
            || d.get::<&str, _>("incarnation_id") != c.incarnation
        {
            return Err(RuntimeStoreError::Fenced);
        }
        let parent=sqlx::query("SELECT * FROM production_runs WHERE id=? AND context_id=? AND incarnation_id=? AND owner_id=? AND conversation_id=? AND role='deep' AND dispatch_state='delivery_unknown'")
            .bind(d.get::<&str,_>("parent_run_id")).bind(&c.id).bind(&c.incarnation).bind(c.owner.to_string()).bind(d.get::<&str,_>("conversation_id"))
            .fetch_optional(&mut *conn).await.map_err(db)?.ok_or(RuntimeStoreError::Fenced)?;
        for (parent_field, delegation_field) in [
            ("binding_generation", "parent_binding_generation"),
            ("lease_generation", "parent_lease_generation"),
            ("dispatch_fence", "parent_dispatch_fence"),
            ("lease_deadline_ms", "parent_deadline_ms"),
        ] {
            if parent.get::<i64, _>(parent_field) != d.get::<i64, _>(delegation_field) {
                return Err(RuntimeStoreError::Fenced);
            }
        }
        if parent.get::<&str, _>("session_id") != d.get::<&str, _>("parent_session_id")
            || parent.get::<&str, _>("message_id") != d.get::<&str, _>("source_message_id")
            || parent.get::<&str, _>("event_id") != d.get::<&str, _>("source_event_id")
        {
            return Err(RuntimeStoreError::Fenced);
        }
        if retained && parent.get::<&str, _>("state") == "awaiting_acceptance" {
            return self.worker_proposal_parent_in(conn, &parent, check).await;
        }
        if parent.get::<&str, _>("state") != "running" {
            return Err(RuntimeStoreError::Fenced);
        }
        let canonical = super::super::admission::envelope(&parent)?;
        Box::pin(self.production_authorized_run_checked(conn, &canonical, check)).await?;
        Ok(())
    }
}
