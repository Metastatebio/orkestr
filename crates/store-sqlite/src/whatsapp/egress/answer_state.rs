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

/// The Deep runs of one message. The unary plus keeps the planner on the
/// message's own runs instead of every run of the conversation.
fn carried_runs() -> String {
    format!(
        "SELECT r.id, r.state IN ('starting','running','cancel_requested','awaiting_acceptance'),
                a.run_id IS NOT NULL
         FROM production_runs r
         LEFT JOIN production_acceptances a ON a.run_id=r.id
         WHERE r.message_id IN ({CARRIERS_SQL}) AND +r.owner_id=?1 AND +r.conversation_id=?2 AND r.role='deep'
         ORDER BY r.id"
    )
}

impl Store {
    pub async fn whatsapp_answer_state(
        &self,
        owner: &str,
        conversation: &str,
        message: &str,
    ) -> Result<AnswerState> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let waiting = sqlx::query_scalar(&format!(
            "SELECT EXISTS(SELECT 1 FROM reasoning_inbox i
             WHERE i.message_id IN ({CARRIERS_SQL}) AND i.state IN ('queued','claimed'))"
        ))
        .bind(owner)
        .bind(conversation)
        .bind(message)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        let rows: Vec<(String, bool, bool)> = sqlx::query_as(&carried_runs())
            .bind(owner)
            .bind(conversation)
            .bind(message)
            .fetch_all(&mut *tx)
            .await
            .map_err(db)?;
        let live = rows.iter().any(|(_, live, _)| *live);
        let accepted = rows.iter().any(|(_, _, accepted)| *accepted);
        let runs: Vec<String> = rows.into_iter().map(|(run, _, _)| run).collect();
        Ok(AnswerState {
            waiting,
            live,
            accepted,
            cut: !waiting && !live && !accepted && awaited(&mut tx, &runs).await?,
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

#[cfg(test)]
#[tokio::test]
async fn the_runs_of_one_message_are_found_by_that_message() {
    crate::query_plan_tests::assert_indexed(
        &carried_runs(),
        3,
        &["SEARCH r USING INDEX capability_read_runs_message (message_id=?)"],
    )
    .await;
}
