use super::*;

const CANDIDATE_BUDGET: i64 = 2_000;

pub(super) async fn inputs(
    tx: &mut SqliteConnection,
    owner: &str,
    chat: &str,
    request: &ReadRequest,
    since: i64,
) -> Result<Value> {
    let projection = format!(
        "SELECT e.sequence AS sequence,json_object('text',substr({CURRENT_TEXT},1,4096),
                    'accepted_at_ms',CAST(round(unixepoch(e.occurred_at,'subsec')*1000) AS INTEGER)) AS body
         FROM candidates e
         CROSS JOIN messages m ON m.id=e.message_id AND m.owner_id=?1 AND m.conversation_id=?2
         CROSS JOIN message_authors a ON a.message_id=m.id
         {LATEST_REVISION}
         WHERE unixepoch(e.occurred_at,'subsec')>=?6/1000.0
           AND a.author IN ('owner','v1_owner') AND {HUMAN_INPUT}
           AND m.request_key NOT LIKE 'chat-fresh-session-%'"
    );
    event_page(tx, owner, chat, request, since, &projection).await
}

pub(super) async fn event_page(
    tx: &mut SqliteConnection,
    owner: &str,
    chat: &str,
    request: &ReadRequest,
    since: i64,
    projection: &str,
) -> Result<Value> {
    let newest = request.query.newest == Some(true);
    let inputs = matches!(request.route, Route::Inputs);
    let (comparison, order, reverse, default) = if newest {
        ("<", "DESC", "ASC", i64::MAX)
    } else {
        (">", "ASC", "DESC", 0)
    };
    let (index, kind) = if inputs {
        (
            "INDEXED BY capability_read_inputs",
            "AND kind='message_accepted'",
        )
    } else {
        ("", "")
    };
    let bound = if let Some(resume) = request.query.resume {
        // The opaque cursor is a retained event ID. Authority and scope
        // still come from the invocation, including on the resume path.
        sqlx::query_scalar(&format!(
            "SELECT sequence FROM events WHERE id=? AND owner_id=? AND conversation_id=? {kind}"
        ))
        .bind(resume.to_string())
        .bind(owner)
        .bind(chat)
        .fetch_optional(&mut *tx)
        .await
        .map_err(unavailable)?
        .ok_or(ResourceError::NotFound)?
    } else {
        request.query.after.unwrap_or(default)
    };

    // Filter only within the bounded sequence range. Time can go backwards
    // within a chat, so an old timestamp alone cannot end the remaining seek.
    // The edge probe performs at most one extra index lookup for exhaustion.
    let sql = format!(
        "WITH candidates AS MATERIALIZED (
            SELECT id,sequence,owner_id,conversation_id,message_id,occurred_at,kind,schema_version
            FROM events {index} WHERE conversation_id=?2 AND sequence{comparison}?3 {kind}
            ORDER BY sequence {order} LIMIT ?4
         ), edge AS MATERIALIZED (
            SELECT id,sequence FROM candidates ORDER BY sequence {reverse} LIMIT 1
         ), items AS MATERIALIZED (
            {projection} ORDER BY sequence {order} LIMIT ?5
         )
         SELECT sequence,body,NULL AS cursor FROM items
         UNION ALL
         SELECT edge.sequence,NULL,edge.id FROM edge
         WHERE (SELECT count(*) FROM candidates)=?4 AND EXISTS(
             SELECT 1 FROM events {index} WHERE conversation_id=?2
                AND sequence{comparison}edge.sequence {kind}
         )
         ORDER BY 1 {order}"
    );
    let limit = request.limit();
    let query = sqlx::query_as(&sql)
        .bind(owner)
        .bind(chat)
        .bind(bound)
        .bind(CANDIDATE_BUDGET)
        .bind(limit + 1);
    let query = if inputs { query.bind(since) } else { query };
    let rows: Vec<(i64, Option<String>, Option<String>)> =
        query.fetch_all(tx).await.map_err(unavailable)?;
    let mut items = Vec::new();
    let mut edge = None;
    for (sequence, body, cursor) in rows {
        if let Some(body) = body {
            items.push((sequence, body));
        } else {
            edge = cursor.map(|id| (sequence, id));
        }
    }

    let mut output = page(items, limit)?;
    // A normal page cursor takes priority. An unreturned match inside the
    // scanned range must be visible on the next page.
    let resume = edge.filter(|_| output["next_after"].is_null());
    output["incomplete"] = json!(resume.is_some());
    output["resume_cursor"] = json!(resume.as_ref().map(|(_, id)| id));
    if let Some((sequence, _)) = resume {
        // Older callers can still advance with their existing keyset field.
        output["next_after"] = json!(sequence);
    }
    Ok(output)
}
