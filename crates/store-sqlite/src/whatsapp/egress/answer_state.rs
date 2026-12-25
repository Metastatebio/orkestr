//! What still becomes of one message of a conversation, from the queue, its
//! runs and their acceptances. The observer asks this instead of counting
//! hours, and the sender asks it before a queued status line goes out.
use super::*;
use crate::production_runtime::cut_turn::{awaited, CARRIERS_SQL};

/// The Deep work of one message.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AnswerState {
    /// The message still waits for its turn.
    pub waiting: bool,
    /// Its Deep runs, in ID order.
    pub runs: Vec<String>,
    /// One of them still works or waits for acceptance.
    pub live: bool,
    /// An answer of one of them was accepted.
    pub accepted: bool,
    /// A release cut it and Core takes it on again.
    pub cut: bool,
    /// Its process went away and nothing takes it on again: whatever it did,
    /// no answer follows.
    pub lost: bool,
}

/// The queued lines that say what the chat does right now. The sender checks
/// each against Core's runs before it goes out.
pub const STATUS_LINES: [&str; 4] = [
    "heartbeat",
    "heartbeat_waiting",
    "activity_running",
    "activity_missing",
];

/// What a queued status line may still say about its conversation.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StatusState {
    /// A Deep run holds a valid lease.
    pub alive: bool,
    /// A message waits or a Deep run has not ended.
    pub unfinished: bool,
    /// The messages that wait for their turn, each with the messages it
    /// repeats: a line is keyed by the first one.
    pub waiting: Vec<String>,
}

impl Store {
    pub async fn whatsapp_answer_state(
        &self,
        owner: &str,
        conversation: &str,
        message: &str,
    ) -> Result<AnswerState> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let waiting: bool = sqlx::query_scalar(&format!(
            "SELECT EXISTS(SELECT 1 FROM reasoning_inbox i
             WHERE i.message_id IN ({CARRIERS_SQL}) AND i.state IN ('queued','claimed'))"
        ))
        .bind(owner)
        .bind(conversation)
        .bind(message)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        let rows: Vec<(String, bool, bool, bool)> = sqlx::query_as(&format!(
            "SELECT r.id, r.state IN ('starting','running','cancel_requested','awaiting_acceptance'),
                    a.run_id IS NOT NULL,
                    EXISTS(SELECT 1 FROM production_run_lapses l WHERE l.run_id=r.id AND l.cause='lease_expired_process_gone')
             FROM production_runs r
             LEFT JOIN production_acceptances a ON a.run_id=r.id
             WHERE r.message_id IN ({CARRIERS_SQL}) AND r.owner_id=?1 AND r.conversation_id=?2 AND r.role='deep'
             ORDER BY r.id"
        ))
        .bind(owner)
        .bind(conversation)
        .bind(message)
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        let live = rows.iter().any(|(_, live, _, _)| *live);
        let accepted = rows.iter().any(|(_, _, accepted, _)| *accepted);
        let lapsed = rows.last().is_some_and(|(_, _, _, lapsed)| *lapsed);
        let runs: Vec<String> = rows.into_iter().map(|(run, _, _, _)| run).collect();
        let ended = !waiting && !live && !accepted;
        let cut = ended && awaited(&mut tx, &runs).await?;
        Ok(AnswerState {
            waiting,
            live,
            accepted,
            cut,
            lost: ended && !cut && lapsed,
            runs,
        })
    }

    pub async fn whatsapp_status_state(
        &self,
        owner: &str,
        conversation: &str,
    ) -> Result<StatusState> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let (alive, unfinished) = sqlx::query_as(
            "SELECT EXISTS(SELECT 1 FROM production_runs r
                    WHERE r.owner_id=?1 AND r.conversation_id=?2 AND r.role='deep'
                      AND r.state IN ('starting','running')
                      AND r.lease_deadline_ms>unixepoch('now','subsec')*1000),
                    EXISTS(SELECT 1 FROM production_runs r
                    WHERE r.owner_id=?1 AND r.conversation_id=?2 AND r.role='deep'
                      AND r.state IN ('starting','running','cancel_requested','awaiting_acceptance'))
                    OR EXISTS(SELECT 1 FROM reasoning_inbox i
                    WHERE i.conversation_id=?2 AND i.state IN ('queued','claimed'))",
        )
        .bind(owner)
        .bind(conversation)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        let waiting = sqlx::query_scalar(
            "WITH RECURSIVE line(id) AS (
               SELECT i.message_id FROM reasoning_inbox i JOIN messages m ON m.id=i.message_id
                WHERE i.conversation_id=?2 AND m.owner_id=?1 AND i.state='queued'
               UNION SELECT t.retry_of FROM message_retries t JOIN line ON t.message_id=line.id)
             SELECT id FROM line ORDER BY id",
        )
        .bind(owner)
        .bind(conversation)
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        Ok(StatusState {
            alive,
            unfinished,
            waiting,
        })
    }
}
