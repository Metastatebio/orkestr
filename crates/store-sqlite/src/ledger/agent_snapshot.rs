//! One canonical read for the scoped snapshot endpoint and turn orientation.
//! The caller establishes the conversation scope before entering this helper.
use super::rows::{requests_with_answers, task, TASK_SELECT};
use super::*;

/// The requests an owner's message or its quote names. What WhatsApp shows of a message Core does
/// not know names none: it can be old, and nothing vouches for it.
pub(super) fn named_numbers(text: &str) -> Vec<i64> {
    let known: Vec<&str> = text
        .split("\n\n")
        .filter(|paragraph| !paragraph.contains(crate::whatsapp::ingress::QUOTED_BY_WHATSAPP))
        .collect();
    let mut numbers = super::binding_text::request_numbers(&known.join("\n\n"));
    let words = super::binding_text::body(text);
    numbers.extend(super::bind_approval::plain_numbers(words));
    numbers
}

/// The open approvals of other chats that the owner's own message `input`, or
/// its quote, names.
pub(super) async fn named_elsewhere(
    c: &mut Conn,
    owner: &str,
    conversation: &ConversationId,
    input: Uuid,
) -> Result<Vec<LedgerRequest>> {
    let text: Option<String> = sqlx::query_scalar(
        "SELECT m.text FROM messages m JOIN message_authors a ON a.message_id=m.id AND a.author='owner'
         WHERE m.id=? AND m.owner_id=? AND m.conversation_id=?",
    )
    .bind(input.to_string())
    .bind(owner)
    .bind(conversation.to_string())
    .fetch_optional(&mut *c)
    .await
    .map_err(unavailable)?;
    let numbers = text.map_or_else(Vec::new, |text| named_numbers(&text));
    if numbers.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query("SELECT * FROM ledger_requests WHERE owner_id=? AND conversation_id<>? AND kind='approval' AND state IN ('open','response_received') AND number IN (SELECT value FROM json_each(?)) ORDER BY number")
        .bind(owner).bind(conversation.to_string())
        .bind(serde_json::to_string(&numbers).map_err(unavailable)?)
        .fetch_all(&mut *c).await.map_err(unavailable)?;
    requests_with_answers(c, owner, &rows).await
}

const REQUEST_WINDOW_MS: i64 = 86_400_000;

pub(crate) async fn read(
    c: &mut Conn,
    owner: &str,
    conversation: &ConversationId,
    run: Option<Uuid>,
    input: Option<Uuid>,
    now: i64,
) -> Result<LedgerAgentSnapshot> {
    let here = conversation.to_string();
    let enrolled = enrolled(c, owner, &here).await?;
    let rows = sqlx::query(&format!("{TASK_SELECT} WHERE t.owner_id=? AND t.conversation_id=? AND t.lifecycle NOT IN ('completed','cancelled') ORDER BY t.priority DESC, t.number LIMIT ?"))
        .bind(owner).bind(&here).bind(i64::from(LEDGER_PAGE_MAX))
        .fetch_all(&mut *c).await.map_err(unavailable)?;
    let tasks = rows.iter().map(task).collect::<Result<Vec<_>>>()?;
    // Identical ordering to the agent API: unresolved requests precede the
    // recently resolved ones. Reading is never a request acknowledgement.
    let rows = sqlx::query("SELECT * FROM ledger_requests WHERE owner_id=? AND conversation_id=? AND (state IN ('open','response_received') OR updated_ms>=?) ORDER BY state IN ('open','response_received') DESC, number DESC LIMIT ?")
        .bind(owner).bind(&here).bind(now - REQUEST_WINDOW_MS)
        .bind(i64::from(LEDGER_PAGE_MAX)).fetch_all(&mut *c).await.map_err(unavailable)?;
    let requests = requests_with_answers(c, owner, &rows).await?;
    let goals = super::goals::list(c, owner, &here, now).await?;
    let turn_dispositions = super::disposition::snapshot(c, owner, &here).await?;
    let current_work = match (run, input) {
        (Some(run), Some(input)) if enrolled => Some(
            super::current_work::read(c, owner, &here, run, input, now)
                .await
                .unwrap_or_else(|_| {
                    super::current_work::unavailable_state(conversation.0, run, input)
                }),
        ),
        _ => None,
    };
    Ok(LedgerAgentSnapshot {
        current_work,
        turn_dispositions,
        conversation_id: conversation.0,
        run_id: run,
        enrolled,
        goals_enabled: goals.goals_enabled,
        goals: goals.goals,
        goals_total: goals.total,
        input_message_id: input,
        tasks,
        requests,
        named_elsewhere: Vec::new(),
        snapshot_sequence: event_sequence(c, owner).await?,
    })
}
