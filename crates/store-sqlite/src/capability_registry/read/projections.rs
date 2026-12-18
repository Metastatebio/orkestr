use super::*;
use serde_json::json;

mod coordination;
mod operations;
mod telemetry;

pub(super) use coordination::payload_still_present;

// All owner-wide queries also exclude restricted threads. The cursor is
// independent of editable names and timestamps, and never grants authority.
const DIRECTORY: &str = "
WITH visible AS NOT MATERIALIZED (
    SELECT d.*,
        EXISTS(SELECT 1 FROM whatsapp_chat_provisions w
            WHERE w.owner_id=d.owner_id AND w.conversation_id=d.conversation_id AND w.archived=1) AS archived
    FROM conversation_directory d WHERE d.owner_id=?1
      AND NOT EXISTS(SELECT 1 FROM restricted_threads r WHERE r.conversation_id=d.conversation_id AND r.enabled=1)
)
";

// Seek the owner's index and filter hidden chats before taking the page.
const DIRECTORY_PAGE: &str = "
    directory_page AS MATERIALIZED (
        SELECT row_sequence,conversation_id,owner_id FROM conversation_directory d
        INDEXED BY capability_read_directory
        WHERE owner_id=?1 AND row_sequence>?2
          AND EXISTS(SELECT 1 FROM visible v WHERE v.conversation_id=d.conversation_id)
        ORDER BY row_sequence LIMIT ?3
    )";

const SETTINGS: &str = "json_object(
    'provider',coalesce(s.provider,'codex'), 'provider_generation',coalesce(s.provider_generation,0),
    'model',substr(s.model,1,128), 'reasoning_effort',substr(s.reasoning_effort,1,64),
    'revision',coalesce(s.revision,0),
    'updated_at_ms',s.updated_at_ms,
    'honor_no_reply',json(CASE WHEN coalesce(s.honor_no_reply,1)=1 THEN 'true' ELSE 'false' END)
)";

const CONVERSATION_FIELDS: &str = "
    'conversation_id',d.conversation_id,'name',substr(d.name,1,256),
    'archived',json(CASE WHEN d.archived=1 THEN 'true' ELSE 'false' END)";

const SETTINGS_JOIN: &str =
    "LEFT JOIN conversation_settings s ON s.owner_id=d.owner_id AND s.conversation_id=d.conversation_id";

type Rows = Vec<(i64, String)>;

fn page(mut rows: Rows, limit: i64) -> Result<Value> {
    let next = if rows.len() as i64 > limit {
        rows.pop();
        rows.last().map(|(cursor, _)| *cursor)
    } else {
        None
    };
    let items = rows
        .into_iter()
        .map(|(_, body)| parse_json::<Value>(&body))
        .collect::<Result<Vec<_>>>()?;
    Ok(json!({"items":items, "next_after":next}))
}

fn one(item: Option<String>) -> Result<Value> {
    parse_json(&item.ok_or(ResourceError::NotFound)?)
}

pub(super) async fn project(
    tx: &mut SqliteConnection,
    scope: &Scope,
    request: &ReadRequest,
    now: i64,
    can_read_operator_posts: bool,
    can_read_inputs: bool,
) -> Result<Value> {
    let owner = &scope.owner_id;
    let chat = request.chat.as_ref().map(ToString::to_string);
    let chat = chat.as_deref().unwrap_or(&scope.conversation_id);
    let after = request.after();
    let limit = request.limit();
    let fetch = limit + 1;
    let since = request.since(now);
    let state = request.query.state.as_deref();
    let rows = match request.route {
        Route::Conversation => {
            let item = sqlx::query_scalar(&format!(
                "{DIRECTORY}
                 SELECT json_object({CONVERSATION_FIELDS},'settings',{SETTINGS})
                 FROM visible d {SETTINGS_JOIN} WHERE d.conversation_id=?2"
            ))
            .bind(owner)
            .bind(chat)
            .fetch_optional(tx)
            .await
            .map_err(unavailable)?;
            return one(item);
        }
        Route::Conversations => sqlx::query_as(&format!(
            "{DIRECTORY}, {DIRECTORY_PAGE}
             SELECT p.row_sequence,json_object({CONVERSATION_FIELDS},'settings',{SETTINGS})
             FROM directory_page p JOIN visible d ON d.conversation_id=p.conversation_id
             {SETTINGS_JOIN} ORDER BY p.row_sequence"
        ))
        .bind(owner).bind(after).bind(fetch).fetch_all(tx).await,
        Route::Bindings => sqlx::query_as(&format!(
            "{DIRECTORY}, candidates AS MATERIALIZED (
                 SELECT rowid AS cursor,* FROM session_bindings b INDEXED BY capability_read_bindings
                 WHERE owner_id=?1 AND rowid>?2 AND (?4 IS NULL OR state=?4)
                   AND EXISTS(SELECT 1 FROM visible v WHERE v.conversation_id=b.conversation_id)
                 ORDER BY rowid LIMIT ?3
             )
             SELECT b.cursor,json_object('conversation_id',b.conversation_id,'binding_id',b.id,
                   'role',b.role,'provider_kind',b.provider_kind,'native_session_id',substr(b.native_session_id,1,4096),
                   'state',b.state,'generation',b.generation,'deep_slot',b.deep_slot)
             FROM candidates b
             ORDER BY b.cursor"
        ))
        .bind(owner).bind(after).bind(fetch).bind(state).fetch_all(tx).await,
        Route::RunHealth => telemetry::run_health(tx, owner, after, fetch, since).await,
        Route::DeadlineCuts => {
            let rows = telemetry::deadline_cuts(
                tx, owner, after, fetch, since, can_read_inputs.then_some(scope.conversation_id.as_str())
            ).await.map_err(unavailable)?;
            let mut view = page(rows, limit)?;
            for cut in view["items"].as_array_mut().ok_or(ResourceError::Unavailable)? {
                cut["input_excerpt"] = json!(cut["input_excerpt"].as_str().and_then(input_excerpt));
                let eligible: Vec<_> = cut["result_evidence"]["items"].as_array()
                    .ok_or(ResourceError::Unavailable)?
                    .iter().filter(|row| row["disposition"] == "pending")
                    .map(|row| json!({"request_key":row["request_key"],"accepted_at_ms":row["accepted_at_ms"]}))
                    .collect();
                cut["undelivered_results"] = json!(eligible);
            }
            return Ok(view);
        }
        Route::Windows => sqlx::query_as(&format!(
            "{DIRECTORY}
             SELECT d.row_sequence,json_object('conversation_id',d.conversation_id,'window_id',w.id,
                     'generation',w.generation,'state',w.state,'expires_at_ms',w.expires_at_ms)
             FROM conversation_directory d INDEXED BY capability_read_directory
             CROSS JOIN execution_windows w ON w.id=(
                SELECT id FROM execution_windows WHERE owner_id=?1 AND conversation_id=d.conversation_id
                ORDER BY generation DESC LIMIT 1)
             WHERE d.owner_id=?1 AND d.row_sequence>?2
               AND EXISTS(SELECT 1 FROM visible v WHERE v.conversation_id=d.conversation_id)
             ORDER BY d.row_sequence LIMIT ?3"
        ))
        .bind(owner).bind(after).bind(fetch).fetch_all(tx).await,
        Route::WindowQueue => operations::window_queue(tx, owner, after, fetch, state, None).await,
        Route::QueueEntry => {
            let rows = operations::window_queue(tx, owner, 0, 1, None, request.selector.as_deref())
                .await.map_err(unavailable)?;
            return one(rows.into_iter().next().map(|(_, item)| item));
        }
        Route::Inputs => {
            let newest = request.query.newest == Some(true);
            let (comparison, order, bound) = if newest {
                ("<", "DESC", request.query.after.unwrap_or(i64::MAX))
            } else {
                (">", "ASC", after)
            };
            sqlx::query_as(&format!(
            "SELECT e.sequence,json_object('text',substr({CURRENT_TEXT},1,4096),
                    'accepted_at_ms',CAST(round(unixepoch(e.occurred_at,'subsec')*1000) AS INTEGER))
             FROM events e INDEXED BY capability_read_inputs
             CROSS JOIN messages m ON m.id=e.message_id AND m.owner_id=?1 AND m.conversation_id=?2
             CROSS JOIN message_authors a ON a.message_id=m.id
             {LATEST_REVISION}
             WHERE e.conversation_id=?2 AND e.sequence{comparison}?3 AND e.kind='message_accepted'
               AND e.occurred_at>=strftime('%Y-%m-%dT%H:%M:%fZ',?5/1000.0,'unixepoch')
               AND a.author IN ('owner','v1_owner') AND {HUMAN_INPUT}
               AND m.request_key NOT LIKE 'chat-fresh-session-%'
             ORDER BY e.sequence {order} LIMIT ?4"
            ))
            .bind(owner).bind(chat).bind(bound).bind(fetch).bind(since).fetch_all(tx).await
        }
        Route::Posts => return operations::posts(tx, scope, request, since, can_read_operator_posts).await,
        Route::Activity => telemetry::activity(tx, owner, after, fetch, since).await,
        Route::Message => {
            let item = sqlx::query_scalar(
                "SELECT json_object('message_id',m.id,'event_id',e.id,
                     'admitted',json(CASE WHEN i.admitted_run_id IS NOT NULL OR i.admitted_fixture_run_id IS NOT NULL
                         OR EXISTS(SELECT 1 FROM production_runs r WHERE r.message_id=m.id AND r.role='deep' LIMIT 1)
                         THEN 'true' ELSE 'false' END),
                     'inbox_state',i.state,'run_states',json((SELECT json_group_array(state) FROM (
                         SELECT state FROM (
                             SELECT * FROM (SELECT r.rowid AS cursor,r.state FROM production_runs r
                                 WHERE r.message_id=m.id AND r.owner_id=m.owner_id AND r.conversation_id=m.conversation_id
                                 ORDER BY r.rowid DESC LIMIT 100)
                             UNION ALL
                             SELECT r.rowid,r.state FROM production_runs r
                                 WHERE r.id=i.admitted_run_id AND r.owner_id=m.owner_id AND r.conversation_id=m.conversation_id
                                   AND r.message_id<>m.id
                         ) ORDER BY cursor DESC LIMIT 100))))
                 FROM messages m
                 LEFT JOIN events e ON e.owner_id=m.owner_id AND e.conversation_id=m.conversation_id
                    AND e.message_id=m.id AND e.kind='message_accepted'
                 LEFT JOIN reasoning_inbox i ON i.conversation_id=m.conversation_id AND i.message_id=m.id
                 WHERE m.owner_id=?1 AND m.conversation_id=?2 AND m.request_key=?3",
            )
            .bind(owner)
            .bind(chat)
            .bind(request.selector.as_deref())
            .fetch_optional(tx)
            .await
            .map_err(unavailable)?;
            return one(item);
        }
        Route::Timers => return page(operations::timers(tx, owner, after, fetch).await?, limit),
        Route::Timer => return operations::timer(tx, owner, chat, request).await,
        Route::Execution => return coordination::execution(tx, owner, chat, request.query.run_id).await,
        Route::HeldInputs => return coordination::held_inputs(tx, owner, chat, after, limit).await,
        Route::AcceptedResults => return coordination::accepted_results(tx, owner, chat, after, limit).await,
        Route::ResultPayload => return coordination::result_payload(tx, scope, request).await,
        Route::HandoffStatus => return coordination::handoff_status(tx, owner, chat, now).await,
        Route::TimerPauses => {
            let min = now.saturating_add(request.query.min_days.unwrap_or(2) * 86_400_000);
            operations::timer_pauses(tx, owner, after, fetch, min).await
        }
        Route::GrantCheck => {
            let check = request.grant.as_ref().ok_or(ResourceError::Invalid)?;
            return operations::grant_check(tx, owner, chat, check).await;
        }
        Route::ProviderPolicy => {
            let rules = sqlx::query_as(
                "SELECT rowid,json_quote(rule_id) FROM conversation_provider_policy_matches INDEXED BY capability_read_policy
                 WHERE owner_id=?1 AND conversation_id=?2 AND rowid>?3 ORDER BY rowid LIMIT ?4",
            )
            .bind(owner).bind(chat).bind(after).bind(fetch).fetch_all(&mut *tx).await.map_err(unavailable)?;
            let settings: String = sqlx::query_scalar(&format!(
                "SELECT {SETTINGS} FROM conversation_directory d {SETTINGS_JOIN}
                 WHERE d.owner_id=?1 AND d.conversation_id=?2"
            ))
            .bind(owner).bind(chat).fetch_one(tx).await.map_err(unavailable)?;
            let mut view = page(rules, limit)?;
            view["rule_ids"] = std::mem::take(&mut view["items"]);
            view.as_object_mut().expect("page object").remove("items");
            view["settings"] = parse_json(&settings)?;
            return Ok(view);
        }
    };
    page(rows.map_err(unavailable)?, limit)
}

fn input_excerpt(text: &str) -> Option<String> {
    let text = if text.starts_with("[Chat rules ") {
        text.split_once(']')?.1
    } else {
        text
    };
    let mut normalized = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .collect::<Vec<_>>();
    if normalized.len() > 140 {
        normalized.truncate(139);
        normalized.push('…');
    }
    (!normalized.is_empty()).then(|| normalized.into_iter().collect())
}

// A part edit cannot be overlaid onto a merged input. Withhold its text until
// there is a later full revision, which supplies the entire current body.
const LATEST_REVISION: &str = "LEFT JOIN message_revisions v ON v.id=(
    SELECT id FROM message_revisions WHERE target_message_id=m.id AND part=0
    ORDER BY revision DESC LIMIT 1)";
const CURRENT_TEXT: &str = "CASE WHEN v.id IS NULL THEN m.text ELSE v.text END";
const HUMAN_INPUT: &str = "a.author IN ('owner','member','v1_owner')
    AND m.request_key NOT LIKE 'automatic-%' AND m.request_key NOT LIKE 'timer:%'
    AND m.request_key NOT LIKE 'message-revision:%'
    AND NOT EXISTS(SELECT 1 FROM message_revisions WHERE notice_message_id=m.id)
    AND NOT EXISTS(SELECT 1 FROM source_admission_fences WHERE message_id=m.id)
    AND v.kind IS NOT 'delete'
    AND NOT EXISTS(SELECT 1 FROM message_revisions
        WHERE target_message_id=m.id AND revision>coalesce(v.revision,0) AND part=1)
    AND NOT EXISTS(SELECT 1 FROM owner_input_retirements
        WHERE message_id=coalesce(v.notice_message_id,m.id))";
