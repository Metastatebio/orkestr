use super::*;

pub(super) async fn session_health_streaks(
    tx: &mut SqliteConnection,
    owner: &str,
    after: i64,
    limit: i64,
) -> std::result::Result<Rows, sqlx::Error> {
    // The session monitor counts all eligible roles in input-event order.
    // Other run-health callers use the order of the run scope.
    sqlx::query_as(&format!(
        "{DIRECTORY}, {DIRECTORY_PAGE}, health_chats AS MATERIALIZED (
            SELECT d.* FROM directory_page d WHERE EXISTS (
                SELECT 1 FROM session_bindings b
                WHERE b.owner_id=?1 AND b.conversation_id=d.conversation_id AND b.state<>'retired')
         ), terminal_runs AS MATERIALIZED (
            SELECT d.conversation_id,r.id AS run_id,r.rowid AS run_cursor,r.state,
                e.id AS event_id,e.occurred_at,e.sequence AS event_sequence
            FROM health_chats d
            CROSS JOIN production_runs r INDEXED BY capability_read_runs_history
                ON r.owner_id=?1 AND r.conversation_id=d.conversation_id
            JOIN events e ON e.id=r.event_id
            WHERE r.state='succeeded' OR (
                r.state IN ('failed','cancelled')
                AND NOT EXISTS(SELECT 1 FROM production_cancellations WHERE run_id=r.id)
                AND NOT EXISTS(SELECT 1 FROM production_run_failures WHERE run_id=r.id)
                AND NOT EXISTS(SELECT 1 FROM production_run_abandonments WHERE run_id=r.id)
                AND (r.state='failed'
                    OR EXISTS(SELECT 1 FROM production_failure_classes WHERE run_id=r.id)
                    OR EXISTS(SELECT 1 FROM production_run_lost_failures WHERE run_id=r.id)
                    OR EXISTS(SELECT 1 FROM production_run_lapses l
                        LEFT JOIN production_observations o ON o.event_id=l.evidence_event_id
                        WHERE l.run_id=r.id AND (l.prior_state='failed' OR o.kind IN ('failed','lost')))))
         ), ranked AS MATERIALIZED (
            SELECT *,ROW_NUMBER() OVER (PARTITION BY conversation_id
                ORDER BY occurred_at DESC,event_sequence DESC,run_cursor DESC) AS position
            FROM terminal_runs
         ), success AS MATERIALIZED (
            SELECT conversation_id,MIN(position) AS position FROM ranked
            WHERE state='succeeded' GROUP BY conversation_id
         )
         SELECT d.row_sequence,json_object('conversation_id',d.conversation_id,
            'last_success_run_id',s.run_id,
            'failure_streak',coalesce(start.position-1,(SELECT count(*) FROM ranked r
                WHERE r.conversation_id=d.conversation_id)),
            'latest_failure',json(CASE WHEN f.state IN ('failed','cancelled') THEN
                json_object('event_id',f.event_id,'occurred_at',f.occurred_at,
                    'accepted_at_ms',CAST(round(unixepoch(f.occurred_at,'subsec')*1000) AS INTEGER)) END),
            'streak_truncated',json('false'))
         FROM directory_page d
         LEFT JOIN success start ON start.conversation_id=d.conversation_id
         LEFT JOIN ranked s ON s.conversation_id=d.conversation_id AND s.position=start.position
         LEFT JOIN ranked f ON f.conversation_id=d.conversation_id AND f.position=1
         ORDER BY d.row_sequence"
    ))
    .bind(owner)
    .bind(after)
    .bind(limit)
    .fetch_all(tx)
    .await
}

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
                   SELECT rowid AS cursor,scope_sequence,id,state,event_id
                   FROM production_runs INDEXED BY capability_read_runs_streak
                   WHERE owner_id=?1 AND conversation_id=d.conversation_id
                     AND state IN ('failed','cancelled')
                     AND scope_sequence>=coalesce(s.scope_sequence,0)
                   ORDER BY scope_sequence DESC,rowid DESC LIMIT 257
               ), streak AS MATERIALIZED (
                   SELECT * FROM streak_candidates
                   WHERE s.rowid IS NULL OR (scope_sequence,cursor)>(s.scope_sequence,s.rowid)
               ), failures AS MATERIALIZED (
                   SELECT r.state,r.event_id,r.scope_sequence,r.cursor,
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
                   'last_success_run_id',s.id,
                   'latest_failure',json((SELECT json_object('event_id',e.id,
                      'accepted_at_ms',CAST(round(unixepoch(e.occurred_at,'subsec')*1000) AS INTEGER))
                      FROM failures f CROSS JOIN events e ON e.id=f.event_id
                      WHERE f.state='failed' OR f.provider_failure
                      ORDER BY f.scope_sequence DESC,f.cursor DESC LIMIT 1)),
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
           'input_accepted_at_ms',(SELECT CAST(round(unixepoch(e.occurred_at,'subsec')*1000) AS INTEGER)
               FROM events e WHERE e.message_id=c.message_id AND e.kind='message_accepted'
                 AND e.owner_id=?1 AND e.conversation_id=c.conversation_id),
           'input_excerpt',CASE WHEN c.conversation_id=?5 THEN (
               SELECT substr({CURRENT_TEXT},1,4096) FROM messages m JOIN message_authors a ON a.message_id=m.id
               {LATEST_REVISION}
               WHERE m.id=c.message_id AND m.owner_id=?1 AND m.conversation_id=c.conversation_id
                 AND a.author IN ('owner','v1_owner') AND {HUMAN_INPUT}) END,
           'result_evidence',json((
              WITH sources AS MATERIALIZED (
                  SELECT rowid AS cursor,message_id FROM source_admission_fences INDEXED BY capability_read_sources
                  WHERE source_run_id=c.run_id ORDER BY rowid LIMIT 101
              ), results AS MATERIALIZED (
                  SELECT substr(m.request_key,1,128) AS request_key,e.sequence,e.occurred_at,
                    CASE WHEN x.reason='source_superseded' THEN 'source_superseded'
                         WHEN b.run_id=c.run_id THEN 'held_by_cut'
                         WHEN h.event_id IS NOT NULL THEN 'held_elsewhere'
                         WHEN x.event_id IS NOT NULL THEN 'retired'
                         ELSE 'pending' END AS disposition
                  FROM (SELECT message_id FROM sources ORDER BY cursor LIMIT 100) f
                  JOIN messages m ON m.id=f.message_id AND m.owner_id=?1 AND m.conversation_id=c.conversation_id
                  JOIN events e ON e.message_id=m.id AND e.kind='message_accepted'
                      AND e.owner_id=m.owner_id AND e.conversation_id=m.conversation_id
                  LEFT JOIN owner_input_retirements x ON x.event_id=e.id
                  LEFT JOIN production_held_inputs h ON h.event_id=e.id
                  LEFT JOIN production_stop_boundaries b ON b.event_id=h.boundary_event_id
                      AND b.owner_id=m.owner_id AND b.conversation_id=m.conversation_id
                  WHERE m.request_key LIKE 'automatic-host-result-%'
                    AND NOT EXISTS(SELECT 1 FROM production_runs WHERE message_id=m.id)
                    AND NOT EXISTS(SELECT 1 FROM production_runs WHERE event_id=e.id)
                    AND (e.occurred_at>=c.occurred_at OR x.reason='source_superseded' OR b.run_id=c.run_id)
              )
              SELECT json_object('truncated',json(CASE WHEN (SELECT count(*) FROM sources)>100 THEN 'true' ELSE 'false' END),
                'items',json((SELECT json_group_array(json_object('request_key',request_key,'disposition',disposition,
                   'accepted_at_ms',CAST(round(unixepoch(occurred_at,'subsec')*1000) AS INTEGER)))
                  FROM (SELECT * FROM results ORDER BY occurred_at,sequence)))))))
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
               WHERE e.occurred_at>=strftime('%Y-%m-%dT%H:%M:%fZ',?4/1000.0,'unixepoch')
                 AND {HUMAN_INPUT}
               ORDER BY e.sequence DESC LIMIT 1),
           'fresh_session_input',json((WITH recent AS MATERIALIZED (
               SELECT message_id,occurred_at,sequence FROM events INDEXED BY capability_read_inputs
               WHERE conversation_id=d.conversation_id AND kind='message_accepted'
               ORDER BY sequence DESC LIMIT 257
             )
             SELECT json_object(
               'last_accepted_at_ms',max(CAST(round(unixepoch(e.occurred_at,'subsec')*1000) AS INTEGER)),
               'history_truncated',json(CASE WHEN (SELECT count(*) FROM recent)>256 THEN 'true' ELSE 'false' END))
             FROM (SELECT * FROM recent ORDER BY sequence DESC LIMIT 256) e
             CROSS JOIN messages m ON m.id=e.message_id AND m.owner_id=?1 AND m.conversation_id=d.conversation_id
             CROSS JOIN message_authors a ON a.message_id=m.id
             {LATEST_REVISION}
             WHERE e.occurred_at>=strftime('%Y-%m-%dT%H:%M:%fZ',?4/1000.0,'unixepoch')
               AND {HUMAN_INPUT} AND m.request_key NOT LIKE 'chat-fresh-session-%'
               AND substr({CURRENT_TEXT},1,14)<>'[Operator note')),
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
