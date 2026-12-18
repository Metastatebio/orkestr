use super::*;

pub(super) async fn run_health(
    tx: &mut SqliteConnection,
    owner: &str,
    after: i64,
    limit: i64,
    since: i64,
) -> std::result::Result<Rows, sqlx::Error> {
    sqlx::query_as(&format!(
        "{DIRECTORY}, {DIRECTORY_PAGE}, health_page AS MATERIALIZED (
           SELECT p.row_sequence,d.conversation_id,CASE WHEN d.conversation_id IS NOT NULL THEN (
               WITH recent AS MATERIALIZED (
                   SELECT rowid AS cursor,id,state,event_id FROM production_runs INDEXED BY capability_read_runs_history
                   WHERE owner_id=?1 AND conversation_id=d.conversation_id
                   ORDER BY scope_sequence DESC,rowid DESC LIMIT 257
               ), verdicts AS (
                   SELECT r.state,e.occurred_at,
                     sum(r.state='succeeded') OVER (
                       ORDER BY e.occurred_at DESC,e.sequence DESC,r.cursor DESC
                       ROWS UNBOUNDED PRECEDING) AS successes,
                     (EXISTS(SELECT 1 FROM production_failure_classes WHERE run_id=r.id)
                       OR EXISTS(SELECT 1 FROM production_run_lost_failures WHERE run_id=r.id)
                       OR EXISTS(SELECT 1 FROM production_run_lapses l
                            LEFT JOIN production_observations o ON o.event_id=l.evidence_event_id
                            WHERE l.run_id=r.id AND (l.prior_state='failed' OR o.kind IN ('failed','lost')))) AS provider_failure,
                     (NOT EXISTS(SELECT 1 FROM production_cancellations WHERE run_id=r.id)
                       AND NOT EXISTS(SELECT 1 FROM production_run_failures WHERE run_id=r.id)
                       AND NOT EXISTS(SELECT 1 FROM production_run_abandonments WHERE run_id=r.id)) AS is_unforced
                   FROM (SELECT * FROM recent LIMIT 256) r JOIN events e ON e.id=r.event_id
                   WHERE e.occurred_at>=strftime('%Y-%m-%dT%H:%M:%fZ',?4/1000.0,'unixepoch')
               )
               SELECT json_object(
                   'history_truncated',json(CASE WHEN (SELECT count(*) FROM recent)>256 THEN 'true' ELSE 'false' END),
                   'runs_since',count(*),
                   'last_success_at_ms',max(CASE WHEN state='succeeded' THEN
                       CAST(round(unixepoch(occurred_at,'subsec')*1000) AS INTEGER) END),
                   'failure_streak',coalesce(sum(successes=0 AND is_unforced AND
                       (state='failed' OR (state='cancelled' AND provider_failure))),0),
                   'provider_failure_streak',coalesce(sum(successes=0 AND is_unforced AND provider_failure
                       AND state IN ('failed','cancelled')),0))
               FROM verdicts
           ) END AS health
           FROM directory_page p LEFT JOIN visible d ON d.conversation_id=p.conversation_id
         )
         SELECT d.row_sequence,CASE WHEN d.conversation_id IS NOT NULL THEN json_set(d.health,
            '$.conversation_id',d.conversation_id,
            '$.active_deep_run',(SELECT id FROM production_runs INDEXED BY capability_read_runs_active
                 WHERE owner_id=?1 AND conversation_id=d.conversation_id AND role='deep'
                   AND state IN ('starting','running') ORDER BY rowid DESC LIMIT 1),
            '$.unsafe_bindings',(SELECT count(*) FROM (SELECT 1 FROM session_bindings b INDEXED BY capability_read_unsafe_bindings
                 WHERE b.owner_id=?1 AND b.conversation_id=d.conversation_id
                   AND b.state IN ('starting','busy','blocked','lost') LIMIT 1000)),
            '$.pending_delegations',(
                (SELECT count(*) FROM (SELECT 1 FROM worker_tool_delegations INDEXED BY capability_read_tool_delegation
                     WHERE owner_id=?1 AND conversation_id=d.conversation_id
                       AND state IN ('delegated','delivery_unknown') LIMIT 1000))
                +(SELECT count(*) FROM (SELECT 1 FROM worker_provider_delegations INDEXED BY capability_read_provider_delegation
                     WHERE owner_id=?1 AND conversation_id=d.conversation_id AND state='delegated' LIMIT 1000))
            )) END
         FROM health_page d ORDER BY d.row_sequence"
    ))
    .bind(owner)
    .bind(after)
    .bind(limit)
    .bind(since)
    .fetch_all(tx)
    .await
}

pub(super) async fn deadline_cuts(
    tx: &mut SqliteConnection,
    owner: &str,
    after: i64,
    limit: i64,
    since: i64,
    excerpt_chat: Option<&str>,
) -> std::result::Result<Rows, sqlx::Error> {
    sqlx::query_as(&format!(
        "{DIRECTORY}, candidates AS MATERIALIZED (
            SELECT rowid AS cursor,run_id,event_id FROM production_cancellations INDEXED BY capability_read_cuts
            WHERE request_key='execution-window-work-deadline' AND rowid>?2 ORDER BY rowid LIMIT ?3
         )
         SELECT c.cursor,CASE WHEN d.conversation_id IS NOT NULL
              AND ce.occurred_at>=strftime('%Y-%m-%dT%H:%M:%fZ',?4/1000.0,'unixepoch')
           THEN json_object('conversation_id',r.conversation_id,'run_id',r.id,'message_id',r.message_id,
           'cut_at_ms',CAST(round(unixepoch(ce.occurred_at,'subsec')*1000) AS INTEGER),
           'input_excerpt',CASE WHEN r.conversation_id=?5 THEN (
               SELECT substr({CURRENT_TEXT},1,140) FROM messages m JOIN message_authors a ON a.message_id=m.id
               {LATEST_REVISION}
               WHERE m.id=r.message_id AND m.owner_id=?1 AND m.conversation_id=r.conversation_id
                 AND a.author IN ('owner','v1_owner') AND {HUMAN_INPUT}) END,
           'undelivered_results',json((SELECT json_group_array(json_object(
                'request_key',request_key,'accepted_at_ms',accepted_at_ms)) FROM (
              WITH sources AS MATERIALIZED (
                  SELECT message_id FROM source_admission_fences INDEXED BY capability_read_sources
                  WHERE source_run_id=c.run_id ORDER BY rowid LIMIT 100
              )
              SELECT substr(m.request_key,1,128) AS request_key,
                CAST(round(unixepoch(e.occurred_at,'subsec')*1000) AS INTEGER) AS accepted_at_ms
              FROM sources f JOIN messages m ON m.id=f.message_id AND m.owner_id=?1
                 AND m.conversation_id=r.conversation_id
              JOIN events e ON e.message_id=m.id AND e.kind='message_accepted'
              WHERE m.request_key LIKE 'automatic-host-result-%' AND e.occurred_at>=ce.occurred_at
                AND NOT EXISTS(SELECT 1 FROM production_runs WHERE message_id=m.id)
                AND NOT EXISTS(SELECT 1 FROM production_runs WHERE event_id=e.id)
                AND NOT EXISTS(SELECT 1 FROM owner_input_retirements x WHERE x.event_id=e.id AND x.reason='source_superseded')
                AND NOT EXISTS(SELECT 1 FROM production_held_inputs h WHERE h.event_id=e.id)
              ORDER BY e.sequence)))) END
         FROM candidates c LEFT JOIN production_runs r ON r.id=c.run_id AND r.owner_id=?1 AND r.role='deep'
         LEFT JOIN visible d ON d.conversation_id=r.conversation_id
         JOIN events ce ON ce.id=c.event_id ORDER BY c.cursor"
    ))
    .bind(owner)
    .bind(after)
    .bind(limit)
    .bind(since)
    .bind(excerpt_chat)
    .fetch_all(tx)
    .await
}

pub(super) async fn activity(
    tx: &mut SqliteConnection,
    owner: &str,
    after: i64,
    limit: i64,
    since: i64,
) -> std::result::Result<Rows, sqlx::Error> {
    sqlx::query_as(&format!(
        "{DIRECTORY}, {DIRECTORY_PAGE}
         SELECT p.row_sequence,CASE WHEN d.conversation_id IS NOT NULL THEN json_object('conversation_id',d.conversation_id,
           'last_human_input_ms',(WITH recent AS MATERIALIZED (
               SELECT message_id,occurred_at,sequence FROM events INDEXED BY capability_read_inputs
               WHERE conversation_id=d.conversation_id AND kind='message_accepted'
               ORDER BY sequence DESC LIMIT 256
             )
             SELECT CAST(round(unixepoch(e.occurred_at,'subsec')*1000) AS INTEGER)
               FROM recent e JOIN messages m ON m.id=e.message_id AND m.owner_id=?1 AND m.conversation_id=d.conversation_id
               JOIN message_authors a ON a.message_id=m.id {LATEST_REVISION}
               WHERE e.occurred_at>=strftime('%Y-%m-%dT%H:%M:%fZ',?4/1000.0,'unixepoch') AND {HUMAN_INPUT}
               ORDER BY e.sequence DESC LIMIT 1),
           'pending_inbox',(SELECT count(*) FROM (SELECT 1 FROM reasoning_inbox i
               WHERE i.conversation_id=d.conversation_id AND i.state IN ('queued','claimed') LIMIT 1000)),
           'inbox_parent_for_sequence',json((SELECT json_group_object(sequence,parent_sequence) FROM (
               WITH recent AS MATERIALIZED (
                   SELECT sequence,admitted_run_id FROM reasoning_inbox WHERE conversation_id=d.conversation_id
                   ORDER BY sequence DESC LIMIT 100
               )
               SELECT i.sequence,parent.sequence AS parent_sequence
               FROM recent i JOIN production_runs r ON r.id=i.admitted_run_id AND r.owner_id=?1
                   AND r.conversation_id=d.conversation_id
               JOIN reasoning_inbox parent ON parent.event_id=r.event_id AND parent.conversation_id=d.conversation_id
               WHERE parent.sequence<>i.sequence
               ORDER BY i.sequence DESC)))) END
         FROM directory_page p LEFT JOIN visible d ON d.conversation_id=p.conversation_id
         ORDER BY p.row_sequence"
    ))
    .bind(owner)
    .bind(after)
    .bind(limit)
    .bind(since)
    .fetch_all(tx)
    .await
}
