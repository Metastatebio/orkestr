use super::*;
use crate::history_import::timers::input::stop_revoked;

pub(super) async fn window_queue(
    tx: &mut SqliteConnection,
    owner: &str,
    after: i64,
    limit: i64,
    state: Option<&str>,
) -> std::result::Result<Rows, sqlx::Error> {
    sqlx::query_as(&format!(
        "{DIRECTORY}
         SELECT q.position,json_object('position',q.position,'conversation_id',q.conversation_id,
           'event_id',q.event_id,'input_kind',CASE
             WHEN a.author IN ('owner','member','v1_owner') THEN 'human'
             WHEN q.input_request_key LIKE 'automatic-host-result-%' THEN 'host_result'
             WHEN q.input_request_key LIKE 'timer:%' THEN 'timer'
             WHEN a.author='v1_agent' THEN 'agent' WHEN a.author IS NULL THEN 'unattributed'
             ELSE 'unknown' END,
           'state',q.state,'withdrawal',q.withdrawal,
           'stale_handback',CASE
             WHEN q.state<>'withdrawn' OR q.withdrawal<>'input_unavailable'
               THEN json_object('verdict','ordinary','reason','different_queue_outcome')
             WHEN f.message_id IS NULL OR a.author IS NOT 'v1_agent' OR ms.session_kind IS NOT 'service_browser'
               THEN json_object('verdict','ordinary','reason','not_authenticated_internal_source')
             WHEN r.id IS NULL OR b.id IS NULL OR f.source_native_session_id IS NOT b.native_session_id
               OR f.source_native_session_id IS NOT r.native_session_id OR f.source_provider IS NOT r.provider_kind
               OR f.source_binding_generation<>r.binding_generation OR f.source_provider IS NOT b.provider_kind
               OR f.source_provider<>coalesce(s.provider,'codex')
               OR f.expected_provider_generation<>coalesce(s.provider_generation,0)
               THEN json_object('verdict','warning','reason','source_owner_provider_or_native_changed')
             WHEN b.state NOT IN ('ready','busy')
               THEN json_object('verdict','warning','reason','original_binding_retired_or_ambiguous')
             WHEN r.state<>'succeeded' OR NOT EXISTS(SELECT 1 FROM production_acceptances WHERE run_id=r.id)
               THEN json_object('verdict','warning','reason','original_source_outcome_unresolved')
             ELSE json_object('verdict','warning','reason','internal_evidence_unverified') END)
         FROM execution_window_queue q JOIN visible d ON d.conversation_id=q.conversation_id
         LEFT JOIN message_authors a ON a.message_id=q.message_id
         LEFT JOIN message_request_sources ms ON ms.message_id=q.message_id AND ms.owner_id=q.owner_id
         LEFT JOIN source_admission_fences f ON f.message_id=q.message_id
         LEFT JOIN production_runs r ON r.id=f.source_run_id AND r.owner_id=q.owner_id
            AND r.conversation_id=q.conversation_id AND r.role='deep'
         LEFT JOIN session_bindings b ON b.id=r.session_id AND b.owner_id=r.owner_id
            AND b.conversation_id=r.conversation_id AND b.role='deep'
         {SETTINGS_JOIN}
         WHERE q.owner_id=?1 AND q.position>?2 AND (?4 IS NULL OR q.state=?4)
         ORDER BY q.position LIMIT ?3"
    ))
    .bind(owner)
    .bind(after)
    .bind(limit)
    .bind(state)
    .fetch_all(tx)
    .await
}

pub(super) async fn timers(
    tx: &mut SqliteConnection,
    owner: &str,
    after: i64,
    limit: i64,
) -> std::result::Result<Rows, sqlx::Error> {
    let durable_stop = stop_revoked("a.owner_id", "a.conversation_id", "a.stop_sequence");
    let tracker_stop = stop_revoked("k.owner_id", "k.conversation_id", "k.stop_sequence");
    sqlx::query_as(&format!(
        "{DIRECTORY}, timer_page AS (
            SELECT t.rowid AS cursor,t.namespace,t.generation,t.conversation_id,t.schedule_json,t.next_due_ms,
              p.pause_until_ms, q.pause_until_ms AS policy_pause_until_ms, q.skip_dates_json,q.skip_timezone,
              a.authority_id IS NOT NULL OR k.namespace IS NOT NULL AS has_authority,
              (a.authority_id IS NOT NULL AND NOT {durable_stop})
                  OR (k.namespace IS NOT NULL AND NOT {tracker_stop}) AS armed
            FROM dormant_timers t JOIN visible d ON d.conversation_id=t.conversation_id
            LEFT JOIN durable_timer_authorities a ON a.owner_id=t.owner_id AND a.namespace=t.namespace
              AND a.generation=t.generation AND a.conversation_id=t.conversation_id
            LEFT JOIN tracker_scan_authorities k ON k.owner_id=t.owner_id AND k.namespace=t.namespace
              AND k.generation=t.generation AND k.conversation_id=t.conversation_id
            LEFT JOIN conversation_timer_pauses p ON p.owner_id=t.owner_id AND p.conversation_id=t.conversation_id
            LEFT JOIN timer_policies q ON q.owner_id=t.owner_id AND q.namespace=t.namespace
            WHERE t.owner_id=?1 AND t.state='enabled' AND t.rowid>?2 ORDER BY t.rowid LIMIT ?3
         )
         SELECT cursor,json_object('namespace',namespace,'generation',generation,
            'conversation_id',conversation_id,'schedule',json(schedule_json),'next_due_ms',next_due_ms,
            'controller_armed',json(CASE WHEN armed THEN 'true' ELSE 'false' END),
            'stop_revoked',json(CASE WHEN has_authority AND NOT armed THEN 'true' ELSE 'false' END),
            'pause_until_ms',pause_until_ms,'policy_pause_until_ms',policy_pause_until_ms,
            'skip_dates',json(coalesce(skip_dates_json,'[]')),'skip_timezone',skip_timezone)
         FROM timer_page ORDER BY cursor"
    ))
    .bind(owner)
    .bind(after)
    .bind(limit)
    .fetch_all(tx)
    .await
}

pub(super) async fn timer_pauses(
    tx: &mut SqliteConnection,
    owner: &str,
    after: i64,
    limit: i64,
    min_until: i64,
) -> std::result::Result<Rows, sqlx::Error> {
    sqlx::query_as(&format!(
        "{DIRECTORY}
         SELECT d.row_sequence,json_object('conversation_id',p.conversation_id,
          'pause_until_ms',p.pause_until_ms,'updated_ms',p.updated_ms,'enabled_timers',
          (SELECT count(*) FROM dormant_timers t
           WHERE t.owner_id=p.owner_id AND t.conversation_id=p.conversation_id AND t.state='enabled'))
         FROM visible d JOIN conversation_timer_pauses p ON p.owner_id=d.owner_id AND p.conversation_id=d.conversation_id
         WHERE d.row_sequence>?2 AND p.pause_until_ms>=?4 ORDER BY d.row_sequence LIMIT ?3"
    ))
    .bind(owner)
    .bind(after)
    .bind(limit)
    .bind(min_until)
    .fetch_all(tx)
    .await
}

pub(super) async fn grant_check(
    tx: &mut SqliteConnection,
    owner: &str,
    chat: &str,
    check: &GrantCheck,
) -> Result<Value> {
    let table = match check.kind {
        GrantKind::AgentTimer => "agent_timer_grants",
        GrantKind::LocalFiles => "local_file_grants",
    };
    // Compare the purpose-separated digest used at issuance. The presented
    // digest alone cannot authenticate to the corresponding grant endpoints.
    let row: Option<(bool, bool, i64)> = sqlx::query_as(&format!(
        "SELECT coalesce(grant_hash=?3,0),grant_hash IS NOT NULL,generation
         FROM {table} WHERE owner_id=?1 AND conversation_id=?2"
    ))
    .bind(owner)
    .bind(chat)
    .bind(&check.file_sha256)
    .fetch_optional(tx)
    .await
    .map_err(unavailable)?;
    let (matches, issued, generation) = row.unwrap_or_default();
    Ok(json!({"matches":matches,"issued":issued,"generation":generation}))
}
