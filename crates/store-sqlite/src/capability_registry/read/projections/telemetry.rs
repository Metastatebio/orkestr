use super::*;

pub(super) async fn run_health(
    tx: &mut SqliteConnection,
    owner: &str,
    after: i64,
    limit: i64,
    since: i64,
) -> std::result::Result<Rows, sqlx::Error> {
    // The retained run order is the scoped sequence, with rowid breaking ties.
    // Only the history count uses the requested window. The separate success
    // seek bounds the streak to runs since that success.
    // Cap the partial-index scan before checking rowid ties and exclusions.
    sqlx::query_as(&format!(
        "{DIRECTORY}, {DIRECTORY_PAGE}, latest_success AS MATERIALIZED (
           SELECT d.*,(SELECT rowid
               FROM production_runs INDEXED BY capability_read_runs_success
               WHERE owner_id=?1 AND conversation_id=d.conversation_id AND state='succeeded'
               ORDER BY scope_sequence DESC,rowid DESC LIMIT 1) AS success_cursor
           FROM directory_page d
         ), health_page AS MATERIALIZED (
           SELECT d.row_sequence,d.conversation_id,(
               WITH recent AS MATERIALIZED (
                   SELECT rowid AS cursor,event_id,scope_sequence
                   FROM production_runs INDEXED BY capability_read_runs_history
                   WHERE owner_id=?1 AND conversation_id=d.conversation_id
                   ORDER BY scope_sequence DESC,rowid DESC LIMIT 257
               ), streak_candidates AS MATERIALIZED (
                   SELECT rowid AS cursor,scope_sequence,id,state
                   FROM production_runs INDEXED BY capability_read_runs_streak
                   WHERE owner_id=?1 AND conversation_id=d.conversation_id
                     AND state IN ('failed','cancelled')
                     AND scope_sequence>=coalesce(s.scope_sequence,0)
                   ORDER BY scope_sequence DESC,rowid DESC LIMIT 257
               ), streak AS MATERIALIZED (
                   SELECT * FROM streak_candidates
                   WHERE s.rowid IS NULL OR (scope_sequence,cursor)>(s.scope_sequence,s.rowid)
               ), failures AS MATERIALIZED (
                   SELECT r.state,
                     (EXISTS(SELECT 1 FROM production_failure_classes WHERE run_id=r.id)
                       OR EXISTS(SELECT 1 FROM production_run_lost_failures WHERE run_id=r.id)
                       OR EXISTS(SELECT 1 FROM production_run_lapses l
                            LEFT JOIN production_observations o ON o.event_id=l.evidence_event_id
                            WHERE l.run_id=r.id AND (l.prior_state='failed' OR o.kind IN ('failed','lost')))) AS provider_failure
                   FROM (SELECT * FROM streak ORDER BY scope_sequence DESC,cursor DESC LIMIT 256) r
                   WHERE NOT EXISTS(SELECT 1 FROM production_cancellations WHERE run_id=r.id)
                     AND NOT EXISTS(SELECT 1 FROM production_run_failures WHERE run_id=r.id)
                     AND NOT EXISTS(SELECT 1 FROM production_run_abandonments WHERE run_id=r.id)
               )
               SELECT json_object(
                   'history_truncated',json(CASE WHEN (SELECT count(*) FROM recent)>256 THEN 'true' ELSE 'false' END),
                   'runs_since',(
                       SELECT count(*)
                       FROM (SELECT * FROM recent ORDER BY scope_sequence DESC,cursor DESC LIMIT 256) r
                       JOIN events e ON e.id=r.event_id
                       WHERE e.occurred_at>=strftime('%Y-%m-%dT%H:%M:%fZ',?4/1000.0,'unixepoch')),
                   'last_success_at_ms',(
                       SELECT CAST(round(unixepoch(e.occurred_at,'subsec')*1000) AS INTEGER)
                       FROM events e WHERE e.id=s.event_id),
                   'streak_truncated',json(CASE WHEN (SELECT count(*) FROM streak)>256 THEN 'true' ELSE 'false' END),
                   'failure_streak',count(*) FILTER(WHERE state='failed' OR provider_failure),
                   'provider_failure_streak',coalesce(sum(provider_failure),0))
               FROM failures
           ) AS health
           FROM latest_success d LEFT JOIN production_runs s ON s.rowid=d.success_cursor
         )
         SELECT d.row_sequence,json_set(d.health,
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
            ))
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
            SELECT ce.rowid AS cursor,c.run_id,r.conversation_id,r.message_id,ce.occurred_at
            FROM events ce INDEXED BY capability_read_cuts
            CROSS JOIN production_cancellations c ON c.event_id=ce.id
            CROSS JOIN production_runs r ON r.id=c.run_id AND r.owner_id=ce.owner_id
                AND r.conversation_id=ce.conversation_id AND r.role='deep'
            CROSS JOIN visible d ON d.conversation_id=r.conversation_id
            WHERE ce.owner_id=?1 AND ce.rowid>?2 AND ce.kind='cancellation_requested'
              AND ce.occurred_at>=strftime('%Y-%m-%dT%H:%M:%fZ',?4/1000.0,'unixepoch')
              AND c.request_key IN ('execution-window-work-deadline','platform/execution-window-work-deadline')
            ORDER BY ce.rowid LIMIT ?3
         )
         SELECT c.cursor,json_object('conversation_id',c.conversation_id,'run_id',c.run_id,'message_id',c.message_id,
           'cut_at_ms',CAST(round(unixepoch(c.occurred_at,'subsec')*1000) AS INTEGER),
           'input_excerpt',CASE WHEN c.conversation_id=?5 THEN (
               SELECT substr({CURRENT_TEXT},1,140) FROM messages m JOIN message_authors a ON a.message_id=m.id
               {LATEST_REVISION}
               WHERE m.id=c.message_id AND m.owner_id=?1 AND m.conversation_id=c.conversation_id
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
                 AND m.conversation_id=c.conversation_id
              JOIN events e ON e.message_id=m.id AND e.kind='message_accepted'
              WHERE m.request_key LIKE 'automatic-host-result-%' AND e.occurred_at>=c.occurred_at
                AND NOT EXISTS(SELECT 1 FROM production_runs WHERE message_id=m.id)
                AND NOT EXISTS(SELECT 1 FROM production_runs WHERE event_id=e.id)
                AND NOT EXISTS(SELECT 1 FROM owner_input_retirements x WHERE x.event_id=e.id AND x.reason='source_superseded')
                AND NOT EXISTS(SELECT 1 FROM production_held_inputs h WHERE h.event_id=e.id)
              ORDER BY e.sequence))))
         FROM candidates c ORDER BY c.cursor"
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
         SELECT d.row_sequence,json_object('conversation_id',d.conversation_id,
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
               ORDER BY i.sequence DESC))))
         FROM directory_page d ORDER BY d.row_sequence"
    ))
    .bind(owner)
    .bind(after)
    .bind(limit)
    .bind(since)
    .fetch_all(tx)
    .await
}
