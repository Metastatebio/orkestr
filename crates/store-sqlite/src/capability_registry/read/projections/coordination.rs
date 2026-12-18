//! Invocation-chat execution, Stop and accepted result evidence.
use super::*;
use crate::production_runtime::{
    parallel_deep::canonical_run, ACCEPTED_RESULT_EVIDENCE, ELIGIBLE_INPUTS, QUEUED_INPUT,
};

pub(super) async fn execution(
    tx: &mut SqliteConnection,
    owner: &str,
    chat: &str,
    run: Option<Uuid>,
) -> Result<Value> {
    let run_id = run.map(|id| id.to_string());
    let selector = if run.is_some() {
        "r.id=?3 AND r.role IN ('deep','worker')".to_owned()
    } else {
        format!("?3 IS NULL AND r.role='deep' AND {}", canonical_run("r"))
    };
    let current: Option<(String, String, i64)> = sqlx::query_as(&format!(
        "SELECT r.id,r.state,v.revision FROM production_runs r
         CROSS JOIN production_control_revisions v ON v.run_id=r.id
         WHERE r.owner_id=?1 AND r.conversation_id=?2 AND {selector}
         ORDER BY r.scope_sequence DESC,r.rowid DESC LIMIT 1"
    ))
    .bind(owner)
    .bind(chat)
    .bind(run_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(unavailable)?;
    if run.is_some() && current.is_none() {
        return Err(ResourceError::NotFound);
    }
    let queued = if run.is_none() {
        sqlx::query_scalar::<_, i64>(QUEUED_INPUT)
            .bind(chat)
            .bind(
                current
                    .as_ref()
                    .is_some_and(|(_, state, _)| state == "running"),
            )
            .fetch_optional(&mut *tx)
            .await
            .map_err(unavailable)?
            .is_some()
    } else {
        false
    };
    let revision: i64 =
        sqlx::query_scalar("SELECT revision FROM execution_revisions WHERE conversation_id=?")
            .bind(chat)
            .fetch_one(tx)
            .await
            .map_err(unavailable)?;
    let (run_id, phase, control_revision) = match current {
        Some((id, state, revision)) => {
            let phase = if state == "succeeded" {
                "completed".into()
            } else {
                state
            };
            (Some(id), Some(phase), Some(revision))
        }
        None => (None, queued.then(|| "queued".to_owned()), None),
    };
    Ok(json!({"conversation_id":chat,"run_id":run_id,"phase":phase,
        "revision":revision,"conversation_revision":revision,"control_revision":control_revision,
        "eligible_input_available":queued}))
}

pub(super) async fn held_inputs(
    tx: &mut SqliteConnection,
    owner: &str,
    chat: &str,
    after: i64,
    limit: i64,
) -> Result<Value> {
    let rows = sqlx::query_as(
        "SELECT h.scope_sequence,json_object('message_id',h.message_id,
            'source_event_id',h.event_id,'scope_sequence',h.scope_sequence,'reason',h.reason,
            'boundary_run_id',b.run_id,'boundary_event_id',b.event_id,
            'through_scope_sequence',b.through_scope_sequence,
            'retired',json(CASE WHEN x.event_id IS NULL THEN 'false' ELSE 'true' END))
         FROM production_held_inputs h
         CROSS JOIN production_stop_boundaries b ON b.event_id=h.boundary_event_id
         LEFT JOIN owner_input_retirements x ON x.event_id=h.event_id
             AND x.owner_id=b.owner_id AND x.conversation_id=b.conversation_id
         WHERE h.conversation_id=?2 AND b.owner_id=?1 AND b.conversation_id=?2
           AND h.scope_sequence>?3 ORDER BY h.scope_sequence LIMIT ?4",
    )
    .bind(owner)
    .bind(chat)
    .bind(after)
    .bind(limit + 1)
    .fetch_all(&mut *tx)
    .await
    .map_err(unavailable)?;
    let (revision, eligible): (i64, bool) = sqlx::query_as(&format!(
        "SELECT revision,EXISTS({ELIGIBLE_INPUTS}) FROM execution_revisions WHERE conversation_id=?1"
    ))
    .bind(chat)
    .bind(Option::<String>::None)
    .fetch_one(tx)
    .await
    .map_err(unavailable)?;
    let mut view = page(rows, limit)?;
    view["conversation_id"] = json!(chat);
    view["revision"] = json!(revision);
    view["eligible_input_available"] = json!(eligible);
    Ok(view)
}

pub(super) async fn accepted_results(
    tx: &mut SqliteConnection,
    owner: &str,
    chat: &str,
    after: i64,
    limit: i64,
) -> Result<Value> {
    let rows = sqlx::query_as(&format!(
        "WITH results AS MATERIALIZED (
            SELECT e.sequence,r.id AS run_id,a.completion_event_id,a.event_id,o.run_sequence
            FROM events e
            CROSS JOIN production_acceptances a ON a.event_id=e.id
            {ACCEPTED_RESULT_EVIDENCE}
            WHERE e.conversation_id=?2 AND e.owner_id=?1 AND e.sequence>?3
              AND e.kind='execution_accepted' AND e.schema_version=9
              AND a.owner_id=e.owner_id AND a.conversation_id=e.conversation_id
            ORDER BY e.sequence LIMIT ?4
         )
         SELECT a.sequence,json_object('run_id',a.run_id,'completion_event_id',a.completion_event_id,
            'acceptance_event_id',a.event_id,'acceptance_sequence',a.sequence,'payload_id',p.id,
            'payload_removed',json(CASE WHEN p.id IS NOT NULL AND p.text IS NULL THEN 'true' ELSE 'false' END),
            'auto_accepted',json(CASE WHEN EXISTS(SELECT 1 FROM production_auto_acceptances WHERE run_id=a.run_id)
                 THEN 'true' ELSE 'false' END))
         FROM results a LEFT JOIN production_payloads p ON p.event_id=(
            SELECT progress.event_id FROM production_observations progress
            CROSS JOIN production_payloads payload ON payload.event_id=progress.event_id
            WHERE progress.run_id=a.run_id AND progress.run_sequence<a.run_sequence AND progress.kind='progress'
              AND payload.run_id=a.run_id AND payload.owner_id=?1 AND payload.conversation_id=?2
            ORDER BY progress.run_sequence DESC LIMIT 1)
         ORDER BY a.sequence"
    ))
    .bind(owner)
    .bind(chat)
    .bind(after)
    .bind(limit + 1)
    .fetch_all(tx)
    .await
    .map_err(unavailable)?;
    let mut view = page(rows, limit)?;
    view["conversation_id"] = json!(chat);
    Ok(view)
}

pub(super) async fn result_payload(
    tx: &mut SqliteConnection,
    scope: &Scope,
    request: &ReadRequest,
) -> Result<Value> {
    // Point lookup first. Only the canonical final progress payload of an
    // accepted run is eligible. A revoked/removed payload and a guessed ID
    // have the same refusal. The schema bounds text to 32 KiB.
    let item = sqlx::query_scalar(&format!(
        "SELECT json_object('conversation_id',p.conversation_id,'payload_id',p.id,'text',p.text)
         FROM production_payloads p
         CROSS JOIN production_acceptances a ON a.run_id=p.run_id
         {ACCEPTED_RESULT_EVIDENCE}
         CROSS JOIN events e ON e.id=a.event_id AND e.kind='execution_accepted' AND e.schema_version=9
             AND e.owner_id=a.owner_id AND e.conversation_id=a.conversation_id
         CROSS JOIN production_observations progress ON progress.event_id=p.event_id
             AND progress.run_id=a.run_id AND progress.kind='progress' AND progress.run_sequence<o.run_sequence
         WHERE p.id=?3 AND p.owner_id=?1 AND p.conversation_id=?2 AND p.text IS NOT NULL
           AND a.owner_id=p.owner_id AND a.conversation_id=p.conversation_id
           AND NOT EXISTS(SELECT 1 FROM production_observations newer
               CROSS JOIN production_payloads payload ON payload.event_id=newer.event_id
               WHERE newer.run_id=a.run_id AND newer.kind='progress'
                 AND newer.run_sequence>progress.run_sequence AND newer.run_sequence<o.run_sequence
                 AND payload.run_id=a.run_id AND payload.owner_id=p.owner_id AND payload.conversation_id=p.conversation_id)"
    ))
    .bind(&scope.owner_id)
    .bind(&scope.conversation_id)
    .bind(request.selector.as_deref())
    .fetch_optional(tx)
    .await
    .map_err(unavailable)?;
    one(item)
}

pub(in crate::capability_registry::read) async fn payload_still_present(
    tx: &mut SqliteConnection,
    scope: &Scope,
    request: &ReadRequest,
) -> Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM production_payloads
         WHERE id=? AND owner_id=? AND conversation_id=? AND text IS NOT NULL)",
    )
    .bind(request.selector.as_deref())
    .bind(&scope.owner_id)
    .bind(&scope.conversation_id)
    .fetch_one(tx)
    .await
    .map_err(unavailable)
}

pub(super) async fn handoff_status(
    tx: &mut SqliteConnection,
    owner: &str,
    chat: &str,
    now: i64,
) -> Result<Value> {
    let owner = OwnerId(Uuid::parse_str(owner).map_err(unavailable)?);
    let conversation = ConversationId(Uuid::parse_str(chat).map_err(unavailable)?);
    crate::production_runtime::provider_handoff_status(tx, &owner, &conversation, now)
        .await
        .map_err(unavailable)
}
