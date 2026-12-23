//! What still becomes of one message of a conversation, from the queue, its
//! runs and their acceptances. The observer asks this instead of counting
//! hours, and the sender asks it before a queued status line goes out.
use super::*;

/// The Deep work of one message.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AnswerState {
    /// The message still waits for its turn.
    pub waiting: bool,
    /// Its Deep runs, in ID order.
    pub runs: Vec<String>,
    /// One of them still works or waits for acceptance.
    pub live: bool,
    /// When its latest accepted answer was accepted.
    pub accepted_ms: Option<i64>,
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
        let waiting = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM reasoning_inbox i JOIN messages m ON m.id=i.message_id
             WHERE i.message_id=?3 AND m.owner_id=?1 AND m.conversation_id=?2
               AND i.state IN ('queued','claimed'))",
        )
        .bind(owner)
        .bind(conversation)
        .bind(message)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        let rows: Vec<(String, bool, Option<i64>)> = sqlx::query_as(
            "SELECT r.id, r.state IN ('starting','running','cancel_requested','awaiting_acceptance'),
                    CAST(round(unixepoch(e.occurred_at,'subsec')*1000) AS INTEGER)
             FROM production_runs r
             LEFT JOIN production_acceptances a ON a.run_id=r.id
             LEFT JOIN events e ON e.id=a.event_id
             WHERE r.message_id=?3 AND r.owner_id=?1 AND r.conversation_id=?2 AND r.role='deep'
             ORDER BY r.id",
        )
        .bind(owner)
        .bind(conversation)
        .bind(message)
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        Ok(AnswerState {
            waiting,
            live: rows.iter().any(|(_, live, _)| *live),
            accepted_ms: rows.iter().filter_map(|(_, _, at)| *at).max(),
            runs: rows.into_iter().map(|(run, _, _)| run).collect(),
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
