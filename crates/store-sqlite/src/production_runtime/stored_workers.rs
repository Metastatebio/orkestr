//! Rows of Workers as an earlier release wrote them. Orkestr starts no Workers
//! any more; tests use these rows to prove that stored ones stay readable and
//! that a start, a Stop and a resume still settle them.
use super::*;
use crate::runtime::ledger::{hash, secret};
use orkestr_v2_contracts::RunId;
use sqlx::sqlite::SqliteRow;

async fn parent_row(store: &Store, parent: &RunId) -> Result<SqliteRow> {
    sqlx::query("SELECT * FROM production_runs WHERE id=?")
        .bind(parent.to_string())
        .fetch_one(&store.pool)
        .await
        .map_err(db)
}

/// A Worker session that was created but never confirmed by its provider.
pub async fn starting(store: &Store, parent: &RunId, key: &str) -> Result<Binding> {
    let parent = parent_row(store, parent).await?;
    let row = sqlx::query("INSERT INTO session_bindings(id,owner_id,conversation_id,role,parent_session_id,request_key,request_digest) VALUES(?,?,?,'worker',?,?,?) RETURNING *")
        .bind(Uuid::new_v4().to_string())
        .bind(parent.get::<&str, _>("owner_id"))
        .bind(parent.get::<&str, _>("conversation_id"))
        .bind(parent.get::<&str, _>("session_id"))
        .bind(key)
        .bind(hash("stored-worker-session", &[key]))
        .fetch_one(&store.pool)
        .await
        .map_err(db)?;
    crate::runtime::binding(&row)
}

/// The same session after its provider confirmed it.
pub async fn ready(store: &Store, worker: &Binding, native: &str) -> Result<Binding> {
    let c = store.context()?;
    let mut tx = store.begin_writer().await?;
    let row = sqlx::query("UPDATE session_bindings SET provider_kind=?,provider_namespace=?,native_session_id=?,state='ready',generation=generation+1 WHERE id=? AND role='worker' AND state='starting' RETURNING *")
        .bind(provider_name(c.provider)?)
        .bind(&c.namespace)
        .bind(native)
        .bind(worker.session_id.to_string())
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
    sqlx::query("INSERT INTO production_readiness(session_id,context_id,incarnation_id,protocol_version,source_event_key,evidence_digest) VALUES(?,?,?,'codex-rpc-1',?,?)")
        .bind(worker.session_id.to_string())
        .bind(&c.id)
        .bind(&c.incarnation)
        .bind(format!("ready:{}", worker.session_id))
        .bind(hash("stored-worker-ready", &[native]))
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    tx.commit().await.map_err(db)?;
    crate::runtime::binding(&row)
}

/// A Worker session its provider confirmed, in one step.
pub async fn confirmed(store: &Store, parent: &RunId, key: &str) -> Result<Binding> {
    let worker = starting(store, parent, key).await?;
    ready(store, &worker, &format!("synthetic-native-{key}")).await
}

/// Work handed to a ready Worker that never started a run.
pub async fn delegated(store: &Store, parent: &RunId, worker: &Binding, key: &str) -> Result<Uuid> {
    let parent = parent_row(store, parent).await?;
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO worker_provider_delegations(id,owner_id,conversation_id,parent_run_id,parent_session_id,context_id,incarnation_id,parent_binding_generation,parent_lease_generation,parent_dispatch_fence,parent_deadline_ms,worker_session_id,worker_binding_generation,source_message_id,source_event_id,request_key,input_digest,requested_lifetime_ms,expires_at_ms,state,grant_hash) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,30000,?,'delegated',?)")
        .bind(id.to_string())
        .bind(parent.get::<&str, _>("owner_id"))
        .bind(parent.get::<&str, _>("conversation_id"))
        .bind(parent.get::<&str, _>("id"))
        .bind(parent.get::<&str, _>("session_id"))
        .bind(parent.get::<&str, _>("context_id"))
        .bind(parent.get::<&str, _>("incarnation_id"))
        .bind(parent.get::<i64, _>("binding_generation"))
        .bind(parent.get::<i64, _>("lease_generation"))
        .bind(parent.get::<i64, _>("dispatch_fence"))
        .bind(parent.get::<i64, _>("lease_deadline_ms"))
        .bind(worker.session_id.to_string())
        .bind(i64::try_from(worker.generation).map_err(db)?)
        .bind(parent.get::<&str, _>("message_id"))
        .bind(parent.get::<&str, _>("event_id"))
        .bind(key)
        .bind(hash("stored-worker-input", &[key]))
        .bind(parent.get::<i64, _>("lease_deadline_ms"))
        .bind(hash("stored-worker-grant", &[key]))
        .execute(&store.pool)
        .await
        .map_err(db)?;
    Ok(id)
}

/// A Worker run that was created and not yet handed to its provider. The
/// ordinary dispatch, observation and Stop functions carry it further.
pub async fn admitted(
    store: &Store,
    parent: &RunId,
    worker: &Binding,
    key: &str,
) -> Result<RunAdmissionResult> {
    let delegation = delegated(store, parent, worker, key).await?;
    let c = store.context()?;
    let parent = parent_row(store, parent).await?;
    let id = Uuid::new_v4();
    let candidate = secret();
    let deadline: i64 = parent.get("lease_deadline_ms");
    let mut tx = store.begin_writer().await?;
    let row = sqlx::query("INSERT INTO production_runs(id,context_id,incarnation_id,owner_id,conversation_id,session_id,native_session_id,provider_kind,binding_generation,message_id,event_id,scope_sequence,claim_generation,request_key,input_digest,lease_generation,dispatch_fence,lease_deadline_ms,attempt,state,dispatch_state,candidate_hash,role,parent_session_id,worker_delegation_id) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,0,?,?,1,?,?,1,'starting','candidate',?,'worker',?,?) RETURNING *")
        .bind(id.to_string())
        .bind(&c.id)
        .bind(&c.incarnation)
        .bind(c.owner.to_string())
        .bind(parent.get::<&str, _>("conversation_id"))
        .bind(worker.session_id.to_string())
        .bind(&worker.native_session_id)
        .bind(provider_name(c.provider)?)
        .bind(i64::try_from(worker.generation).map_err(db)?)
        .bind(parent.get::<&str, _>("message_id"))
        .bind(parent.get::<&str, _>("event_id"))
        .bind(parent.get::<i64, _>("scope_sequence"))
        .bind(format!("worker:{delegation}"))
        .bind(hash("stored-worker-input", &[key]))
        .bind(c.generation)
        .bind(deadline)
        .bind(hash("production-candidate-v1", &[&candidate]))
        .bind(parent.get::<&str, _>("session_id"))
        .bind(delegation.to_string())
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
    sqlx::query("INSERT INTO production_run_leases(run_id,generation,lease_deadline_ms,dispatch_fence) VALUES(?,1,?,?)")
        .bind(id.to_string())
        .bind(deadline)
        .bind(c.generation)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    sqlx::query("UPDATE session_bindings SET state='busy' WHERE id=?")
        .bind(worker.session_id.to_string())
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    sqlx::query("UPDATE worker_provider_delegations SET state='admitted',grant_hash=NULL,admitted_run_id=? WHERE id=?")
        .bind(id.to_string())
        .bind(delegation.to_string())
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    let result = RunAdmissionResult {
        provider: super::admission::envelope(&row)?,
        run_state: RunState::Starting,
        disposition: AdmissionDisposition::FreshCandidate,
        candidate_key: Some(candidate),
    };
    tx.commit().await.map_err(db)?;
    Ok(result)
}

/// A task of the removed task list, still waiting for a Worker.
pub async fn queued_task(store: &Store, parent: &RunId, key: &str) -> Result<String> {
    let c = store.context()?;
    let parent = parent_row(store, parent).await?;
    let id = Uuid::new_v4().to_string();
    let mut tx = store.begin_writer().await?;
    let clock = now(&mut tx).await?;
    sqlx::query("INSERT INTO worker_tasks(id,owner_id,conversation_id,parent_run_id,context_id,incarnation_id,parent_control_revision,source_message_id,source_event_id,request_key,request_digest,lifetime_ms,created_at_ms,state,issuer_token_hash) VALUES(?1,?2,?3,?4,?5,?6,(SELECT revision FROM production_control_revisions WHERE run_id=?4),?7,?8,?9,?10,30000,?11,'queued',?12)")
        .bind(&id)
        .bind(c.owner.to_string())
        .bind(parent.get::<&str, _>("conversation_id"))
        .bind(parent.get::<&str, _>("id"))
        .bind(&c.id)
        .bind(&c.incarnation)
        .bind(parent.get::<&str, _>("message_id"))
        .bind(parent.get::<&str, _>("event_id"))
        .bind(key)
        .bind(hash("stored-worker-task", &[key]))
        .bind(clock)
        .bind(&c.token_hash)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    sqlx::query("INSERT INTO worker_task_payloads(task_id,title,instructions) VALUES(?,'Synthetic task','Synthetic instructions')")
        .bind(&id)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    tx.commit().await.map_err(db)?;
    Ok(id)
}
