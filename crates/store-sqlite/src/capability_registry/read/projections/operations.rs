use super::*;
use crate::{
    production_runtime::{scoped_terminal, stop_origin::PLATFORM_CUT_SQL},
    source_context::NOT_OWNER_STOP_SQL,
};

pub(super) async fn window_queue(
    tx: &mut SqliteConnection,
    owner: &str,
    after: i64,
    limit: i64,
    state: Option<&str>,
    event: Option<&str>,
) -> std::result::Result<Rows, sqlx::Error> {
    let candidates = if event.is_some() {
        "SELECT * FROM execution_window_queue q WHERE q.event_id=?2 AND q.owner_id=?1
           AND EXISTS(SELECT 1 FROM visible v WHERE v.conversation_id=q.conversation_id)"
    } else {
        "SELECT * FROM execution_window_queue q INDEXED BY capability_read_queue
         WHERE owner_id=?1 AND position>?2 AND (?4 IS NULL OR q.state=?4)
           AND EXISTS(SELECT 1 FROM visible v WHERE v.conversation_id=q.conversation_id)
         ORDER BY position LIMIT ?3"
    };
    let terminal = scoped_terminal("r.id");
    let sql = format!(
        "{DIRECTORY}, candidates AS MATERIALIZED ({candidates})
         SELECT q.position,json_object('position',q.position,'conversation_id',q.conversation_id,
           'event_id',q.event_id,'queued_at_ms',q.queued_at_ms,'window_id',q.window_id,
           'input_kind',CASE
             WHEN a.author IN ('owner','member','v1_owner','v1_external') THEN 'human'
             WHEN q.input_request_key LIKE 'automatic-host-result-%' THEN 'host_result'
             WHEN q.input_request_key LIKE 'timer:%' THEN 'timer'
             WHEN a.author='v1_agent' THEN 'agent' WHEN a.author IS NULL THEN 'unattributed'
             ELSE 'unknown' END,
           'state',q.state,'withdrawal',q.withdrawal,
           'source_run',json(CASE WHEN r.id IS NOT NULL AND a.author='v1_agent'
                 AND ms.session_kind='service_browser' THEN json_object(
               'run_id',r.id,'state',r.state,'terminal_kind',
                 ({terminal}),
               'stop_cause',CASE WHEN sc.run_id IS NULL THEN NULL
                   WHEN sc.request_key='platform/execution-window-work-deadline' THEN 'work_deadline'
                   WHEN {PLATFORM_CUT_SQL} THEN 'platform_cut'
                   WHEN NOT {NOT_OWNER_STOP_SQL} THEN 'owner_stop'
                   WHEN sc.request_key='execution-window-work-deadline' THEN 'work_deadline'
                   ELSE 'other_cancellation' END) END),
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
         FROM candidates q JOIN visible d ON d.conversation_id=q.conversation_id
         LEFT JOIN message_authors a ON a.message_id=q.message_id
         LEFT JOIN message_request_sources ms ON ms.message_id=q.message_id AND ms.owner_id=q.owner_id
         LEFT JOIN source_admission_fences f ON f.message_id=q.message_id
         LEFT JOIN production_runs r ON r.id=f.source_run_id AND r.owner_id=q.owner_id
            AND r.conversation_id=q.conversation_id AND r.role='deep'
         LEFT JOIN session_bindings b ON b.id=r.session_id AND b.owner_id=r.owner_id
            AND b.conversation_id=r.conversation_id AND b.role='deep'
         LEFT JOIN production_cancellations sc ON sc.run_id=r.id
         {SETTINGS_JOIN}
        ORDER BY q.position"
    );
    let query = sqlx::query_as(&sql).bind(owner);
    match event {
        Some(event) => query.bind(event),
        None => query.bind(after).bind(limit).bind(state),
    }
    .fetch_all(tx)
    .await
}

pub(super) async fn posts(
    tx: &mut SqliteConnection,
    scope: &Scope,
    request: &ReadRequest,
    since: i64,
    can_read_operator_posts: bool,
) -> Result<Value> {
    let selected = request.query.conversation.as_ref().map(ToString::to_string);
    let author = request.query.author.as_deref();
    let text = can_read_operator_posts
        && selected.as_ref() == Some(&scope.conversation_id)
        && author == Some("operator");
    // Both point lookups run for every explicit selector. Invisible chats
    // return before opening either post range in this same read snapshot.
    if let Some(chat) = &selected {
        let visible: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM conversation_directory WHERE conversation_id=?2 AND owner_id=?1)
              & (NOT EXISTS(SELECT 1 FROM restricted_threads WHERE conversation_id=?2 AND enabled=1))",
        )
        .bind(&scope.owner_id)
        .bind(chat)
        .fetch_one(&mut *tx)
        .await
        .map_err(unavailable)?;
        if !visible {
            return Ok(json!({"items":[],"next_after":null,"next_after_ms":null}));
        }
    }
    let (index, selector) = match (selected.is_some(), author.is_some()) {
        (true, true) => (
            "capability_read_posts_chat",
            "AND p.conversation_id=?6 AND p.author=?5",
        ),
        (true, false) => ("conversation_posts_recent", "AND p.conversation_id=?6"),
        (false, _) => (
            "capability_read_posts",
            "AND (?5 IS NULL OR p.author=?5)
             AND EXISTS(SELECT 1 FROM visible v WHERE v.conversation_id=p.conversation_id)",
        ),
    };
    let cursor = request.query.after_ms.unwrap_or(since);
    let after = if cursor < since { 0 } else { request.after() };
    let limit = request.limit();
    let parent = if request.query.include_parent == Some(true) {
        "json_object('inbox_parent',json(CASE
             WHEN substr(p.request_key,1,18)='coordinator-input:' THEN json_object('status','explicit_unverified')
             ELSE coalesce((SELECT json_object('status','sequence_anchor','message_id',i.message_id,
                       'event_id',i.event_id,'sequence',i.sequence)
                  FROM reasoning_inbox i CROSS JOIN messages m ON m.id=i.message_id
                    AND m.owner_id=p.owner_id AND m.conversation_id=p.conversation_id
                  WHERE i.conversation_id=p.conversation_id AND i.sequence<=p.after_sequence
                  ORDER BY i.sequence DESC LIMIT 1), json_object('status','unavailable')) END))"
    } else {
        "'{}'"
    };
    // Two index ranges keep equal timestamps bounded even when many posts
    // share one timestamp. The merge sorts at most two limited keysets.
    let mut rows: Vec<(i64, i64, String)> = sqlx::query_as(&format!(
        "{DIRECTORY}, same_time AS MATERIALIZED (
            SELECT rowid AS cursor,created_ms FROM conversation_posts p INDEXED BY {index}
            WHERE owner_id=?1 AND created_ms=?4 AND rowid>?2 {selector}
            ORDER BY rowid LIMIT ?3
         ), later AS MATERIALIZED (
            SELECT rowid AS cursor,created_ms FROM conversation_posts p INDEXED BY {index}
            WHERE owner_id=?1 AND created_ms>?4 {selector}
            ORDER BY created_ms,rowid LIMIT ?3
         ), candidates AS MATERIALIZED (
            SELECT * FROM same_time UNION ALL SELECT * FROM later ORDER BY created_ms,cursor LIMIT ?3
         )
         SELECT c.cursor,c.created_ms,json_patch(json_patch(json_object('conversation_id',p.conversation_id,
              'post_id',p.id,'author',p.author,'created_ms',p.created_ms,
              'delivered_ms',p.delivered_ms,'request_key',p.request_key,'after_sequence',p.after_sequence),
              CASE WHEN ?7 THEN json_object('text',p.text) ELSE '{{}}' END),{parent})
         FROM candidates c JOIN conversation_posts p ON p.rowid=c.cursor
         ORDER BY c.created_ms,c.cursor"
    ))
    .bind(&scope.owner_id).bind(after).bind(limit+1).bind(cursor.max(since))
    .bind(author).bind(selected).bind(text).fetch_all(tx).await.map_err(unavailable)?;
    let next = if rows.len() as i64 > limit {
        rows.pop();
        rows.last().map(|(row, ms, _)| (*row, *ms))
    } else {
        None
    };
    let mut output = page(
        rows.into_iter().map(|(row, _, body)| (row, body)).collect(),
        limit,
    )?;
    output["next_after"] = json!(next.map(|(row, _)| row));
    output["next_after_ms"] = json!(next.map(|(_, ms)| ms));
    Ok(output)
}

pub(super) async fn timer(
    tx: &mut SqliteConnection,
    owner: &str,
    chat: &str,
    request: &ReadRequest,
) -> Result<Value> {
    let revoked = stop_revoked("a.stop_sequence");
    let row: Option<(bool, String)> = sqlx::query_as(&format!(
        "{DIRECTORY}, detail AS MATERIALIZED (
            SELECT t.namespace,t.state,t.generation,t.revision,d.conversation_id,t.next_due_ms,
                (a.generation IS NOT NULL) AS has_authority,
                CASE WHEN t.state='enabled' AND a.generation IS NOT NULL THEN {revoked} ELSE 0 END AS revoked,
                EXISTS(SELECT 1 FROM durable_timer_authorities g WHERE g.owner_id=t.owner_id
                    AND g.namespace=t.namespace AND g.conversation_id=d.conversation_id) AS instruction_present
            FROM dormant_timers t
            LEFT JOIN dormant_timer_targets target ON target.owner_id=t.owner_id AND target.namespace=t.namespace
            CROSS JOIN visible d ON d.conversation_id=coalesce(t.conversation_id,target.conversation_id)
            LEFT JOIN durable_timer_authorities a ON a.owner_id=t.owner_id AND a.namespace=t.namespace
                AND a.generation=t.generation AND a.conversation_id=d.conversation_id
            WHERE t.owner_id=?1 AND t.namespace=?2 AND d.conversation_id=?3
         )
         SELECT revoked IS NULL,json_object('namespace',namespace,'state',state,'generation',generation,
             'revision',revision,'conversation_id',conversation_id,'next_due_ms',next_due_ms,
             'controller_armed',json(CASE WHEN state='enabled' AND has_authority AND NOT revoked
                 THEN 'true' ELSE 'false' END),
             'controller_hold',CASE WHEN state='enabled' AND NOT has_authority THEN 'durable_owner_enable_required'
                 WHEN state='enabled' AND revoked THEN 'stop_revoked' END,
             'instruction_present',json(CASE WHEN instruction_present THEN 'true' ELSE 'false' END))
         FROM detail"
    ))
    .bind(owner)
    .bind(request.selector.as_deref())
    .bind(chat)
    .fetch_optional(tx)
    .await
    .map_err(unavailable)?;
    let (uncertain, item) = row.ok_or(ResourceError::NotFound)?;
    if uncertain {
        return Err(ResourceError::Unavailable);
    }
    one(Some(item))
}

// Production writes each boundary's through-scope at or after the event
// sequence minus one. Seek that key first, then inspect the event and Stop
// provenance. An ambiguous oversized history refuses the projection.
fn stop_revoked(cut: &str) -> String {
    format!("CASE WHEN {cut} IS NOT NULL AND d.conversation_id IS NOT NULL THEN (
        WITH boundaries AS MATERIALIZED (
            SELECT event_id FROM production_stop_boundaries INDEXED BY capability_read_stop_boundaries
            WHERE owner_id=t.owner_id AND conversation_id=t.conversation_id
              AND through_scope_sequence>={cut}-1 ORDER BY through_scope_sequence DESC LIMIT 257
        )
        SELECT CASE
            WHEN EXISTS(SELECT 1 FROM boundaries b JOIN events e ON e.id=b.event_id
                JOIN production_cancellations sc ON sc.event_id=e.id
                WHERE e.sequence>{cut} AND NOT ({PLATFORM_CUT_SQL} OR {NOT_OWNER_STOP_SQL}))
            THEN 1
            WHEN (SELECT count(*) FROM boundaries)>256 THEN NULL
            WHEN {cut}>0 AND NOT EXISTS(SELECT 1 FROM boundaries b JOIN events e ON e.id=b.event_id
                WHERE e.sequence>={cut}) THEN 1
            ELSE 0 END
    ) END")
}

pub(super) async fn timers(
    tx: &mut SqliteConnection,
    owner: &str,
    after: i64,
    limit: i64,
) -> Result<Rows> {
    let durable_stop = stop_revoked("a.stop_sequence");
    let tracker_stop = stop_revoked("k.stop_sequence");
    let rows: Vec<(i64, bool, String)> = sqlx::query_as(&format!(
        "{DIRECTORY}, candidates AS MATERIALIZED (
            SELECT rowid AS cursor,* FROM dormant_timers t INDEXED BY capability_read_timers
            WHERE owner_id=?1 AND state='enabled' AND rowid>?2
              AND EXISTS(SELECT 1 FROM visible v WHERE v.conversation_id=t.conversation_id)
            ORDER BY rowid LIMIT ?3
         ), timer_page AS MATERIALIZED (
            SELECT t.cursor,t.namespace,t.generation,t.conversation_id,t.schedule_json,t.next_due_ms,
              p.pause_until_ms, q.pause_until_ms AS policy_pause_until_ms, q.skip_dates_json,q.skip_timezone,
              a.authority_id IS NOT NULL AS durable_present,k.namespace IS NOT NULL AS tracker_present,
              {durable_stop} AS durable_revoked,{tracker_stop} AS tracker_revoked
            FROM candidates t JOIN visible d ON d.conversation_id=t.conversation_id
            LEFT JOIN durable_timer_authorities a ON a.owner_id=t.owner_id AND a.namespace=t.namespace
              AND a.generation=t.generation AND a.conversation_id=t.conversation_id
            LEFT JOIN tracker_scan_authorities k ON k.owner_id=t.owner_id AND k.namespace=t.namespace
              AND k.generation=t.generation AND k.conversation_id=t.conversation_id
            LEFT JOIN conversation_timer_pauses p ON p.owner_id=t.owner_id AND p.conversation_id=t.conversation_id
            LEFT JOIN timer_policies q ON q.owner_id=t.owner_id AND q.namespace=t.namespace
         ), verdicts AS MATERIALIZED (
            SELECT *,
                (durable_present AND NOT durable_revoked) OR (tracker_present AND NOT tracker_revoked) AS armed
            FROM timer_page
         )
         SELECT cursor,armed IS NULL,json_object('namespace',namespace,'generation',generation,
            'conversation_id',conversation_id,'schedule',json(schedule_json),'next_due_ms',next_due_ms,
            'controller_armed',json(CASE WHEN armed THEN 'true' ELSE 'false' END),
            'stop_revoked',json(CASE WHEN (durable_present OR tracker_present) AND NOT armed THEN 'true' ELSE 'false' END),
            'pause_until_ms',pause_until_ms,'policy_pause_until_ms',policy_pause_until_ms,
            'skip_dates',json(coalesce(skip_dates_json,'[]')),'skip_timezone',skip_timezone)
         FROM verdicts ORDER BY cursor"
    ))
    .bind(owner)
    .bind(after)
    .bind(limit)
    .fetch_all(tx)
    .await
    .map_err(unavailable)?;
    rows.into_iter()
        .map(|(cursor, uncertain, body)| {
            if uncertain {
                Err(ResourceError::Unavailable)
            } else {
                Ok((cursor, body))
            }
        })
        .collect()
}

pub(super) async fn timer_pauses(
    tx: &mut SqliteConnection,
    owner: &str,
    after: i64,
    limit: i64,
    min_until: i64,
) -> std::result::Result<Rows, sqlx::Error> {
    sqlx::query_as(&format!(
        "{DIRECTORY}, pause_page AS MATERIALIZED (
           SELECT d.row_sequence,p.*
           FROM conversation_directory d INDEXED BY capability_read_directory
           CROSS JOIN conversation_timer_pauses p
             ON p.owner_id=d.owner_id AND p.conversation_id=d.conversation_id
           WHERE d.owner_id=?1 AND d.row_sequence>?2 AND p.pause_until_ms>=?4
             AND EXISTS(SELECT 1 FROM visible v WHERE v.conversation_id=d.conversation_id)
           ORDER BY d.row_sequence LIMIT ?3
         )
         SELECT p.row_sequence,json_object('conversation_id',p.conversation_id,
          'pause_until_ms',p.pause_until_ms,'updated_ms',p.updated_ms,'enabled_timers',
          (SELECT count(*) FROM (SELECT 1 FROM dormant_timers t INDEXED BY capability_read_timer_chat
           WHERE t.owner_id=p.owner_id AND t.conversation_id=p.conversation_id AND t.state='enabled' LIMIT 1000)))
         FROM pause_page p ORDER BY p.row_sequence"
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
