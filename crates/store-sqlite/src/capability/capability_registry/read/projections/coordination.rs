//! Invocation-chat execution, Stop and accepted result evidence.
use super::*;
use crate::production_runtime::{
    parallel_deep::canonical_run, ACCEPTED_RESULT_EVIDENCE, LAST_RUN, QUEUE_INTENT, UNHELD_INPUT,
};

const DEEP_RUN_BUDGET: i64 = 2_000;

pub(super) async fn execution(
    tx: &mut SqliteConnection,
    owner: &str,
    chat: &str,
    run: Option<Uuid>,
) -> Result<Value> {
    let last: Option<String> = if run.is_some() {
        None
    } else {
        sqlx::query_as::<_, (String, String)>(LAST_RUN)
            .bind(owner)
            .bind(chat)
            .fetch_optional(&mut *tx)
            .await
            .map_err(unavailable)?
            .map(|(id, _)| id)
    };
    let named = run.map(|run| run.to_string()).or(last);
    let (run_id, state, control_revision, search_incomplete) = if let Some(run) = named {
        let (id, state, revision): (String, String, i64) = sqlx::query_as(
            "SELECT r.id,r.state,v.revision FROM production_runs r
             CROSS JOIN production_control_revisions v ON v.run_id=r.id
             WHERE r.owner_id=?1 AND r.conversation_id=?2 AND r.id=?3
               AND r.role IN ('deep','worker')",
        )
        .bind(owner)
        .bind(chat)
        .bind(run)
        .fetch_optional(&mut *tx)
        .await
        .map_err(unavailable)?
        .ok_or(ResourceError::NotFound)?;
        (Some(id), Some(state), Some(revision), false)
    } else {
        // The partial index excludes Fast and worker history. Within one
        // scope sequence it allows at most two rows, so ordering ties by
        // rowid only needs to sort those rows before applying the limit.
        sqlx::query_as(&format!(
            "WITH candidates AS MATERIALIZED (
                SELECT r.id,r.state,r.owner_id,r.session_id,r.scope_sequence,r.rowid
                FROM production_runs r INDEXED BY production_deep_claim
                WHERE r.conversation_id=?2 AND r.role='deep'
                ORDER BY r.scope_sequence DESC,r.rowid DESC LIMIT ?3+1
             ), canonical AS (
                SELECT r.id,r.state,v.revision FROM candidates r
                CROSS JOIN production_control_revisions v ON v.run_id=r.id
                WHERE r.owner_id=?1 AND {}
                ORDER BY r.scope_sequence DESC,r.rowid DESC LIMIT 1
             )
             SELECT c.id,c.state,c.revision,
                    CASE WHEN c.id IS NULL THEN (SELECT count(*) FROM candidates)>?3 ELSE 0 END
             FROM (SELECT 1) LEFT JOIN canonical c ON true",
            canonical_run("r")
        ))
        .bind(owner)
        .bind(chat)
        .bind(DEEP_RUN_BUDGET)
        .fetch_one(&mut *tx)
        .await
        .map_err(unavailable)?
    };
    let queued = if run.is_some() {
        Some(false)
    } else if search_incomplete {
        None
    } else {
        inbox_eligibility(tx, chat, Some(state.as_deref() == Some("running"))).await?
    };
    let revision: i64 =
        sqlx::query_scalar("SELECT revision FROM execution_revisions WHERE conversation_id=?")
            .bind(chat)
            .fetch_one(tx)
            .await
            .map_err(unavailable)?;
    let phase = match state.as_deref() {
        Some("succeeded") => Some("completed"),
        None if queued == Some(true) => Some("queued"),
        phase => phase,
    };
    Ok(json!({"conversation_id":chat,"run_id":run_id,"phase":phase,
        "revision":revision,"conversation_revision":revision,"control_revision":control_revision,
        "eligible_input_available":queued,"incomplete":queued.is_none()}))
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
    let revision: i64 =
        sqlx::query_scalar("SELECT revision FROM execution_revisions WHERE conversation_id=?")
            .bind(chat)
            .fetch_one(&mut *tx)
            .await
            .map_err(unavailable)?;
    let eligible = inbox_eligibility(tx, chat, None).await?;
    let mut view = page(rows, limit)?;
    view["conversation_id"] = json!(chat);
    view["revision"] = json!(revision);
    view["eligible_input_available"] = json!(eligible);
    view["incomplete"] = json!(eligible.is_none());
    Ok(view)
}

const INBOX_BUDGET: i64 = 2_000;

async fn inbox_eligibility(
    tx: &mut SqliteConnection,
    chat: &str,
    steering: Option<bool>,
) -> Result<Option<bool>> {
    let source = if steering.is_some() {
        "CROSS JOIN events e ON e.id=i.event_id"
    } else {
        ""
    };
    let intent = if steering == Some(false) {
        QUEUE_INTENT
    } else {
        "1"
    };
    // Recent inputs can prove availability even behind a large Stop backlog.
    // The extra candidate distinguishes a complete scan from a capped scan.
    let (eligible, remaining): (bool, bool) = sqlx::query_as(&format!(
        "WITH active AS MATERIALIZED (
            SELECT event_id,conversation_id FROM reasoning_inbox
            INDEXED BY reasoning_inbox_active_sequence
            WHERE conversation_id=?1 AND state IN ('queued','claimed')
            ORDER BY sequence DESC LIMIT ?2+1
         )
         SELECT EXISTS(SELECT 1 FROM active i {source}
                        WHERE {UNHELD_INPUT} AND ({intent})),
                (SELECT count(*) FROM active)>?2"
    ))
    .bind(chat)
    .bind(INBOX_BUDGET)
    .fetch_one(tx)
    .await
    .map_err(unavailable)?;
    Ok((eligible || !remaining).then_some(eligible))
}

// Shared across the entire page, including runs whose observations have
// no payload. Count raw rows so filtering cannot push work past the cap.
const OBSERVATION_BUDGET: i64 = 8_000;

struct ObservationBudget(i64);

struct PayloadEvidence {
    id: Option<String>,
    removed: bool,
    incomplete: bool,
}

impl ObservationBudget {
    async fn resolve(
        &mut self,
        tx: &mut SqliteConnection,
        owner: &str,
        chat: &str,
        run: &str,
        after: i64,
        before: i64,
    ) -> Result<PayloadEvidence> {
        if self.0 == 0 {
            return Ok(PayloadEvidence {
                id: None,
                removed: false,
                incomplete: true,
            });
        }
        let (visited, id, removed, remaining): (i64, Option<String>, bool, bool) = sqlx::query_as(
            "WITH observations AS MATERIALIZED (
                SELECT event_id,kind,run_sequence FROM production_observations
                WHERE run_id=?3 AND run_sequence>?4 AND run_sequence<?5
                ORDER BY run_sequence DESC LIMIT ?6
             ), latest AS MATERIALIZED (
                SELECT p.id,p.text IS NULL AS removed FROM observations o
                CROSS JOIN production_payloads p ON p.event_id=o.event_id
                WHERE o.kind='progress' AND p.run_id=?3 AND p.owner_id=?1 AND p.conversation_id=?2
                ORDER BY o.run_sequence DESC LIMIT 1
             ), scanned AS (SELECT count(*) AS visited,min(run_sequence) AS edge FROM observations)
             SELECT visited,(SELECT id FROM latest),coalesce((SELECT removed FROM latest),0),
                    CASE WHEN visited=?6 AND NOT EXISTS(SELECT 1 FROM latest) THEN EXISTS(
                        SELECT 1 FROM production_observations
                        WHERE run_id=?3 AND run_sequence>?4 AND run_sequence<scanned.edge
                    ) ELSE 0 END
             FROM scanned",
        )
        .bind(owner)
        .bind(chat)
        .bind(run)
        .bind(after)
        .bind(before)
        .bind(self.0)
        .fetch_one(tx)
        .await
        .map_err(unavailable)?;
        self.0 -= visited;
        Ok(PayloadEvidence {
            id,
            removed,
            incomplete: remaining,
        })
    }
}

pub(super) async fn accepted_results(
    tx: &mut SqliteConnection,
    owner: &str,
    chat: &str,
    request: &ReadRequest,
) -> Result<Value> {
    let projection = format!(
        "SELECT e.sequence AS sequence,json_object('run_id',r.id,
            'completion_event_id',a.completion_event_id,
            'acceptance_event_id',a.event_id,'acceptance_sequence',e.sequence,
            'completion_run_sequence',o.run_sequence,
            'auto_accepted',json(CASE WHEN EXISTS(SELECT 1 FROM production_auto_acceptances WHERE run_id=r.id)
                 THEN 'true' ELSE 'false' END)) AS body
         FROM candidates e
         CROSS JOIN production_acceptances a ON a.event_id=e.id
         {ACCEPTED_RESULT_EVIDENCE}
         WHERE e.kind='execution_accepted' AND e.schema_version=9
           AND a.owner_id=e.owner_id AND a.conversation_id=e.conversation_id"
    );
    let mut view = sparse::event_page(tx, owner, chat, request, 0, &projection).await?;
    let mut budget = ObservationBudget(OBSERVATION_BUDGET);
    let mut incomplete = false;
    for item in view["items"]
        .as_array_mut()
        .ok_or(ResourceError::Unavailable)?
    {
        let item = item.as_object_mut().ok_or(ResourceError::Unavailable)?;
        let before = item
            .remove("completion_run_sequence")
            .and_then(|value| value.as_i64())
            .ok_or(ResourceError::Unavailable)?;
        let run = item["run_id"].as_str().ok_or(ResourceError::Unavailable)?;
        let evidence = budget.resolve(tx, owner, chat, run, 0, before).await?;
        incomplete |= evidence.incomplete;
        item.insert("payload_id".into(), json!(evidence.id));
        item.insert("payload_removed".into(), json!(evidence.removed));
        item.insert("payload_incomplete".into(), json!(evidence.incomplete));
    }
    if incomplete {
        view["incomplete"] = json!(true);
    }
    view["conversation_id"] = json!(chat);
    Ok(view)
}

const PAYLOAD_EVENT: &str = "CROSS JOIN events observed ON observed.id=p.event_id
    AND observed.owner_id=p.owner_id AND observed.conversation_id=p.conversation_id
    AND observed.kind='provider_observed'
    AND unixepoch(observed.occurred_at,'subsec')>=?4/1000.0";

pub(super) async fn result_payload(
    tx: &mut SqliteConnection,
    scope: &Scope,
    request: &ReadRequest,
    since: i64,
) -> Result<Value> {
    // Seek within the caller's owner and chat before checking canonicality.
    // Only the canonical final progress payload of an accepted run is eligible.
    // Removed payloads and guessed IDs get the same refusal. Bound the text
    // by its observation age and 32 KiB.
    let candidate: Option<(String, i64, i64, String)> = sqlx::query_as(&format!(
        "SELECT p.run_id,progress.run_sequence,o.run_sequence,p.text
         FROM production_payloads p INDEXED BY capability_read_payload_scope
         CROSS JOIN production_acceptances a ON a.run_id=p.run_id
         {ACCEPTED_RESULT_EVIDENCE}
         CROSS JOIN events e ON e.id=a.event_id AND e.kind='execution_accepted' AND e.schema_version=9
             AND e.owner_id=a.owner_id AND e.conversation_id=a.conversation_id
         {PAYLOAD_EVENT}
         CROSS JOIN production_observations progress ON progress.event_id=p.event_id
             AND progress.run_id=a.run_id AND progress.kind='progress' AND progress.run_sequence<o.run_sequence
         WHERE p.id=?3 AND p.owner_id=?1 AND p.conversation_id=?2 AND p.text IS NOT NULL
           AND a.owner_id=p.owner_id AND a.conversation_id=p.conversation_id"
    ))
    .bind(&scope.owner_id)
    .bind(&scope.conversation_id)
    .bind(request.selector.as_deref())
    .bind(since)
    .fetch_optional(&mut *tx)
    .await
    .map_err(unavailable)?;
    let (run, after, before, text) = candidate.ok_or(ResourceError::NotFound)?;
    let newer = ObservationBudget(OBSERVATION_BUDGET)
        .resolve(
            tx,
            &scope.owner_id,
            &scope.conversation_id,
            &run,
            after,
            before,
        )
        .await?;
    if newer.id.is_some() || newer.incomplete {
        return Err(ResourceError::NotFound);
    }
    Ok(json!({"conversation_id":scope.conversation_id,"payload_id":request.selector,"text":text}))
}

pub(in crate::capability_registry::read) async fn payload_still_present(
    tx: &mut SqliteConnection,
    scope: &Scope,
    request: &ReadRequest,
    since: i64,
) -> Result<bool> {
    sqlx::query_scalar(&format!(
        "SELECT EXISTS(SELECT 1 FROM production_payloads p INDEXED BY capability_read_payload_scope
         {PAYLOAD_EVENT}
         WHERE p.id=?3 AND p.owner_id=?1 AND p.conversation_id=?2 AND p.text IS NOT NULL)"
    ))
    .bind(&scope.owner_id)
    .bind(&scope.conversation_id)
    .bind(request.selector.as_deref())
    .bind(since)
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
