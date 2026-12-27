//! Turns that broke and that nothing goes on with by itself; the owner starts them again.

// The turn of a timer, an event, a task follow-up or a host result that lost its process, met a
// server shutdown or a provider that was down; and any turn that ran into its time limit. Core
// cannot prove what such a turn did outside, so it never continues one alone. The owner's
// **Start again** admits the same continuation as after a release cut (`cut_turn.rs`): same native
// session, and a key and a source fence that name the broken run, so there is one per run.
use super::cut_release::occurred_ms;
use super::cut_turn::{first_message, over, revoked_firing, CutTurn};
use super::*;
use crate::source_context::{source_binding_released_once, ReleasedContinuation};
use crate::timers::input::owner_stopped_after;
use crate::whatsapp_ingress::{INGRESS_REQUEST_PREFIX, READMIT_REQUEST_PREFIX};
use orkestr_v2_contracts::{task_center::BrokenCause, ConversationId, RunId};

/// Time for whatever takes the turn on first, such as the host job for the time limit.
const SETTLE_MS: i64 = 5 * 60_000;
/// Older ones are not worth the owner's time any more.
const SHOWN_MS: i64 = 7 * 24 * 3_600_000;

pub(super) const NOTE: &str =
    "[Automatic message from the system: your turn for the request below \
stopped before it ended, and the owner chose to start it again. Go on in this order: 1. Read what \
your earlier steps in this session did. 2. Check at the receiver what already went out. 3. Do only \
the rest. If you cannot tell whether something went out, do nothing and say so in one line. This \
repetition approves nothing.]\n\n";

pub(crate) struct BrokenTurn {
    pub conversation_id: String,
    pub run_id: RunId,
    pub cause: BrokenCause,
    pub at_ms: i64,
    /// Whether Core would continue it now, in its own session.
    pub can_start: bool,
    message: sqlx::sqlite::SqliteRow,
}

/// ?1 owner, ?2 now, ?3 one run or NULL. `CROSS JOIN` fixes the order: from the few broken turns
/// to their runs, never through every run.
fn broken_sql() -> String {
    format!(
        "WITH broken AS (
  SELECT sc.run_id,{cut} AS at_ms,sc.request_key GLOB '*work-deadline' AS time_limit
  FROM production_cancellations sc JOIN events cut ON cut.id=sc.event_id
  WHERE sc.request_revision IS NULL AND replace(sc.request_key,'platform/','') IN
   ('execution-window-work-deadline','execution-run-budget-expired','isolated-runtime-shutdown')
  UNION ALL SELECT l.run_id,l.failed_at_ms,0 FROM production_run_lapses l
  WHERE l.cause='lease_expired_process_gone'
   AND NOT EXISTS(SELECT 1 FROM production_cancellations x WHERE x.run_id=l.run_id)),
 turns AS (
  SELECT r.*,b.at_ms,b.time_limit,m.sequence AS asked,m.request_key AS input_key,
   (m.request_key GLOB '{INGRESS_REQUEST_PREFIX}*' OR m.request_key GLOB '{READMIT_REQUEST_PREFIX}*') AS whatsapp,
   (SELECT f.class FROM production_failure_classes f WHERE f.run_id=r.id ORDER BY f.rowid DESC LIMIT 1) AS class
  FROM broken b CROSS JOIN production_runs r ON r.id=b.run_id
  CROSS JOIN messages m ON m.id=r.message_id AND m.owner_id=r.owner_id AND m.conversation_id=r.conversation_id
  WHERE r.owner_id=?1 AND (?3 IS NULL OR r.id=?3) AND b.at_ms<=?2-{SETTLE_MS} AND b.at_ms>?2-{SHOWN_MS}
   AND r.role='deep' AND r.deep_slot=0 AND r.state='cancelled')
 SELECT r.id,r.owner_id,r.conversation_id,r.message_id,r.input_key AS request_key,r.at_ms,r.time_limit,r.whatsapp,r.class
 FROM turns r
 WHERE (r.time_limit OR r.input_key GLOB 'timer:*' OR r.input_key GLOB 'ledger-system:*'
    OR r.input_key GLOB 'automatic-host-result-*' OR r.input_key GLOB 'deadline-continuation-*')
  AND (r.class IS NULL OR r.class IN ('quota','provider'))
  AND NOT EXISTS(SELECT 1 FROM production_observations o WHERE o.run_id=r.id AND o.kind='completed_proposal')
  AND NOT EXISTS(SELECT 1 FROM owner_input_retirements x WHERE x.message_id=r.message_id)
  AND NOT EXISTS(SELECT 1 FROM messages n WHERE n.owner_id=r.owner_id AND n.conversation_id=r.conversation_id
     AND n.request_key='deadline-continuation-'||r.id)
  AND NOT {stopped} AND NOT {revoked}
 ORDER BY r.at_ms",
        cut = occurred_ms("cut"),
        stopped = owner_stopped_after("r.owner_id", "r.conversation_id", "r.asked"),
        revoked = revoked_firing(&format!("COALESCE({},r.message_id)", first_message("r"))),
    )
}

/// The broken turns no newer turn followed, oldest first: at most one of each chat.
pub(crate) async fn broken_turns(
    c: &mut SqliteConnection,
    owner: &str,
    now: i64,
    run: Option<&RunId>,
) -> Result<Vec<BrokenTurn>> {
    let rows = sqlx::query(&broken_sql())
        .bind(owner)
        .bind(now)
        .bind(run.map(ToString::to_string))
        .fetch_all(&mut *c)
        .await
        .map_err(db)?;
    let owner = OwnerId(owner.parse().map_err(db)?);
    let mut turns = Vec::new();
    for row in rows {
        let (run, conversation_id): (String, String) = (row.get("id"), row.get("conversation_id"));
        if over(c, &run).await? {
            continue;
        }
        let run_id = RunId(run.parse().map_err(db)?);
        let chat = ConversationId(conversation_id.parse().map_err(db)?);
        // The WhatsApp recovery decides about its own messages and tells the chat.
        let can_start = !row.get::<bool, _>("whatsapp")
            && source_binding_released_once(c, &owner, &chat, &run_id, None)
                .await
                .map_err(|_| RuntimeStoreError::Unavailable)?;
        turns.push(BrokenTurn {
            conversation_id,
            run_id,
            cause: if row.get("time_limit") {
                BrokenCause::TimeLimit
            } else if row.get::<Option<String>, _>("class").is_some() {
                BrokenCause::Provider
            } else {
                BrokenCause::Interrupted
            },
            at_ms: row.get("at_ms"),
            can_start,
            message: row,
        });
    }
    Ok(turns)
}

impl Store {
    /// The owner starts the broken turn `run` again. `false` when it goes on already, a newer
    /// turn ran or it was stopped.
    pub async fn start_turn_again_for_browser(
        &self,
        credential: &str,
        conversation: &ConversationId,
        run: &RunId,
        now_ms: i64,
    ) -> Result<bool> {
        let (mut tx, owner) = self.browser_writer(credential, conversation).await?;
        let turns = broken_turns(&mut tx, &owner.to_string(), now_ms, Some(run)).await?;
        let Some(turn) = turns
            .iter()
            .find(|turn| turn.can_start && turn.conversation_id == conversation.to_string())
        else {
            return Ok(false);
        };
        let provider_generation: Option<i64> = sqlx::query_scalar(
            "SELECT provider_generation FROM conversation_settings WHERE conversation_id=?",
        )
        .bind(conversation.to_string())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let grant = ReleasedContinuation {
            source_run_id: run.clone(),
            provider_generation: provider_generation.unwrap_or(0),
        };
        let done = self.admit_continuation(tx, &turn.message, &grant, NOTE);
        Ok(matches!(done.await?, CutTurn::Continued(_)))
    }
}

#[cfg(test)]
#[path = "broken_turn_tests.rs"]
mod tests;
