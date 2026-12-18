use super::*;

pub(super) async fn run_health(
    tx: &mut SqliteConnection,
    owner: &str,
    after: i64,
    limit: i64,
    since: i64,
) -> std::result::Result<Rows, sqlx::Error> {
    sqlx::query_as(&format!(
        "{DIRECTORY}, chats AS (
           SELECT row_sequence,conversation_id FROM visible WHERE row_sequence>?2 ORDER BY row_sequence LIMIT ?3
         ), relevant AS (
           SELECT r.conversation_id,r.state,e.occurred_at,e.sequence,r.rowid AS run_cursor,
             (EXISTS(SELECT 1 FROM production_failure_classes WHERE run_id=r.id)
               OR EXISTS(SELECT 1 FROM production_run_lost_failures WHERE run_id=r.id)
               OR EXISTS(SELECT 1 FROM production_run_lapses l
                    LEFT JOIN production_observations o ON o.event_id=l.evidence_event_id
                    WHERE l.run_id=r.id AND (l.prior_state='failed' OR o.kind IN ('failed','lost')))) AS provider_failure,
             (NOT EXISTS(SELECT 1 FROM production_cancellations WHERE run_id=r.id)
               AND NOT EXISTS(SELECT 1 FROM production_run_failures WHERE run_id=r.id)
               AND NOT EXISTS(SELECT 1 FROM production_run_abandonments WHERE run_id=r.id)) AS is_unforced
           FROM chats d JOIN production_runs r ON r.owner_id=?1 AND r.conversation_id=d.conversation_id
           JOIN events e ON e.id=r.event_id
         ), verdicts AS (
           SELECT *,sum(state='succeeded') OVER (
             PARTITION BY conversation_id ORDER BY occurred_at DESC,sequence DESC,run_cursor DESC
             ROWS UNBOUNDED PRECEDING) AS successes
           FROM relevant
         ), health AS (
           SELECT conversation_id,
             sum(occurred_at>=strftime('%Y-%m-%dT%H:%M:%fZ',?4/1000.0,'unixepoch')) AS runs_since,
             max(CASE WHEN state='succeeded' THEN CAST(round(unixepoch(occurred_at,'subsec')*1000) AS INTEGER) END) AS last_success_at_ms,
             sum(successes=0 AND is_unforced AND (state='failed' OR (state='cancelled' AND provider_failure))) AS failure_streak,
             sum(successes=0 AND is_unforced AND provider_failure AND state IN ('failed','cancelled')) AS provider_failure_streak
           FROM verdicts GROUP BY conversation_id
         )
         SELECT d.row_sequence,json_object('conversation_id',d.conversation_id,
            'last_success_at_ms',h.last_success_at_ms,'runs_since',coalesce(h.runs_since,0),
            'failure_streak',coalesce(h.failure_streak,0),'provider_failure_streak',coalesce(h.provider_failure_streak,0),
            'active_deep_run',(SELECT id FROM production_runs r WHERE r.owner_id=?1 AND r.conversation_id=d.conversation_id
                 AND r.role='deep' AND r.state IN ('starting','running') ORDER BY r.rowid DESC LIMIT 1),
            'unsafe_bindings',(SELECT count(*) FROM session_bindings b WHERE b.owner_id=?1 AND b.conversation_id=d.conversation_id
                 AND b.state IN ('starting','busy','blocked','lost')),
            'pending_delegations',(
                (SELECT count(*) FROM worker_tool_delegations w WHERE w.owner_id=?1 AND w.conversation_id=d.conversation_id
                     AND w.state IN ('delegated','delivery_unknown'))
                +(SELECT count(*) FROM worker_provider_delegations w WHERE w.owner_id=?1 AND w.conversation_id=d.conversation_id
                     AND w.state='delegated')))
         FROM chats d LEFT JOIN health h ON h.conversation_id=d.conversation_id ORDER BY d.row_sequence"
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
        "{DIRECTORY}, cuts AS (
            SELECT c.rowid AS cursor,r.conversation_id,r.id AS run_id,r.message_id,ce.occurred_at
            FROM production_cancellations c JOIN production_runs r ON r.id=c.run_id AND r.owner_id=?1
            JOIN visible d ON d.conversation_id=r.conversation_id JOIN events ce ON ce.id=c.event_id
            WHERE c.rowid>?2 AND c.request_key='execution-window-work-deadline' AND r.role='deep'
              AND ce.occurred_at>=strftime('%Y-%m-%dT%H:%M:%fZ',?4/1000.0,'unixepoch')
            ORDER BY c.rowid LIMIT ?3
         )
         SELECT cut.cursor,json_object('conversation_id',cut.conversation_id,'run_id',cut.run_id,
           'message_id',cut.message_id,'cut_at_ms',CAST(round(unixepoch(cut.occurred_at,'subsec')*1000) AS INTEGER),
           'input_excerpt',CASE WHEN cut.conversation_id=?5 THEN (
               SELECT substr(m.text,1,140) FROM messages m JOIN message_authors a ON a.message_id=m.id
               WHERE m.id=cut.message_id AND m.owner_id=?1 AND m.conversation_id=cut.conversation_id
                 AND a.author IN ('owner','v1_owner') AND {HUMAN_INPUT}) END,
           'undelivered_results',json((SELECT json_group_array(json_object(
                'request_key',request_key,'accepted_at_ms',accepted_at_ms)) FROM (
              SELECT substr(m.request_key,1,128) AS request_key,
                CAST(round(unixepoch(e.occurred_at,'subsec')*1000) AS INTEGER) AS accepted_at_ms
              FROM source_admission_fences f JOIN messages m ON m.id=f.message_id AND m.owner_id=?1
                 AND m.conversation_id=cut.conversation_id
              JOIN events e ON e.message_id=m.id AND e.kind='message_accepted'
              WHERE f.source_run_id=cut.run_id AND m.request_key LIKE 'automatic-host-result-%'
                AND e.occurred_at>=cut.occurred_at
                AND NOT EXISTS(SELECT 1 FROM production_runs r WHERE r.message_id=m.id OR r.event_id=e.id)
                AND NOT EXISTS(SELECT 1 FROM owner_input_retirements x WHERE x.event_id=e.id AND x.reason='source_superseded')
                AND NOT EXISTS(SELECT 1 FROM production_held_inputs h WHERE h.event_id=e.id)
              ORDER BY e.sequence LIMIT 100))))
         FROM cuts cut ORDER BY cut.cursor"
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
) -> std::result::Result<Rows, sqlx::Error> {
    sqlx::query_as(&format!(
        "{DIRECTORY}
         SELECT d.row_sequence,json_object('conversation_id',d.conversation_id,
           'last_human_input_ms',(SELECT CAST(round(unixepoch(e.occurred_at,'subsec')*1000) AS INTEGER)
               FROM events e JOIN messages m ON m.id=e.message_id JOIN message_authors a ON a.message_id=m.id
               WHERE e.conversation_id=d.conversation_id AND e.owner_id=?1 AND e.kind='message_accepted' AND {HUMAN_INPUT}
               ORDER BY e.sequence DESC LIMIT 1),
           'pending_inbox',(SELECT count(*) FROM reasoning_inbox i
               WHERE i.conversation_id=d.conversation_id AND i.state IN ('queued','claimed')),
           'inbox_parent_for_sequence',json((SELECT json_group_object(sequence,parent_sequence) FROM (
               SELECT i.sequence,parent.sequence AS parent_sequence
               FROM reasoning_inbox i JOIN production_runs r ON r.id=i.admitted_run_id AND r.owner_id=?1
                   AND r.conversation_id=d.conversation_id
               JOIN reasoning_inbox parent ON parent.event_id=r.event_id AND parent.conversation_id=i.conversation_id
               WHERE i.conversation_id=d.conversation_id AND parent.sequence<>i.sequence
               ORDER BY i.sequence DESC LIMIT 100))))
         FROM visible d WHERE d.row_sequence>?2 ORDER BY d.row_sequence LIMIT ?3"
    ))
    .bind(owner)
    .bind(after)
    .bind(limit)
    .fetch_all(tx)
    .await
}
