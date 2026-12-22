//! Bounded advisory evidence for the ordinary provider handoff gates.
use super::*;
use crate::production_runtime::{scoped_terminal, stopped_terminal};

/// Read evidence for the ordinary handoff gates in the caller's scoped snapshot.
pub(crate) async fn provider_handoff_status(
    tx: &mut SqliteConnection,
    owner: &OwnerId,
    conversation: &ConversationId,
    now: i64,
) -> Result<serde_json::Value> {
    let window: Option<(String, i64, String, i64, bool)> = sqlx::query_as(
        "SELECT w.id,w.generation,w.state,w.expires_at_ms,
                EXISTS(SELECT 1 FROM conversation_provider_handoffs h WHERE h.window_id=w.id
                    AND h.owner_id=w.owner_id AND h.conversation_id=w.conversation_id)
         FROM execution_windows w WHERE w.owner_id=? AND w.conversation_id=?
         ORDER BY w.generation DESC LIMIT 1",
    )
    .bind(owner.to_string())
    .bind(conversation.to_string())
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    let fast_settings: Option<String> = sqlx::query_scalar(
        "SELECT json_object('model',model,'reasoning_effort',reasoning_effort,
            'revision',revision,'updated_at_ms',updated_at_ms) FROM conversation_fast_settings
         WHERE owner_id=? AND conversation_id=?",
    )
    .bind(owner.to_string())
    .bind(conversation.to_string())
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    let fast_settings = fast_settings
        .map(|raw| serde_json::from_str::<serde_json::Value>(&raw))
        .transpose()
        .map_err(db)?;
    let (queued, children, unsafe_bindings, mut incomplete) =
        current_evidence(tx, owner, conversation).await?;
    let mut retired = false;
    if let Some((id, _, state, _, _)) = &window {
        if state == "closed" && !incomplete {
            let physical = super::handoff_cut::custody_in(tx, owner, conversation, id).await;
            match physical {
                Ok(physical) => {
                    (retired, incomplete) = retired_evidence(
                        tx,
                        owner,
                        conversation,
                        physical.get("namespace"),
                        physical.get("supervisor_key"),
                    )
                    .await?;
                }
                Err(RuntimeStoreError::Fenced) => {}
                Err(error) => return Err(error),
            }
        }
    }
    let prior = window.as_ref().is_some_and(|(_, _, _, _, prior)| *prior);
    Ok(serde_json::json!({
        "conversation_id":conversation,
        "window":window.map(|(id, generation, state, expiry, _)| serde_json::json!({
            "window_id":id,"generation":generation,"state":state,"expires_at_ms":expiry,"expired":expiry<=now
        })),
        "prior_handoff":prior, "queued_input":queued, "unresolved_children":children,
        "unsafe_bindings":unsafe_bindings,"prior_contexts_retired":retired,
        "fast_settings":fast_settings, "incomplete":incomplete,
        "continuity_ready":retired && !(queued || children || unsafe_bindings || prior || incomplete)
    }))
}

// Take one extra row from each range to distinguish a complete proof from a
// capped one. The write-side handoff transaction still checks all its gates.
const EVIDENCE_LIMIT: i64 = 128;

const CHAT_EVIDENCE: &str = "
    runs AS MATERIALIZED (
        SELECT * FROM production_runs INDEXED BY capability_read_runs_history
        WHERE owner_id=?1 AND conversation_id=?2 LIMIT ?3
    ), bindings AS MATERIALIZED (
        SELECT * FROM session_bindings
        WHERE owner_id=?1 AND conversation_id=?2 LIMIT ?3
    ), windows AS MATERIALIZED (
        SELECT context_id,state FROM execution_windows
        WHERE owner_id=?1 AND conversation_id=?2 LIMIT ?3
    ), grants AS MATERIALIZED (
        SELECT d.* FROM runs r
        CROSS JOIN worker_provider_delegations d INDEXED BY worker_provider_delegations_parent_run
          ON d.parent_run_id=r.id AND d.owner_id=?1 AND d.conversation_id=?2
        LIMIT ?3
    )";

async fn current_evidence(
    tx: &mut SqliteConnection,
    owner: &OwnerId,
    conversation: &ConversationId,
) -> Result<(bool, bool, bool, bool)> {
    let child_terminal = scoped_terminal("d.admitted_run_id");
    let run_terminal = scoped_terminal("r.id");
    sqlx::query_as(&format!(
        "WITH {CHAT_EVIDENCE}, queue AS MATERIALIZED (
            SELECT state FROM execution_window_queue WHERE owner_id=?1 AND conversation_id=?2 LIMIT ?3
         )
         SELECT
           EXISTS(SELECT 1 FROM reasoning_inbox WHERE conversation_id=?2 AND state='queued')
               OR EXISTS(SELECT 1 FROM queue WHERE state='queued'),
           EXISTS(SELECT 1 FROM grants d WHERE
               (d.admitted_run_id IS NULL AND d.state='delegated')
               OR (d.admitted_run_id IS NOT NULL AND NOT EXISTS(
                   {child_terminal}))),
           EXISTS(SELECT 1 FROM bindings b WHERE b.native_session_id IS NOT NULL
               AND b.state IN ('busy','blocked','lost') AND NOT (b.role='fast' AND b.state='lost')
               AND NOT (b.role='worker' AND b.state='lost' AND EXISTS(
                   SELECT 1 FROM production_runs r INDEXED BY production_runs_session_generation
                   CROSS JOIN production_readiness rd ON rd.session_id=r.session_id
                       AND rd.context_id=r.context_id AND rd.incarnation_id=r.incarnation_id
                   WHERE r.session_id=b.id AND r.binding_generation=b.generation-1
                     AND r.owner_id=?1 AND r.conversation_id=?2 AND r.role='worker'
                     AND r.provider_kind=b.provider_kind AND r.native_session_id=b.native_session_id
                     AND EXISTS({run_terminal})))),
           (SELECT count(*) FROM runs)=?3 OR (SELECT count(*) FROM bindings)=?3
             OR (SELECT count(*) FROM windows)=?3 OR (SELECT count(*) FROM grants)=?3
             OR (SELECT count(*) FROM queue)=?3"
    ))
    .bind(owner.to_string())
    .bind(conversation.to_string())
    .bind(EVIDENCE_LIMIT + 1)
    .fetch_one(tx)
    .await
    .map_err(db)
}

async fn retired_evidence(
    tx: &mut SqliteConnection,
    owner: &OwnerId,
    conversation: &ConversationId,
    namespace: &str,
    key: &str,
) -> Result<(bool, bool)> {
    // Current evidence established complete chat ranges in this snapshot.
    // Resolve each supervisor by its window, a chat binding, or its exact
    // legacy manager key. Drive the descendant lookups by their parent runs.
    let run_terminal = scoped_terminal("r.id");
    let parent_stopped = stopped_terminal("d.parent_run_id");
    let (incomplete, retired) = sqlx::query_as::<_, (bool, bool)>(&format!(
        "WITH {CHAT_EVIDENCE}, readiness AS MATERIALIZED (
             SELECT b.id,b.role,b.state,b.generation,rd.context_id
             FROM bindings b CROSS JOIN production_readiness rd ON rd.session_id=b.id
         ), contexts AS MATERIALIZED (
             SELECT context_id FROM windows WHERE context_id IS NOT NULL
             UNION SELECT context_id FROM readiness
             UNION SELECT context_id FROM production_supervisors
                   WHERE owner_id=?1 AND provider_kind IN ('codex','claude')
                     AND namespace=?4 AND supervisor_key=?5
         ), tasks AS MATERIALIZED (
             SELECT t.* FROM runs r CROSS JOIN worker_tasks t INDEXED BY worker_tasks_parent_queue
                 ON t.parent_run_id=r.id AND t.context_id=r.context_id
             LIMIT ?3
         ), tools AS MATERIALIZED (
             SELECT d.* FROM runs r CROSS JOIN worker_tool_delegations d
                 ON d.owner_id=?1 AND d.parent_run_id=r.id AND d.context_id=r.context_id
             LIMIT ?3
         ), bound AS MATERIALIZED (
             SELECT (SELECT count(*) FROM tasks)=?3 OR (SELECT count(*) FROM tools)=?3
                 OR EXISTS(SELECT 1 FROM contexts c
                     CROSS JOIN production_runs r INDEXED BY production_runs_context_lookup
                       ON r.context_id=c.context_id
                     WHERE r.owner_id<>?1 OR r.conversation_id<>?2) AS incomplete
         )
         SELECT incomplete, CASE WHEN incomplete THEN 0 ELSE
             NOT EXISTS(SELECT 1 FROM windows WHERE state<>'closed')
             AND NOT EXISTS(SELECT 1 FROM contexts c
                 CROSS JOIN production_supervisors s ON s.context_id=c.context_id AND s.owner_id=?1
                 WHERE s.lease_deadline_ms<>0 OR NOT EXISTS(
                     SELECT 1 FROM production_retirement_provenance g WHERE g.context_id=s.context_id
                       AND g.incarnation_id=s.incarnation_id AND g.supervisor_generation=s.generation))
             AND NOT EXISTS(SELECT 1 FROM runs r WHERE NOT EXISTS(
                 {run_terminal}))
             AND NOT EXISTS(SELECT 1 FROM tasks t JOIN contexts c ON c.context_id=t.context_id
                 WHERE t.state IN ('queued','claimed') OR t.claim_hash IS NOT NULL)
             AND NOT EXISTS(SELECT 1 FROM grants d JOIN contexts c ON c.context_id=d.context_id
                 WHERE NOT ((d.state='blocked' AND d.grant_hash IS NULL AND d.admitted_run_id IS NULL)
                   OR (d.state IN ('admitted','blocked') AND d.grant_hash IS NULL AND EXISTS(
                       SELECT 1 FROM production_runs r WHERE r.id=d.admitted_run_id
                         AND r.worker_delegation_id=d.id AND r.context_id=d.context_id
                         AND r.session_id=d.worker_session_id AND EXISTS(
                             {run_terminal})))))
             AND NOT EXISTS(SELECT 1 FROM readiness rd WHERE rd.role='worker'
                 AND NOT EXISTS(SELECT 1 FROM worker_task_failures f
                     WHERE f.setup_session_id=rd.id AND rd.state='lost')
                 AND NOT EXISTS(SELECT 1 FROM production_runs r INDEXED BY production_runs_session_generation
                     WHERE r.session_id=rd.id AND r.context_id=rd.context_id
                       AND r.binding_generation=rd.generation-1
                       AND EXISTS({run_terminal})))
             AND NOT EXISTS(SELECT 1 FROM tools d JOIN contexts c ON c.context_id=d.context_id
                 WHERE NOT ((d.state IN ('completed','failed') AND d.outcome_digest IS NOT NULL)
                   OR (d.state='cancelled' AND EXISTS(
                       {parent_stopped})))
                   OR EXISTS(SELECT 1 FROM worker_tool_results x WHERE x.delegation_id=d.id
                       AND (x.state<>'delivered' OR x.written_bytes=0)))
             AND NOT EXISTS(SELECT 1 FROM runs r JOIN contexts c ON c.context_id=r.context_id
                 CROSS JOIN production_control_outbox o ON o.run_id=r.id
                 WHERE o.state<>'acknowledged' AND NOT EXISTS(
                     SELECT 1 FROM production_terminal_evidence WHERE run_id=o.run_id AND terminal_kind='failed'))
         END FROM bound"
    ))
    .bind(owner.to_string())
    .bind(conversation.to_string())
    .bind(EVIDENCE_LIMIT + 1)
    .bind(namespace)
    .bind(key)
    .fetch_one(tx)
    .await
    .map_err(db)?;
    Ok((retired, incomplete))
}
