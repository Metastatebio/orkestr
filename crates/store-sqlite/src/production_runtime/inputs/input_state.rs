//! What became of one accepted input. A read only: a sender that keeps its own
//! list (the peer-note tool) asks before it says "the chat already has this".
use super::execution_window::DEAD_CLAIM;
use super::*;
use orkestr_v2_contracts::{ConversationId, MessageId};

/// Core starts no waiting input by itself after this age
/// (`execution_window::stranded::requeue`).
const STARTS_WITHIN_MS: i64 = 86_400_000;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct InputState {
    /// `waiting`, `running`, `done`, `not_run` (it never runs) or `failed`
    /// (its turn ended without an answer and nothing continues it).
    pub state: &'static str,
    /// Why it never runs.
    pub reason: Option<String>,
}

impl Store {
    pub async fn input_state_for_browser(
        &self,
        credential: &str,
        conversation: &ConversationId,
        message: &MessageId,
    ) -> Result<InputState> {
        if self.authority.is_some() || credential.is_empty() || credential.len() > 1024 {
            return Err(RuntimeStoreError::Unauthorized);
        }
        let mut tx = self.pool.begin().await.map_err(db)?;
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
        let row = sqlx::query(&format!(
            "SELECT CASE WHEN {DEAD_CLAIM} THEN 'queued' ELSE i.state END AS inbox,x.reason,q.state AS queue,q.withdrawal,
                    EXISTS(SELECT 1 FROM execution_window_inputs w WHERE w.event_id=i.event_id) AS in_window,
                    EXISTS(SELECT 1 FROM ordinary_input_holds h WHERE h.event_id=i.event_id) AS held,
                    unixepoch('now','subsec')*1000-unixepoch(e.occurred_at,'subsec')*1000>?4 AS old,
                    (SELECT r.state FROM production_runs r WHERE r.event_id=i.event_id AND r.role='deep'
                      ORDER BY r.rowid DESC LIMIT 1) AS run,
                    EXISTS(SELECT 1 FROM production_runs r JOIN source_admission_fences f ON f.source_run_id=r.id
                      WHERE r.event_id=i.event_id) AS continued
               FROM messages m JOIN reasoning_inbox i ON i.message_id=m.id JOIN events e ON e.id=i.event_id
               LEFT JOIN owner_input_retirements x ON x.message_id=m.id
               LEFT JOIN execution_window_queue q ON q.event_id=i.event_id
              WHERE m.owner_id=?1 AND m.conversation_id=?2 AND m.id=?3",
        ))
        .bind(owner.to_string())
        .bind(conversation.to_string())
        .bind(message.to_string())
        .bind(STARTS_WITHIN_MS)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
        .ok_or(RuntimeStoreError::NotFound)?;
        tx.commit().await.map_err(db)?;
        let text = |name: &str| row.get::<Option<String>, _>(name);
        let known = |state| InputState {
            state,
            reason: None,
        };
        let never = |reason: String| InputState {
            state: "not_run",
            reason: Some(reason),
        };
        Ok(match (text("run").as_deref(), text("inbox").as_deref()) {
            (Some("succeeded"), _) => known("done"),
            (Some("failed" | "blocked" | "cancelled"), _) if row.get::<bool, _>("continued") => {
                known("running")
            }
            (Some("failed" | "blocked" | "cancelled"), _) => known("failed"),
            (Some(_), _) => known("running"),
            (None, Some("retired")) => {
                never(text("reason").unwrap_or_else(|| "retired".to_owned()))
            }
            (None, Some("queued")) => {
                let queue = text("queue");
                let withdrawal = text("withdrawal");
                if row.get::<bool, _>("in_window")
                    || row.get::<bool, _>("held")
                    || queue.as_deref() == Some("queued")
                {
                    known("waiting")
                } else if queue.as_deref() == Some("withdrawn")
                    && withdrawal.as_deref() != Some("reconciliation_required")
                {
                    never("withdrawn".into())
                } else if row.get::<bool, _>("old") {
                    never("too_old".into())
                } else {
                    known("waiting")
                }
            }
            // Claimed for a turn, or taken in by a running one.
            (None, Some("claimed")) => known("running"),
            (None, _) => known("done"),
        })
    }
}
