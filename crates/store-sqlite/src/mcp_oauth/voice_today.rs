//! What waits for the owner, for the Today screen of the voice app: questions
//! and blockers of the chats a voice key may read, and the Inbox entries that
//! need an action. Texts are cleaned like all others a voice key gets.
use super::{
    bridge_tools::{ToolResult, FAILED},
    voice::{reachable, voice_on},
    voice_context::clean,
};
use crate::{
    ledger::waiting,
    operator_alerts::{named_chats, needs_owner},
    Store,
};
use orkestr_v2_contracts::{ledger::BlockedOn, task_center::Blocked};
use serde_json::{json, Value};
use std::collections::HashMap;

/// Rows of one group.
const ROWS: usize = 20;
const TEXT: usize = 300;
const WEEK_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// The rows that fit, and how many more the web app has.
fn group(mut rows: Vec<Value>, more: usize) -> Value {
    let cut = rows.len().saturating_sub(ROWS);
    rows.truncate(ROWS);
    json!({"rows":rows,"more":more + cut})
}

/// Who must act, as far as it is known.
fn waits_for(on: Option<&BlockedOn>) -> Option<String> {
    Some(match on? {
        BlockedOn::Owner => "Waits for you".into(),
        BlockedOn::Chat(name) => format!("Waits for the chat {}", clean(name, 80)),
        BlockedOn::Person(name) | BlockedOn::Machine(name) => {
            format!("Waits for {}", clean(name, 80))
        }
    })
}

/// Like the list in the web app: names nobody and was not checked for a week.
fn old(row: &Blocked, now: i64) -> bool {
    row.on.is_none() && row.checked_ms.is_none_or(|at| now - at >= WEEK_MS)
}

impl Store {
    /// A group that cannot be read is null, never empty.
    pub async fn mcp_voice_today(
        &self,
        key: &str,
        resource: &str,
        now_ms: i64,
    ) -> ToolResult<Value> {
        let mut tx = self.pool.begin().await.map_err(|_| FAILED)?;
        let voice = voice_on(&mut tx, key, resource, now_ms).await?;
        let owner = &voice.grant.owner_id;
        let chats: HashMap<_, _> = (reachable(&mut tx, owner).await?.into_iter())
            .map(|chat| (chat.conversation_id, clean(&chat.name, 80)))
            .collect();
        let (needs, blocked) = waiting(&mut tx, owner, now_ms).await.map_err(|_| FAILED)?;

        let questions = needs.as_ref().map(|needs| {
            let rows = needs.requests.iter().filter_map(|row| {
                let request = &row.item.request;
                let id = request.conversation_id.to_string();
                Some(
                    json!({"title":chats.get(&id)?,"text":clean(&request.question, TEXT),
                    "more":row.more,"since_ms":request.created_ms,
                    "link":format!("/#conversation/{id}/request/{}", request.id)}),
                )
            });
            let rows: Vec<_> = rows.collect();
            // A question in a chat this key may not read is only counted.
            let hidden = needs.requests.len() - rows.len();
            group(rows, needs.remaining as usize + hidden)
        });
        let named = named_chats(&mut tx, owner).await.map_err(|_| FAILED)?;
        let open: i64 = sqlx::query_scalar(&format!(
            "SELECT count(*) FROM operator_alerts WHERE owner_id=? AND {}",
            needs_owner()
        ))
        .bind(owner)
        .fetch_one(&mut *tx)
        .await
        .map_err(|_| FAILED)?;
        // So is an entry about such a chat.
        let closed = |alert: &str| {
            let mut own = named.iter().filter(|(id, _)| id == alert);
            own.any(|(_, chat)| !chats.contains_key(chat))
        };
        let inbox = needs.as_ref().map(|needs| {
            let alerts = needs.alerts.iter().filter(|alert| !closed(&alert.id));
            let rows = alerts.map(|alert| {
                json!({"title":clean(&alert.title, 160),
                    "text":clean(alert.action.as_deref().unwrap_or_default(), TEXT),
                    "since_ms":alert.since_ms,"link":"/#ledger/alerts"})
            });
            let rows: Vec<_> = rows.collect();
            let more = (open as usize).saturating_sub(rows.len());
            group(rows, more)
        });
        let blockers = blocked.map(|mut rows| {
            rows.retain(|row| chats.contains_key(&row.conversation.id.to_string()));
            let all = rows.len();
            rows.retain(|row| !old(row, now_ms));
            let older = all - rows.len();
            rows.sort_by_key(|row| row.on != Some(BlockedOn::Owner));
            let rows = rows.iter().map(|row| {
                let id = row.conversation.id.to_string();
                json!({"title":chats[&id],"text":clean(&row.text, TEXT),
                    "note":waits_for(row.on.as_ref()),"goal":clean(&row.title, 120),
                    "since_ms":row.since_ms,"link":format!("/#conversation/{id}")})
            });
            group(rows.collect(), older)
        });
        Ok(json!({"read_ms":now_ms,"questions":questions,"blockers":blockers,"inbox":inbox}))
    }
}
