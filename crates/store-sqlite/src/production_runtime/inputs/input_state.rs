//! What became of one accepted input. A read only: a sender that keeps its own
//! list (the peer-note tool) asks before it says "the chat already has this".
use super::execution_window::DEAD_CLAIM;
use super::*;
use orkestr_v2_contracts::{ConversationId, MessageId};

/// Core starts no waiting input by itself after this age
/// (`execution_window::stranded::requeue`).
const STARTS_WITHIN_MS: i64 = 86_400_000;

/// Continuations of one input that are followed at most.
const FOLLOWED: usize = 32;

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
        let (mut state, mut run) = one(&mut tx, &owner, conversation, &message.to_string())
            .await?
            .ok_or(RuntimeStoreError::NotFound)?;
        // A turn that was cut or failed is not the end while another input continues it.
        for _ in 0..FOLLOWED {
            let Some(ended) = run.filter(|_| state.state == "failed") else {
                break;
            };
            if super::cut_turn::awaited(&mut tx, std::slice::from_ref(&ended)).await? {
                state = known("waiting");
                break;
            }
            let answer = crate::ledger::fence::answer("f.message_id");
            let next: Option<String> = sqlx::query_scalar(&format!(
                "SELECT f.message_id FROM source_admission_fences f JOIN messages m ON m.id=f.message_id
                  WHERE f.source_run_id=? AND NOT {answer} ORDER BY m.sequence DESC LIMIT 1"
            ))
            .bind(&ended)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
            let Some(next) = next else { break };
            match one(&mut tx, &owner, conversation, &next).await? {
                // Never run: nothing continues the turn that ended.
                Some((follower, _)) if follower.state == "not_run" => break,
                Some(follower) => (state, run) = follower,
                None => break,
            }
        }
        tx.commit().await.map_err(db)?;
        Ok(state)
    }
}

fn known(state: &'static str) -> InputState {
    InputState {
        state,
        reason: None,
    }
}

/// The state of `message` by itself, and its latest Deep run.
async fn one(
    tx: &mut SqliteConnection,
    owner: &OwnerId,
    conversation: &ConversationId,
    message: &str,
) -> Result<Option<(InputState, Option<String>)>> {
    let Some(row) = sqlx::query(&format!(
            "SELECT CASE WHEN {DEAD_CLAIM} THEN 'queued' ELSE i.state END AS inbox,x.reason,q.state AS queue,q.withdrawal,
                    EXISTS(SELECT 1 FROM execution_window_inputs w WHERE w.event_id=i.event_id) AS in_window,
                    EXISTS(SELECT 1 FROM ordinary_input_holds h WHERE h.event_id=i.event_id) AS held,
                    unixepoch('now','subsec')*1000-unixepoch(e.occurred_at,'subsec')*1000>?4 AS old,
                    (SELECT r.state FROM production_runs r WHERE r.event_id=i.event_id AND r.role='deep'
                      ORDER BY r.rowid DESC LIMIT 1) AS run,
                    (SELECT r.id FROM production_runs r WHERE r.event_id=i.event_id AND r.role='deep'
                      ORDER BY r.rowid DESC LIMIT 1) AS run_id
               FROM messages m JOIN reasoning_inbox i ON i.message_id=m.id JOIN events e ON e.id=i.event_id
               LEFT JOIN owner_input_retirements x ON x.message_id=m.id
               LEFT JOIN execution_window_queue q ON q.event_id=i.event_id
              WHERE m.owner_id=?1 AND m.conversation_id=?2 AND m.id=?3",
        ))
        .bind(owner.to_string())
        .bind(conversation.to_string())
        .bind(message)
        .bind(STARTS_WITHIN_MS)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
        else {
            return Ok(None);
        };
    let text = |name: &str| row.get::<Option<String>, _>(name);
    let never = |reason: String| InputState {
        state: "not_run",
        reason: Some(reason),
    };
    let state = match (text("run").as_deref(), text("inbox").as_deref()) {
        (Some("succeeded"), _) => known("done"),
        (Some("failed" | "blocked" | "cancelled"), _) => known("failed"),
        (Some(_), _) => known("running"),
        (None, Some("retired")) => never(text("reason").unwrap_or_else(|| "retired".to_owned())),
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
    };
    Ok(Some((state, text("run_id"))))
}
