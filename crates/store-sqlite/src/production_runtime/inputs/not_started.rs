//! Accepted messages that no turn took and that Core does not start by itself.
use super::execution_window::{NEVER_RAN, SCAN_MAX_AGE_MS};
use super::*;
use orkestr_v2_contracts::{ConversationId, MessageId};

#[derive(sqlx::FromRow)]
pub(crate) struct NotStartedInput {
    pub conversation_id: String,
    pub message_id: String,
    pub text: String,
    pub since_ms: i64,
    pub held: bool,
}

/// Oldest first. A message that still has its place in the queue is waiting,
/// and one that Core puts back by itself within a day is not listed yet.
pub(crate) async fn not_started(
    c: &mut SqliteConnection,
    owner: &str,
    now: i64,
) -> Result<Vec<NotStartedInput>> {
    let at = cut_release::occurred_ms("e");
    sqlx::query_as(&format!(
        "SELECT * FROM (
           SELECT i.conversation_id,i.message_id,substr(m.text,1,200) AS text,{at} AS since_ms,
             EXISTS(SELECT 1 FROM ordinary_input_holds h WHERE h.event_id=i.event_id) AS held,
             q.state='withdrawn' AND q.withdrawal<>'reconciliation_required' AS withdrawn
           FROM conversations c CROSS JOIN reasoning_inbox i INDEXED BY inbox_lease
             ON i.conversation_id=c.id AND i.state='queued'
           JOIN messages m ON m.id=i.message_id JOIN events e ON e.id=i.event_id
           LEFT JOIN execution_window_queue q ON q.event_id=i.event_id
           WHERE c.owner_id=?1 AND m.actor_kind='owner' AND coalesce(q.state,'')<>'queued'
             AND NOT EXISTS(SELECT 1 FROM execution_window_inputs x WHERE x.event_id=i.event_id)
             AND {NEVER_RAN})
         WHERE ?2-since_ms>?3 OR (withdrawn AND NOT held)
         ORDER BY since_ms,message_id"
    ))
    .bind(owner)
    .bind(now)
    .bind(SCAN_MAX_AGE_MS)
    .fetch_all(c)
    .await
    .map_err(db)
}

impl Store {
    /// The owner starts one of them: it goes back in line, in its old place in
    /// its chat. `false` when it runs, ran, is held or was dropped.
    pub async fn start_input_for_browser(
        &self,
        credential: &str,
        conversation: &ConversationId,
        message: &MessageId,
    ) -> Result<bool> {
        if self.authority.is_some() || credential.is_empty() || credential.len() > 1024 {
            return Err(RuntimeStoreError::Unauthorized);
        }
        let mut tx = self.begin_writer().await?;
        let owner: String = sqlx::query_scalar(
            "SELECT owner_id FROM auth_sessions WHERE token_hash=? AND expires_at>unixepoch()",
        )
        .bind(crate::digest(credential))
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
        .ok_or(RuntimeStoreError::Unauthorized)?;
        let owner = OwnerId(owner.parse().map_err(db)?);
        crate::runtime::scope(&mut tx, &owner, conversation).await?;
        let input = retired_inputs::inbox_row(&mut tx, &owner, conversation, message)
            .await?
            .ok_or(RuntimeStoreError::NotFound)?;
        if !execution_window::requeue_unheld(&mut tx, input.get("event_id")).await? {
            return Ok(false);
        }
        execution_window::keep_order(&mut tx, &conversation.to_string()).await?;
        self.commit_inbox(tx, conversation).await.map_err(db)?;
        Ok(true)
    }
}
