use super::*;
use serde_json::json;

mod operations;
mod telemetry;

// All owner-wide queries also exclude restricted threads. The cursor is
// independent of editable names and timestamps, and never grants authority.
const DIRECTORY: &str = "
WITH visible AS (
    SELECT d.*,
        EXISTS(SELECT 1 FROM whatsapp_chat_provisions w
            WHERE w.owner_id=d.owner_id AND w.conversation_id=d.conversation_id AND w.archived=1) AS archived
    FROM conversation_directory d WHERE d.owner_id=?1
      AND NOT EXISTS(SELECT 1 FROM restricted_threads r WHERE r.conversation_id=d.conversation_id AND r.enabled=1)
)
";

const SETTINGS: &str = "json_object(
    'provider',coalesce(s.provider,'codex'), 'provider_generation',coalesce(s.provider_generation,0),
    'model',substr(s.model,1,128), 'reasoning_effort',substr(s.reasoning_effort,1,64),
    'revision',coalesce(s.revision,0),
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
            "{DIRECTORY}
             SELECT d.row_sequence,json_object({CONVERSATION_FIELDS},'settings',{SETTINGS})
             FROM visible d {SETTINGS_JOIN} WHERE d.row_sequence>?2 ORDER BY d.row_sequence LIMIT ?3"
        ))
        .bind(owner).bind(after).bind(fetch).fetch_all(tx).await,
        Route::Bindings => sqlx::query_as(&format!(
            "{DIRECTORY}
             SELECT b.rowid,json_object('conversation_id',b.conversation_id,'binding_id',b.id,
               'role',b.role,'provider_kind',b.provider_kind,'native_session_id',substr(b.native_session_id,1,4096),
               'state',b.state,'generation',b.generation,'deep_slot',b.deep_slot)
             FROM session_bindings b JOIN visible d ON d.conversation_id=b.conversation_id
             WHERE b.owner_id=?1 AND b.rowid>?2 AND (?4 IS NULL OR b.state=?4)
             ORDER BY b.rowid LIMIT ?3"
        ))
        .bind(owner).bind(after).bind(fetch).bind(state).fetch_all(tx).await,
        Route::RunHealth => telemetry::run_health(tx, owner, after, fetch, since).await,
        Route::DeadlineCuts => telemetry::deadline_cuts(tx, owner, after, fetch, since, can_read_inputs.then_some(scope.conversation_id.as_str())).await,
        Route::Windows => sqlx::query_as(&format!(
            "{DIRECTORY}
             SELECT d.row_sequence,json_object('conversation_id',d.conversation_id,'window_id',w.id,
                 'generation',w.generation,'state',w.state)
             FROM visible d JOIN execution_windows w ON w.id=(
                SELECT id FROM execution_windows WHERE owner_id=?1 AND conversation_id=d.conversation_id
                ORDER BY generation DESC LIMIT 1)
             WHERE d.row_sequence>?2 ORDER BY d.row_sequence LIMIT ?3"
        ))
        .bind(owner).bind(after).bind(fetch).fetch_all(tx).await,
        Route::WindowQueue => operations::window_queue(tx, owner, after, fetch, state).await,
        Route::Inputs => sqlx::query_as(&format!(
            "SELECT e.sequence,json_object('text',substr(m.text,1,4096),
                    'accepted_at_ms',CAST(round(unixepoch(e.occurred_at,'subsec')*1000) AS INTEGER))
             FROM events e JOIN messages m ON m.id=e.message_id AND m.owner_id=e.owner_id
             JOIN message_authors a ON a.message_id=m.id
             WHERE e.owner_id=?1 AND e.conversation_id=?2 AND e.sequence>?3 AND e.kind='message_accepted'
                AND e.occurred_at>=strftime('%Y-%m-%dT%H:%M:%fZ',?5/1000.0,'unixepoch')
                AND a.author IN ('owner','v1_owner') AND {HUMAN_INPUT}
             ORDER BY e.sequence LIMIT ?4"
        ))
        .bind(owner).bind(chat).bind(after).bind(fetch).bind(since).fetch_all(tx).await,
        Route::Posts => {
            let selected = request.query.conversation.as_ref().map(ToString::to_string);
            // Text requires the extra permission and an explicit, invocation-scoped
            // conversation selector. An all-posts grant alone only returns metadata.
            let author = request.query.author.as_deref();
            let text = can_read_operator_posts && selected.as_ref() == Some(&scope.conversation_id)
                && author == Some("operator");
            sqlx::query_as(&format!(
                "{DIRECTORY}
                 SELECT p.rowid,json_patch(json_object('conversation_id',p.conversation_id,
                   'post_id',p.id,'author',p.author,'created_ms',p.created_ms,
                   'delivered_ms',p.delivered_ms,'request_key',p.request_key,'after_sequence',p.after_sequence),
                   CASE WHEN ?7 THEN json_object('text',p.text) ELSE '{{}}' END)
                 FROM conversation_posts p JOIN visible d ON d.conversation_id=p.conversation_id
                 WHERE p.owner_id=?1 AND p.rowid>?2 AND p.created_ms>=?4
                   AND (?5 IS NULL OR p.author=?5) AND (?6 IS NULL OR p.conversation_id=?6)
                 ORDER BY p.rowid LIMIT ?3"
            ))
            .bind(owner).bind(after).bind(fetch).bind(since).bind(author).bind(selected)
            .bind(text).fetch_all(tx).await
        }
        Route::Activity => telemetry::activity(tx, owner, after, fetch).await,
        Route::Message => {
            let item = sqlx::query_scalar(
                "SELECT json_object('message_id',m.id,'event_id',e.id,
                     'admitted',json(CASE WHEN i.admitted_run_id IS NOT NULL OR i.admitted_fixture_run_id IS NOT NULL
                         OR EXISTS(SELECT 1 FROM production_runs r WHERE r.message_id=m.id AND r.role='deep')
                         THEN 'true' ELSE 'false' END),
                     'inbox_state',i.state,'run_states',json((SELECT json_group_array(state) FROM (
                         SELECT r.state FROM production_runs r
                         WHERE r.owner_id=m.owner_id AND r.conversation_id=m.conversation_id
                           AND (r.message_id=m.id OR r.id=i.admitted_run_id)
                         ORDER BY r.rowid DESC LIMIT 100))))
                 FROM messages m
                 LEFT JOIN events e ON e.owner_id=m.owner_id AND e.conversation_id=m.conversation_id
                    AND e.message_id=m.id AND e.kind='message_accepted'
                 LEFT JOIN reasoning_inbox i ON i.conversation_id=m.conversation_id AND i.message_id=m.id
                 WHERE m.owner_id=?1 AND m.conversation_id=?2 AND m.request_key=?3",
            )
            .bind(owner)
            .bind(chat)
            .bind(request.message_key.as_deref())
            .fetch_optional(tx)
            .await
            .map_err(unavailable)?;
            return one(item);
        }
        Route::Timers => operations::timers(tx, owner, after, fetch).await,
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
                "SELECT rowid,json_quote(rule_id) FROM conversation_provider_policy_matches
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

const HUMAN_INPUT: &str = "a.author IN ('owner','member','v1_owner')
    AND m.request_key NOT LIKE 'automatic-%' AND m.request_key NOT LIKE 'timer:%'
    AND NOT EXISTS(SELECT 1 FROM source_admission_fences WHERE message_id=m.id)";
