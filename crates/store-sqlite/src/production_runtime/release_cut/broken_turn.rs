//! Turns that broke and that nothing goes on with by itself; the owner starts them again.

// The turn of a timer, an event, a task follow-up or a host result that lost its process, met a
// server shutdown or a provider that was down; and any turn that ran into its time limit. Core
// cannot prove what such a turn did outside, so it never continues one alone. The owner's
// **Start again** admits the same continuation as after a release cut (`cut_turn.rs`): same native
// session, and a key and a source fence that name the broken run, so there is one per run.
//
// One case is proven: Runtime still held the whole request when the process ended
// (`ChangeFeed::note_unread`). Core starts such a turn again itself, once
// (`start_unread_turn_again`).
use super::cut_release::occurred_ms;
use super::cut_turn::{first_message, over, revoked_firing, CutTurn};
use super::*;
use crate::source_context::{source_binding_released_once, ReleasedContinuation};
use crate::timers::input::owner_stopped_after;
use crate::whatsapp_ingress::{INGRESS_REQUEST_PREFIX, READMIT_REQUEST_PREFIX};
use orkestr_v2_contracts::{task_center::BrokenCause, ConversationId, RunId};

/// Time for whatever takes the turn on first.
const SETTLE_MS: i64 = 5 * 60_000;
/// The host job for the work deadline (`orkestr-v2-deadline-continue`) takes a cut up to 6 hours
/// old (LOOKBACK_S) and tries 3 hours more (GIVE_UP_S). It never looks at newer turns, so such a
/// turn waits until the job cannot post any more.
const HOST_JOB_MS: i64 = 9 * 3_600_000;
/// Older ones are not worth the owner's time any more.
const SHOWN_MS: i64 = 7 * 24 * 3_600_000;

pub(super) const NOTE: &str =
    "[Automatic message from the system: your turn for the request below \
stopped before it ended, and the owner chose to start it again. Go on in this order: 1. Read what \
your earlier steps in this session did. 2. Check at the receiver what already went out. 3. Do only \
the rest. If you cannot tell whether something went out, do nothing and say so in one line. This \
repetition approves nothing.]\n\n";

pub(super) const UNREAD_NOTE: &str =
    "[Automatic message from the system: your turn for the request below \
broke off before you got the request, so nothing was done for it. Read the current state and do it \
now. This repetition approves nothing.]\n\n";

pub(crate) struct BrokenTurn {
    pub conversation_id: String,
    pub run_id: RunId,
    pub cause: BrokenCause,
    pub at_ms: i64,
    /// Its timer, chat or task is paused.
    pub paused: bool,
    /// Whether Core would continue it now, in its own session.
    pub can_start: bool,
    message: sqlx::sqlite::SqliteRow,
}

/// ?1 owner, ?2 now, ?3 one chat or NULL, ?4 a run that is proven unread or NULL. From the ready
/// main session of each chat to its last turn: a newer turn moves the session on, so an older one
/// is never looked at.
fn broken_sql() -> String {
    format!(
        "WITH turns AS (
  SELECT r.*,m.sequence AS asked,m.request_key AS input_key,COALESCE({first},r.message_id) AS first,
   COALESCE({cut_ms},l.failed_at_ms) AS at_ms,replace(sc.request_key,'platform/','') AS cut_key,
   (m.request_key GLOB '{INGRESS_REQUEST_PREFIX}*' OR m.request_key GLOB '{READMIT_REQUEST_PREFIX}*') AS whatsapp,
   (SELECT f.class FROM production_failure_classes f WHERE f.run_id=r.id ORDER BY f.rowid DESC LIMIT 1) AS class
  FROM session_bindings b INDEXED BY canonical_role
  CROSS JOIN production_runs r ON r.session_id=b.id AND r.binding_generation=b.generation-1
  CROSS JOIN messages m ON m.id=r.message_id AND m.owner_id=r.owner_id AND m.conversation_id=r.conversation_id
  LEFT JOIN production_cancellations sc ON sc.run_id=r.id LEFT JOIN events cut ON cut.id=sc.event_id
  LEFT JOIN production_run_lapses l ON l.run_id=r.id
  WHERE b.owner_id=?1 AND (?3 IS NULL OR b.conversation_id=?3) AND b.role IN ('fast','deep') AND b.role='deep'
   AND b.deep_slot=0 AND b.state<>'retired' AND b.state='ready' AND r.state='cancelled'
   AND CASE WHEN sc.run_id IS NULL THEN l.cause='lease_expired_process_gone' ELSE sc.request_revision IS NULL END),
 known AS (
  SELECT r.*,r.cut_key IS NOT NULL AND r.cut_key<>'isolated-runtime-shutdown' AS time_limit,
   EXISTS(SELECT 1 FROM conversation_timer_pauses p WHERE p.owner_id=r.owner_id
     AND p.conversation_id=r.conversation_id AND p.pause_until_ms>?2)
   OR EXISTS(SELECT 1 FROM dormant_timer_inputs i JOIN timer_policies p ON p.owner_id=i.owner_id
     AND p.namespace=i.namespace WHERE i.message_id=r.first AND p.pause_until_ms>?2)
   OR EXISTS(SELECT 1 FROM ledger_continuations c JOIN ledger_tasks t ON t.id=c.task_id
     WHERE c.message_id=r.first AND t.control='paused') AS paused
  FROM turns r WHERE r.cut_key IS NULL OR r.cut_key IN ('execution-window-work-deadline',
   'execution-run-budget-expired','execution-idle-budget-expired','isolated-runtime-shutdown'))
 SELECT r.id,r.owner_id,r.conversation_id,r.message_id,r.input_key AS request_key,r.at_ms,r.time_limit,r.whatsapp,r.class,r.paused
 FROM known r
 WHERE r.at_ms>?2-{SHOWN_MS}
  AND (r.id=?4 OR r.at_ms<=?2-CASE WHEN r.cut_key='execution-window-work-deadline' THEN {HOST_JOB_MS} ELSE {SETTLE_MS} END)
  AND (r.id=?4 OR r.time_limit OR r.input_key GLOB 'timer:*' OR r.input_key GLOB 'ledger-system:*'
    OR r.input_key GLOB 'automatic-host-result-*' OR r.input_key GLOB 'deadline-continuation-*')
  AND r.class IS NOT 'policy'
  AND NOT EXISTS(SELECT 1 FROM production_observations o WHERE o.run_id=r.id AND o.kind='completed_proposal')
  AND NOT EXISTS(SELECT 1 FROM owner_input_retirements x WHERE x.message_id=r.message_id)
  AND NOT EXISTS(SELECT 1 FROM messages n WHERE n.owner_id=r.owner_id AND n.conversation_id=r.conversation_id
     AND n.request_key='deadline-continuation-'||r.id)
  AND NOT {stopped} AND (r.paused OR NOT {revoked})
 ORDER BY r.at_ms",
        first = first_message("r"),
        cut_ms = occurred_ms("cut"),
        stopped = owner_stopped_after("r.owner_id", "r.conversation_id", "r.asked"),
        revoked = revoked_firing("r.first"),
    )
}

/// The broken turns no newer turn followed, oldest first: at most one of each chat.
pub(crate) async fn broken_turns(
    c: &mut SqliteConnection,
    owner: &str,
    now: i64,
    chat: Option<&ConversationId>,
) -> Result<Vec<BrokenTurn>> {
    find(c, owner, now, chat, None).await
}

async fn find(
    c: &mut SqliteConnection,
    owner: &str,
    now: i64,
    chat: Option<&ConversationId>,
    unread: Option<&RunId>,
) -> Result<Vec<BrokenTurn>> {
    let rows = sqlx::query(&broken_sql())
        .bind(owner)
        .bind(now)
        .bind(chat.map(ToString::to_string))
        .bind(unread.map(ToString::to_string))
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
        let paused: bool = row.get("paused");
        let can_start = !paused
            && !row.get::<bool, _>("whatsapp")
            && source_binding_released_once(c, &owner, &chat, &run_id, None)
                .await
                .map_err(|_| RuntimeStoreError::Unavailable)?;
        turns.push(BrokenTurn {
            conversation_id,
            run_id,
            cause: if row.get("time_limit") {
                BrokenCause::TimeLimit
            } else if (row.get::<Option<&str>, _>("class")).is_some_and(|class| class != "unknown")
            {
                BrokenCause::Provider
            } else {
                BrokenCause::Interrupted
            },
            at_ms: row.get("at_ms"),
            paused,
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
        let turns = broken_turns(&mut tx, &owner.to_string(), now_ms, Some(conversation)).await?;
        self.go_on(tx, turns, run, NOTE).await
    }

    /// Start the turn `run` again by itself when its process ended before it got the request.
    /// Once: the turn that goes on is never started again this way.
    pub(crate) async fn start_unread_turn_again(
        &self,
        credential: &str,
        conversation: &ConversationId,
        run: &RunId,
    ) -> Result<bool> {
        if !self.changes.take_unread(run) {
            return Ok(false);
        }
        let (mut tx, owner) = self.browser_writer(credential, conversation).await?;
        // A turn that began read something, whatever Runtime says.
        let unread: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM production_runs r JOIN messages m ON m.id=r.message_id WHERE r.id=?1
  AND substr(m.request_key,1,length(?2))<>?2 AND NOT EXISTS(SELECT 1 FROM production_observations o WHERE o.run_id=r.id AND o.kind<>'lost'))")
            .bind(run.to_string())
            .bind(super::cut_turn::CONTINUATION_PREFIX)
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
        if !unread {
            return Ok(false);
        }
        let now = crate::conversation_resources::now_ms();
        let me = owner.to_string();
        let turns = find(&mut tx, &me, now, Some(conversation), Some(run)).await?;
        self.go_on(tx, turns, run, UNREAD_NOTE).await
    }

    async fn go_on(
        &self,
        mut tx: sqlx::Transaction<'_, sqlx::Sqlite>,
        turns: Vec<BrokenTurn>,
        run: &RunId,
        note: &str,
    ) -> Result<bool> {
        let Some(turn) = (turns.iter()).find(|turn| turn.can_start && turn.run_id == *run) else {
            return Ok(false);
        };
        let provider_generation: Option<i64> = sqlx::query_scalar(
            "SELECT provider_generation FROM conversation_settings WHERE conversation_id=?",
        )
        .bind(&turn.conversation_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let grant = ReleasedContinuation {
            source_run_id: run.clone(),
            provider_generation: provider_generation.unwrap_or(0),
        };
        let done = self.admit_continuation(tx, &turn.message, &grant, note);
        Ok(matches!(done.await?, CutTurn::Continued(_)))
    }
}

#[cfg(test)]
#[path = "broken_turn_tests.rs"]
mod tests;
