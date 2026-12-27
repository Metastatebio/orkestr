//! Continue a Deep turn that broke for a technical reason, once.

// The turn of a timer, an event or a task follow-up that lost its process, was cut by a server
// shutdown or met a provider that was down; and any turn Core owns that ran into its window's
// time limit. The continuation is the one of a release cut (`cut_turn.rs`): same native session,
// same source fence, a key that names the broken run, so there is one per run at most.
//
// It never starts by itself what may have acted outside unseen: a turn of a chat that held a
// desk meanwhile, one whose host commands name a desk or browser, or one with a host command
// whose result it never got. Those are left to the owner.
use super::cut_release::occurred_ms;
use super::cut_turn::{first_message, over, revoked_firing, CutTurn, CONTINUATION_PREFIX};
use super::*;
use crate::source_context::ReleasedContinuation;
use crate::timers::input::owner_stopped_after;
use crate::whatsapp_ingress::{INGRESS_REQUEST_PREFIX, READMIT_REQUEST_PREFIX};
use crate::ResourceError;
use orkestr_v2_contracts::RunId;

const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 24 * HOUR_MS;
/// Time for everything else that may take the turn on first, such as the host job that did this
/// for the time limit (`deadline-continuation-<run>`).
const SETTLE_MS: i64 = 5 * 60_000;
/// A turn that broke longer ago is not continued any more.
const LOOKBACK_MS: i64 = 6 * HOUR_MS;
/// Continuations of one turn while its provider is down, within a day.
const PROVIDER_TRIES: i64 = 3;
const PASS_LIMIT: i64 = 20;

pub(super) const NOTE: &str = "[Automatic message from the system, not from the owner: your turn \
for the request below stopped for a technical reason before it ended. Go on in this order: 1. Read \
what your earlier steps in this session did. 2. Check at the receiver what already went out. 3. Do \
only the rest. If you cannot tell whether something went out, do nothing and say so in one line. \
This repetition approves nothing.]\n\n";

/// SQL: broken turns that may go on. ?1 now, ?2 limit. `CROSS JOIN` fixes the order: from the
/// few broken turns to their runs, never through every run.
fn candidates_sql() -> String {
    let first = format!("COALESCE({},m.id)", first_message("r"));
    format!(
        "WITH broken AS (
  SELECT sc.run_id,{cut} AS at_ms,sc.request_key GLOB '*work-deadline' AS time_limit
  FROM production_cancellations sc JOIN events cut ON cut.id=sc.event_id
  WHERE sc.request_revision IS NULL AND sc.request_key IN ('execution-window-work-deadline',
   'platform/execution-window-work-deadline','isolated-runtime-shutdown','platform/isolated-runtime-shutdown')
  UNION ALL SELECT l.run_id,l.failed_at_ms,0 FROM production_run_lapses l
  WHERE l.cause='lease_expired_process_gone'
   AND NOT EXISTS(SELECT 1 FROM production_cancellations x WHERE x.run_id=l.run_id)),
 turns AS (
  SELECT r.*,b.at_ms,b.time_limit,m.sequence AS asked,m.request_key AS input_key,{first} AS first_message,
   (SELECT f.class FROM production_failure_classes f WHERE f.run_id=r.id ORDER BY f.rowid DESC LIMIT 1) AS class
  FROM broken b CROSS JOIN production_runs r ON r.id=b.run_id
  CROSS JOIN messages m ON m.id=r.message_id AND m.owner_id=r.owner_id AND m.conversation_id=r.conversation_id
  WHERE b.at_ms<=?1-{SETTLE_MS} AND b.at_ms>?1-{DAY_MS}
   AND r.role='deep' AND r.deep_slot=0 AND r.state='cancelled')
 SELECT r.id,r.owner_id,r.conversation_id,r.message_id,r.input_key AS request_key FROM turns r
 WHERE (r.class IN ('quota','provider') OR (r.class IS NULL AND r.at_ms>?1-{LOOKBACK_MS}
    AND r.input_key NOT GLOB '{CONTINUATION_PREFIX}*'))
  AND CASE WHEN r.time_limit THEN r.input_key NOT GLOB '{INGRESS_REQUEST_PREFIX}*'
     AND r.input_key NOT GLOB '{READMIT_REQUEST_PREFIX}*'
    ELSE (r.input_key GLOB 'timer:*' OR r.input_key GLOB 'ledger-system:*')
     AND NOT EXISTS(SELECT 1 FROM message_request_sources s WHERE s.message_id=r.message_id) END
  AND NOT EXISTS(SELECT 1 FROM production_observations o WHERE o.run_id=r.id AND o.kind='completed_proposal')
  AND NOT EXISTS(SELECT 1 FROM owner_input_retirements x WHERE x.message_id=r.message_id)
  AND NOT {stopped}
  AND NOT {revoked}
  AND NOT EXISTS(SELECT 1 FROM messages n JOIN message_authors a ON a.message_id=n.id AND a.author='owner'
     WHERE n.conversation_id=r.conversation_id AND n.owner_id=r.owner_id AND n.sequence>r.asked)
  AND NOT EXISTS(SELECT 1 FROM messages n WHERE n.owner_id=r.owner_id AND n.conversation_id=r.conversation_id
     AND n.request_key='deadline-continuation-'||r.id)
  AND NOT EXISTS(SELECT 1 FROM conversation_timer_pauses p WHERE p.owner_id=r.owner_id
     AND p.conversation_id=r.conversation_id AND p.pause_until_ms>?1)
  AND NOT EXISTS(SELECT 1 FROM desktop_leases d JOIN events asked ON asked.id=r.event_id
     WHERE d.conversation_id=r.conversation_id AND d.acquired_at_ms<=r.at_ms
      AND COALESCE(d.ended_at_ms,?1)>={asked})
  AND NOT EXISTS(SELECT 1 FROM execution_windows w JOIN managed_operations o ON o.window_id=w.id
     WHERE w.conversation_id=r.conversation_id AND w.owner_id=r.owner_id AND w.context_id=r.context_id
      AND o.run_id=r.id AND o.state NOT IN ('failed','cancelled')
      AND (o.operation<>'root_request_submit' OR o.request_json LIKE '%desk%' OR o.request_json LIKE '%browser%'
       OR o.request_json LIKE '%linkedin%' OR NOT EXISTS(SELECT 1 FROM messages n
         JOIN reasoning_inbox i ON i.message_id=n.id AND i.state='consumed'
         WHERE n.owner_id=r.owner_id AND n.conversation_id=r.conversation_id
          AND n.request_key='automatic-host-result-'||o.id)))
  AND (r.class IS NULL OR (EXISTS(SELECT 1 FROM production_acceptances a JOIN production_runs n ON n.id=a.run_id
      JOIN events e ON e.id=a.event_id WHERE n.role='deep' AND n.provider_kind=r.provider_kind AND {accepted}>r.at_ms)
    AND (SELECT count(*) FROM messages n WHERE n.owner_id=r.owner_id AND n.conversation_id=r.conversation_id
      AND n.request_key>='{CONTINUATION_PREFIX}'||r.first_message||':'
      AND n.request_key<'{CONTINUATION_PREFIX}'||r.first_message||';')<{PROVIDER_TRIES}
    AND EXISTS(SELECT 1 FROM events e WHERE e.message_id=r.first_message AND e.kind='message_accepted'
      AND {first_at}>?1-{DAY_MS})))
 ORDER BY r.at_ms LIMIT ?2",
        cut = occurred_ms("cut"),
        asked = occurred_ms("asked"),
        accepted = occurred_ms("e"),
        first_at = occurred_ms("e"),
        stopped = owner_stopped_after("r.owner_id", "r.conversation_id", "r.asked"),
        revoked = revoked_firing("r.first_message"),
    )
}

/// The continuations of broken turns admitted in the conversation after `since`, and the oldest:
/// they count towards its limits for automatic runs.
pub(crate) async fn continued_since(
    tx: &mut SqliteConnection,
    owner: &str,
    conversation: &str,
    since: i64,
) -> sqlx::Result<(i64, Option<i64>)> {
    sqlx::query_as(&format!(
        "SELECT count(*),min({at}) FROM messages m JOIN events e ON e.message_id=m.id AND e.kind='message_accepted'
         WHERE m.owner_id=?1 AND m.conversation_id=?2 AND m.request_key>='{CONTINUATION_PREFIX}'
          AND m.request_key<'{CONTINUATION_PREFIX}~' AND substr(m.text,1,length(?3))=?3 AND {at}>?4",
        at = occurred_ms("e")
    ))
    .bind(owner)
    .bind(conversation)
    .bind(NOTE)
    .bind(since)
    .fetch_one(tx)
    .await
}

impl Store {
    /// Continue the turns that broke, each once. Returns how many were queued.
    pub async fn continue_broken_turns(&self, now_ms: i64) -> Result<usize> {
        if self.authority.is_some() {
            return Err(RuntimeStoreError::Unauthorized);
        }
        let runs: Vec<String> = sqlx::query_scalar(&candidates_sql())
            .bind(now_ms)
            .bind(PASS_LIMIT)
            .fetch_all(&self.pool)
            .await
            .map_err(db)?;
        let mut queued = 0;
        for run in runs {
            match self.continue_broken_turn(&run, now_ms).await {
                Ok(continued) => queued += usize::from(continued),
                // One turn that cannot go on never holds up the others.
                Err(error) => {
                    eprintln!("orkestr-v2-server broken_turn_failed run={run} error={error:?}");
                }
            }
        }
        Ok(queued)
    }

    async fn continue_broken_turn(&self, run: &str, now_ms: i64) -> Result<bool> {
        let mut tx = self.begin_writer().await?;
        // Everything again under the write lock.
        let row = sqlx::query(&format!("SELECT * FROM ({}) WHERE id=?3", candidates_sql()))
            .bind(now_ms)
            .bind(i64::MAX)
            .bind(run)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
        let Some(row) = row else { return Ok(false) };
        let owner = OwnerId(row.get::<String, _>("owner_id").parse().map_err(db)?);
        let conversation: String = row.get("conversation_id");
        let resource = |_: ResourceError| RuntimeStoreError::Unavailable;
        if over(&mut tx, run).await?
            || super::thread_asks::unavailable_conversation(&mut tx, &owner, &conversation)
                .await
                .map_err(resource)?
            || crate::ledger::system_gate::at_limit(
                &mut tx,
                &owner.to_string(),
                &conversation,
                now_ms,
            )
            .await
            .map_err(resource)?
        {
            return Ok(false);
        }
        let provider_generation: Option<i64> = sqlx::query_scalar(
            "SELECT provider_generation FROM conversation_settings WHERE conversation_id=?",
        )
        .bind(&conversation)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let grant = ReleasedContinuation {
            source_run_id: RunId(run.parse().map_err(db)?),
            provider_generation: provider_generation.unwrap_or(0),
        };
        Ok(matches!(
            self.admit_continuation(tx, &row, &grant, NOTE).await?,
            CutTurn::Continued(_)
        ))
    }
}

#[cfg(test)]
#[path = "broken_turn_tests.rs"]
mod tests;
