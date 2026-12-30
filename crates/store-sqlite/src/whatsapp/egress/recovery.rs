//! Durable recovery evidence for a WhatsApp input and its admitted attempts.

use super::{db, Store};
use crate::whatsapp_ingress::READMIT_REQUEST_PREFIX;
use orkestr_v2_application::runtime::{Result, RuntimeStoreError};
use sqlx::{Row, SqliteConnection};

#[derive(Debug)]
pub struct RecoveryAttempt {
    pub message_id: String,
    pub event_id: String,
    pub sequence: i64,
    pub request_key: String,
    pub text: String,
    pub admitted_ms: i64,
    pub inbox_state: String,
    pub retirement: Option<String>,
    pub retired_ms: Option<i64>,
    pub queue_state: Option<String>,
    pub queued_ms: Option<i64>,
    pub hold_ms: Option<i64>,
    pub window_id: Option<String>,
    pub window_state: Option<String>,
    pub window_reconciled: bool,
    pub window_deadline_ms: Option<i64>,
    pub window_ended_ms: Option<i64>,
    pub retry_of: Option<String>,
    pub source_run_id: Option<String>,
    pub source_provider: Option<String>,
    pub provider_generation: Option<i64>,
}

#[derive(Debug, sqlx::FromRow)]
pub struct RecoveryRun {
    pub run_id: String,
    pub terminal_ms: Option<i64>,
}

#[derive(Debug)]
pub struct RecoveryEvidence {
    /// Original admission followed by retries or a source-fenced continuation.
    pub attempts: Vec<RecoveryAttempt>,
    /// Deep runs for the latest attempt, in run ID order.
    pub runs: Vec<RecoveryRun>,
    /// The turn of another message of this chat took the latest attempt in:
    /// that message's answer, continuation or notice speaks for both.
    pub joined: bool,
    /// That turn took it in while it worked and may still hand it back.
    pub joined_live: bool,
    /// The turn that took the latest attempt in while it worked. What it sends
    /// the chat before its end is told under this message too.
    pub joined_run: Option<String>,
    /// It was written into another message's turn, that turn is answered, and
    /// nothing ever confirmed that the turn read it.
    pub unconfirmed: bool,
    /// As above, but the confirmation may still come: nothing to say yet.
    pub settling: bool,
    /// Ingress roots of the messages the latest attempt's turn took in.
    pub joining: Vec<String>,
    /// A preceding Deep turn is still running, or when it stopped blocking.
    pub waiting_behind: bool,
    pub waited_until_ms: Option<i64>,
}

// A restarted observer reads this evidence for every message since the switch.
// Each statement below therefore starts at the one message or run it asks for.
// Joining a UNION view (`production_terminal_evidence`,
// `production_retirement_provenance`) makes SQLite build it over every run
// first; a plain subquery on the view's key does not. CROSS JOIN fixes the
// join order.
const ATTEMPT: &str = "
    SELECT m.id, e.id AS event_id, m.sequence, m.request_key, m.text,
           CAST(round(unixepoch(e.occurred_at,'subsec')*1000) AS INTEGER) AS admitted_ms,
           i.state AS inbox_state, x.reason, x.retired_at_ms,
           q.state AS queue_state, q.queued_at_ms,
           CAST(round(unixepoch(b.occurred_at,'subsec')*1000) AS INTEGER) AS hold_ms,
           w.id AS window_id, w.state AS window_state, w.work_deadline_ms,
           reconciled.window_id IS NOT NULL AS window_reconciled,
           min(w.work_deadline_ms,
               coalesce(failed.reconciled_at_ms, reconciled.reconciled_at_ms,
                        (SELECT p.retired_at_ms FROM production_retirement_provenance p
                          WHERE p.prior_run_id=w.terminal_run_id),
                        w.work_deadline_ms)) AS window_ended_ms,
           link.retry_of, fence.source_run_id, fence.source_provider,
           fence.expected_provider_generation
      FROM messages m
      JOIN reasoning_inbox i ON i.message_id=m.id
      JOIN events e ON e.id=i.event_id AND e.message_id=m.id
      LEFT JOIN owner_input_retirements x ON x.message_id=m.id
      LEFT JOIN execution_window_queue q ON q.event_id=e.id
      LEFT JOIN production_held_inputs h ON h.event_id=e.id
      LEFT JOIN events b ON b.id=h.boundary_event_id
      LEFT JOIN execution_windows w ON q.state IS NOT 'queued' AND w.id=coalesce(
          (SELECT window_id FROM execution_window_inputs WHERE event_id=e.id),
          (SELECT window_id FROM execution_window_open_failure_inputs WHERE event_id=e.id
            ORDER BY rowid DESC LIMIT 1),
          (SELECT window_id FROM execution_window_released_inputs WHERE event_id=e.id),
          q.window_id,
          (SELECT id FROM execution_windows direct
            WHERE direct.owner_id=m.owner_id AND direct.conversation_id=m.conversation_id
              AND direct.input_event_id=e.id ORDER BY generation DESC LIMIT 1))
      LEFT JOIN execution_window_open_failures failed ON failed.window_id=w.id
      LEFT JOIN execution_window_reconciliations reconciled ON reconciled.window_id=w.id
      LEFT JOIN message_retries link ON link.message_id=m.id
      LEFT JOIN source_admission_fences fence ON fence.message_id=m.id
     WHERE m.owner_id=? AND m.conversation_id=? AND m.id=?";
const SUCCESSORS: &str = "
    SELECT message_id FROM message_retries WHERE retry_of=?3
    UNION
    SELECT m.id FROM messages m
      JOIN owner_input_retirements x ON x.message_id=?3 AND x.reason='adapter_readmit'
      LEFT JOIN message_retries l ON l.message_id=m.id
      WHERE m.owner_id=?1 AND m.conversation_id=?2 AND m.request_key=?4||?3
        AND l.message_id IS NULL
    UNION
    SELECT m.id FROM production_runs r
      CROSS JOIN messages m ON m.owner_id=?1 AND m.conversation_id=?2 AND m.request_key=?4||r.id
      JOIN source_admission_fences f ON f.message_id=m.id AND f.source_run_id=r.id
      WHERE r.owner_id=?1 AND r.conversation_id=?2 AND r.message_id=?3";

/// Seconds since the turn that took input `?1` from the queue was answered, if
/// it never confirmed the input.
const UNCONFIRMED_FOR: &str = "
    SELECT unixepoch()-unixepoch(e.occurred_at) FROM reasoning_inbox i
      JOIN production_steering s ON s.event_id=i.event_id AND s.run_id=i.admitted_run_id
      JOIN production_acceptances a ON a.run_id=s.run_id JOIN events e ON e.id=a.event_id
     WHERE i.event_id=?1 AND s.state='delivery_unknown' AND s.written_bytes>0";
/// The turn waits this long at most for the confirmation, with a margin.
const SETTLED_S: i64 = 30;
/// Whether another message's Deep run took input `?1` in, and that message is
/// one this binding answers. Anything else leaves the input without an answer
/// here, so it keeps its own notice. A running turn that took it from the queue
/// answers it itself, or hands it back when it ends (`steering/unanswered.rs`).
const JOINED: &str = "
    SELECT EXISTS(SELECT 1 FROM reasoning_inbox i
      JOIN production_runs r ON r.id=i.admitted_run_id
      JOIN messages m ON m.id=r.message_id
     WHERE i.event_id=?1 AND i.state='consumed' AND r.event_id!=i.event_id AND r.role='deep'
       AND NOT EXISTS(SELECT 1 FROM production_steering s
                       WHERE s.event_id=i.event_id AND s.state='delivery_unknown' AND (s.written_bytes=0
                         OR EXISTS(SELECT 1 FROM production_acceptances a WHERE a.run_id=s.run_id)))
       AND (EXISTS(SELECT 1 FROM whatsapp_ingress_events e
                    WHERE e.binding_id=?2 AND e.kind='message' AND e.state='admitted'
                      AND e.message_id=CASE WHEN substr(m.request_key,1,length(?3))=?3
                        THEN substr(m.request_key,length(?3)+1,36) ELSE m.id END)
         OR EXISTS(SELECT 1 FROM message_local_origins o
                    WHERE o.message_id=m.id AND o.binding_id=?2 AND o.group_mirror=1)
         OR EXISTS(SELECT 1 FROM production_steering q
                    WHERE q.event_id=i.event_id AND q.run_id=r.id
                      AND substr(q.browser_token_hash,1,11)='core-queue:')))";
/// Whether the turn that took input `?1` in while it worked may still hand it
/// back: it goes on, or it broke off and its window is not closed yet.
const JOINED_LIVE: &str = "
    SELECT EXISTS(SELECT 1 FROM reasoning_inbox i
      JOIN production_steering s ON s.event_id=i.event_id AND s.run_id=i.admitted_run_id
      JOIN production_runs r ON r.id=s.run_id
     WHERE i.event_id=?1 AND i.state='consumed' AND substr(s.browser_token_hash,1,11)='core-queue:'
       AND (r.state IN ('starting','running','cancel_requested','awaiting_acceptance')
         OR (r.state!='succeeded' AND EXISTS(SELECT 1 FROM execution_window_inputs wi
              JOIN execution_windows w ON w.id=wi.window_id
             WHERE wi.event_id=i.event_id AND w.state!='closed'))))";
/// The turn that took input `?1` in while it worked.
const JOINED_RUN: &str = "
    SELECT s.run_id FROM reasoning_inbox i
      JOIN production_steering s ON s.event_id=i.event_id AND s.run_id=i.admitted_run_id
     WHERE i.event_id=?1 AND i.state='consumed' AND s.written_bytes>0
       AND s.state IN ('delivery_unknown','acknowledged')";
const JOINING: &str = "
    SELECT CASE WHEN substr(m.request_key,1,length(?4))=?4
             THEN substr(m.request_key,length(?4)+1,36) ELSE m.id END
      FROM production_runs r
      CROSS JOIN reasoning_inbox i ON i.conversation_id=r.conversation_id
       AND i.sequence>r.scope_sequence AND i.state='consumed' AND i.admitted_run_id=r.id
       AND NOT EXISTS(SELECT 1 FROM production_steering s
                       WHERE s.event_id=i.event_id AND s.state='delivery_unknown' AND s.written_bytes=0)
      JOIN messages m ON m.id=i.message_id
     WHERE r.owner_id=?1 AND r.conversation_id=?2 AND r.event_id=?3 AND r.role='deep'
     ORDER BY i.sequence";

const TERMINAL_MS: &str = "coalesce(
    (SELECT a.abandoned_at_ms FROM production_run_abandonments a WHERE a.run_id=r.id),
    (SELECT round(unixepoch(e.occurred_at,'subsec')*1000)
       FROM events e
      WHERE e.id IN (SELECT t.event_id FROM production_terminal_evidence t WHERE t.run_id=r.id)
      ORDER BY e.sequence DESC LIMIT 1),
    (SELECT round(unixepoch(e.occurred_at,'subsec')*1000)
       FROM production_observations o JOIN events e ON e.id=o.event_id
      WHERE o.run_id=r.id AND o.kind IN ('stopped','failed','lost')
      ORDER BY e.sequence DESC LIMIT 1),
    (SELECT round(unixepoch(e.occurred_at,'subsec')*1000)
       FROM production_cancellations c JOIN events e ON e.id=c.event_id
      WHERE c.run_id=r.id AND c.receipt_state='cancelled'))";

fn own_runs() -> String {
    format!(
        "SELECT r.id AS run_id, CAST({TERMINAL_MS} AS INTEGER) AS terminal_ms
           FROM production_runs r WHERE r.owner_id=? AND r.conversation_id=?
            AND r.scope_sequence=? AND r.event_id=? AND r.role='deep' ORDER BY r.id"
    )
}

impl Store {
    /// Read the exact ingress root and its admitted lineage in one snapshot.
    pub async fn whatsapp_recovery_evidence(
        &self,
        credential: &str,
        (owner, conversation): (&str, &str),
        binding: &str,
        root: &str,
    ) -> Result<RecoveryEvidence> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let admitted: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM whatsapp_ingress_bindings b
               JOIN auth_sessions a ON a.owner_id=b.owner_id
               WHERE b.binding_id=?2 AND b.owner_id=?3 AND b.conversation_id=?4
                 AND a.token_hash=?5 AND a.expires_at>unixepoch()
                 AND (EXISTS(SELECT 1 FROM whatsapp_ingress_events e
                             WHERE e.binding_id=b.binding_id AND e.kind='message'
                               AND e.state='admitted' AND e.message_id=?1)
                      OR EXISTS(SELECT 1 FROM messages m JOIN message_local_origins o ON o.message_id=m.id
                                WHERE m.id=?1 AND (m.owner_id,m.conversation_id)=(b.owner_id,b.conversation_id)
                                  AND o.binding_id=b.binding_id AND o.group_mirror=1)))",
        )
        .bind(root)
        .bind(binding)
        .bind(owner)
        .bind(conversation)
        .bind(crate::digest(credential))
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        if !admitted {
            return Err(RuntimeStoreError::NotFound);
        }
        let prefix = format!("{READMIT_REQUEST_PREFIX}{root}:");
        let mut attempts = vec![attempt(&mut tx, owner, conversation, root).await?];
        loop {
            let previous = attempts.last().expect("ingress root");
            let next: Vec<String> = sqlx::query_scalar(SUCCESSORS)
                .bind(owner)
                .bind(conversation)
                .bind(&previous.message_id)
                .bind(&prefix)
                .fetch_all(&mut *tx)
                .await
                .map_err(db)?;
            let id = match next.as_slice() {
                [] => break,
                [id] => id,
                _ => return Err(RuntimeStoreError::Conflict),
            };
            let mut next = attempt(&mut tx, owner, conversation, id).await?;
            if next.sequence <= previous.sequence {
                return Err(RuntimeStoreError::Conflict);
            }
            if next.source_run_id.is_none() && next.retry_of.is_none() {
                // Core committed the deterministic admission, then stopped
                // before the applier could write its link and window intent.
                next.retry_of = Some(previous.message_id.clone());
            }
            attempts.push(next);
        }
        let latest = attempts.last().expect("ingress root");
        let runs: Vec<RecoveryRun> = sqlx::query_as(&own_runs())
            .bind(owner)
            .bind(conversation)
            .bind(latest.sequence)
            .bind(&latest.event_id)
            .fetch_all(&mut *tx)
            .await
            .map_err(db)?;
        let unconfirmed_for: Option<i64> = sqlx::query_scalar(UNCONFIRMED_FOR)
            .bind(&latest.event_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
        let joined = sqlx::query_scalar(JOINED)
            .bind(&latest.event_id)
            .bind(binding)
            .bind(READMIT_REQUEST_PREFIX)
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
        let joined_live = sqlx::query_scalar(JOINED_LIVE)
            .bind(&latest.event_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
        let joined_run = sqlx::query_scalar(JOINED_RUN)
            .bind(&latest.event_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
        let joining = if runs.is_empty() {
            Vec::new()
        } else {
            sqlx::query_scalar(JOINING)
                .bind(owner)
                .bind(conversation)
                .bind(&latest.event_id)
                .bind(READMIT_REQUEST_PREFIX)
                .fetch_all(&mut *tx)
                .await
                .map_err(db)?
        };
        let (waiting_behind, waited_until_ms) = if latest.window_id.is_none() {
            queue_pause(&mut tx, owner, conversation, latest).await?
        } else {
            (false, None)
        };
        Ok(RecoveryEvidence {
            attempts,
            runs,
            joined,
            joined_live,
            joined_run,
            unconfirmed: unconfirmed_for.is_some_and(|for_s| for_s >= SETTLED_S),
            settling: unconfirmed_for.is_some_and(|for_s| for_s < SETTLED_S),
            joining,
            waiting_behind,
            waited_until_ms,
        })
    }
}

async fn attempt(
    tx: &mut SqliteConnection,
    owner: &str,
    conversation: &str,
    message: &str,
) -> Result<RecoveryAttempt> {
    let row = sqlx::query(ATTEMPT)
        .bind(owner)
        .bind(conversation)
        .bind(message)
        .fetch_one(tx)
        .await
        .map_err(db)?;
    Ok(RecoveryAttempt {
        message_id: row.get("id"),
        event_id: row.get("event_id"),
        sequence: row.get("sequence"),
        request_key: row.get("request_key"),
        text: row.get("text"),
        admitted_ms: row.get("admitted_ms"),
        inbox_state: row.get("inbox_state"),
        retirement: row.get("reason"),
        retired_ms: row.get("retired_at_ms"),
        queue_state: row.get("queue_state"),
        queued_ms: row.get("queued_at_ms"),
        hold_ms: row.get("hold_ms"),
        window_id: row.get("window_id"),
        window_state: row.get("window_state"),
        window_reconciled: row.get("window_reconciled"),
        window_deadline_ms: row.get("work_deadline_ms"),
        window_ended_ms: row.get("window_ended_ms"),
        retry_of: row.get("retry_of"),
        source_run_id: row.get("source_run_id"),
        source_provider: row.get("source_provider"),
        provider_generation: row.get("expected_provider_generation"),
    })
}

async fn queue_pause(
    tx: &mut SqliteConnection,
    owner: &str,
    conversation: &str,
    attempt: &RecoveryAttempt,
) -> Result<(bool, Option<i64>)> {
    let (running, terminal) = preceding_turns(tx, owner, conversation, attempt).await?;
    let (native_active, native_end, stop_end): (bool, Option<i64>, Option<i64>) = sqlx::query_as(
        "WITH intervals AS (
             SELECT coalesce(released_ms,expires_ms) AS ended, released_ms IS NULL AS unreleased
             FROM native_attach_hold_intervals
             WHERE (owner_id,conversation_id)=(?1,?2)
               AND coalesce(released_ms,expires_ms)>?3
         )
         SELECT EXISTS(SELECT 1 FROM intervals
                      WHERE unreleased AND ended>unixepoch('now','subsec')*1000),
                (SELECT max(ended) FROM intervals WHERE ended<=unixepoch('now','subsec')*1000),
                (SELECT max(released_ms) FROM production_held_input_releases WHERE event_id=?4)",
    )
    .bind(owner)
    .bind(conversation)
    .bind(attempt.admitted_ms)
    .bind(&attempt.event_id)
    .fetch_one(tx)
    .await
    .map_err(db)?;
    Ok((
        running || native_active,
        terminal.max(native_end).max(stop_end),
    ))
}

/// A run recorded as running in a window that needs a reconciliation and is
/// past its deadline ended with that deadline: the manager may refuse to certify
/// that window for good, and a message behind it must still expire.
async fn preceding_turns(
    tx: &mut SqliteConnection,
    owner: &str,
    conversation: &str,
    attempt: &RecoveryAttempt,
) -> Result<(bool, Option<i64>)> {
    sqlx::query_as(&format!(
        "SELECT coalesce(max(r.state='running' AND broken.id IS NULL),0),
                CAST(max(coalesce({TERMINAL_MS},broken.expires_at_ms)) AS INTEGER)
          FROM production_runs r JOIN messages source ON source.id=r.message_id
          LEFT JOIN execution_windows broken ON broken.owner_id=r.owner_id
            AND broken.conversation_id=r.conversation_id
            AND broken.state='reconciliation_required'
            AND broken.expires_at_ms<=unixepoch('now','subsec')*1000
          LEFT JOIN messages ingress ON ingress.owner_id=r.owner_id
            AND ingress.conversation_id=r.conversation_id
            AND ingress.id=substr(source.request_key, length(?4)+1, 36)
            AND substr(source.request_key, 1, length(?4))=?4
         WHERE r.owner_id=?1 AND r.conversation_id=?2 AND r.role='deep'
           AND coalesce(ingress.sequence, r.scope_sequence)<?3 AND
           (r.state='running' OR EXISTS (
             SELECT 1 FROM production_observations o WHERE o.run_id=r.id AND o.kind='started'))"
    ))
    .bind(owner)
    .bind(conversation)
    .bind(attempt.sequence)
    .bind(READMIT_REQUEST_PREFIX)
    .fetch_one(tx)
    .await
    .map_err(db)
}

/// Until 2026-12-25 a message that waited 30 minutes was retired with this
/// reason; one that is still without its notice gets it.
pub const EXPIRED_RETIREMENT: &str = "whatsapp_input_expired";

#[cfg(test)]
mod plan_tests {
    use super::*;
    use crate::query_plan_tests::assert_indexed;

    // Read once per old message at every start of Core: one of them that
    // walked every run kept all chats closed for four minutes.

    #[tokio::test]
    async fn an_attempt_is_read_without_walking_every_retirement() {
        assert_indexed(ATTEMPT, 3, &[]).await;
    }

    #[tokio::test]
    async fn the_end_of_a_run_is_read_without_walking_every_run() {
        assert_indexed(&own_runs(), 4, &[]).await;
    }

    #[tokio::test]
    async fn successors_start_from_the_runs_of_the_message() {
        let own = "SEARCH r USING INDEX capability_read_runs_message (message_id=?)";
        assert_indexed(SUCCESSORS, 4, &[own]).await;
    }

    #[tokio::test]
    async fn joining_inputs_start_from_the_runs_of_the_event() {
        let own = "SEARCH r USING INDEX capability_read_runs_event (event_id=?)";
        assert_indexed(JOINING, 4, &[own]).await;
    }
}
