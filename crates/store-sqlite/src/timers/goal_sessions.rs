//! Goal sessions: one ordinary timer per chat with an active goal.
//!
//! Core creates the timer once, a day apart, at the chat's own minute between 07:00 and 20:00.
//! From then on it is a timer like any other: the owner and the chat change its rhythm or switch it
//! off, and Core does not undo that. Core only adds what a timer cannot know: the goal that is due
//! (`ledger/goal_tracking/goals/session.rs`), a run left out when there is none or it is late or
//! outdated when its turn comes, and the rest between a Stop and the owner's next message.
use super::authority::{enable_durable_in, store_clock, DurableTimerEnable};
use super::calendar_timer::CALENDAR_SOURCE;
use super::input::{owner_stopped_after, owner_wrote_after, stop_revoked};
use super::policy::SilentMode;
use super::*;
use crate::ledger::goal_session::{session, worked_on};
use orkestr_v2_contracts::MessageId;
use sqlx::SqliteConnection;

/// `source_thread_id` of the timer.
pub(crate) const SOURCE_THREAD: &str = "orkestr:goals";
/// Only the goals timer repeats under this name.
pub(super) const LABEL: &str = "Work on goals";
/// Sensible alone too: a release without goal sessions sends just this.
const INSTRUCTION: &str = "Work on the open goals of this chat: take the next useful step for the goal that has waited longest, within the rules of this chat, and record the result in the goal. Reply NO_REPLY if there is nothing the owner must know.";
/// Control key of the switch-off at a Stop. Any other switch-off is somebody's decision.
const REST: &str = "goal-rest:";
const LATE_MS: i64 = 2 * 60 * 60 * 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Create,
    Rest,
    /// On again, past the Stops before the owner's last message.
    Renew,
    /// Leave this run out.
    Skip,
}

#[derive(sqlx::FromRow)]
struct Chat {
    id: String,
    /// It has a goal to work on.
    works: bool,
    namespace: Option<String>,
    state: Option<String>,
    next_due_ms: Option<i64>,
    /// An owner Stop that no message of his followed.
    stopped: bool,
    /// The timer was enabled before an owner Stop.
    revoked: bool,
    /// Core switched it off at a Stop.
    rests: bool,
}

/// Chats with a goal to work on or a goals timer in use; `only` one of them.
async fn chats(c: &mut SqliteConnection, owner: &str, only: Option<&str>) -> Result<Vec<Chat>> {
    // Only messages after a Stop are looked at.
    let wrote = owner_wrote_after("c.id", "se.sequence");
    let stopped = owner_stopped_after("?1", "c.id", &format!("iif({wrote},se.sequence,-1)"));
    let revoked = stop_revoked("?1", "c.id", "p.stop_sequence");
    sqlx::query_as(&format!(
        "WITH c AS (SELECT id,max(works) AS works FROM (
             SELECT g.conversation_id AS id,1 AS works FROM {} AND g.owner_id=?1
             UNION ALL SELECT conversation_id,0 FROM dormant_timer_targets
             WHERE owner_id=?1 AND source_thread_id=?2) WHERE ?3 IS NULL OR id=?3 GROUP BY id)
         SELECT c.id,c.works,t.namespace,t.state,t.next_due_ms,
           {stopped} AS stopped,p.stop_sequence IS NOT NULL AND {revoked} AS revoked,
           coalesce((SELECT request_key FROM dormant_timer_controls WHERE owner_id=?1
             AND namespace=t.namespace ORDER BY receipt_revision DESC LIMIT 1) GLOB '{REST}*',0) AS rests
         FROM c LEFT JOIN dormant_timer_targets n ON n.owner_id=?1 AND n.conversation_id=c.id
           AND n.source_thread_id=?2
         LEFT JOIN dormant_timers t ON t.owner_id=?1 AND t.namespace=n.namespace
         LEFT JOIN dormant_timer_input_guards p ON p.owner_id=?1 AND p.namespace=t.namespace
           AND p.generation=t.generation",
        worked_on()
    ))
    .bind(owner)
    .bind(SOURCE_THREAD)
    .bind(only)
    .fetch_all(c)
    .await
    .map_err(unavailable)
}

impl Chat {
    fn conversation(&self) -> Result<ConversationId> {
        self.id.parse().map(ConversationId).map_err(unavailable)
    }

    async fn step(
        &self,
        c: &mut SqliteConnection,
        owner: &OwnerId,
        now: i64,
    ) -> Result<Option<Step>> {
        let timer = self.namespace.as_deref().zip(self.state.as_deref());
        Ok(match timer {
            None if !self.stopped => Some(Step::Create),
            Some((_, "enabled")) if self.revoked && self.stopped => Some(Step::Rest),
            Some((_, "enabled")) if self.revoked => self.works.then_some(Step::Renew),
            Some((namespace, "enabled")) => match self.next_due_ms.filter(|due| *due <= now) {
                Some(due) => goal(c, &owner.to_string(), &self.id, namespace, due, now)
                    .await?
                    .is_none()
                    .then_some(Step::Skip),
                None => None,
            },
            Some((_, "disabled")) if self.rests && !self.stopped => {
                self.works.then_some(Step::Renew)
            }
            _ => None,
        })
    }
}

/// The goal for the run due at `due`; none if that is too long ago.
async fn goal(
    c: &mut SqliteConnection,
    owner: &str,
    conversation: &str,
    namespace: &str,
    due: i64,
    now: i64,
) -> Result<Option<(String, String)>> {
    if now - due > LATE_MS {
        return Ok(None);
    }
    session(c, owner, conversation, namespace, now)
        .await
        .map_err(unavailable)
}

/// Whether this is the goals timer of a chat.
pub(super) async fn managed(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &OwnerId,
    namespace: Uuid,
) -> Result<bool> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM dormant_timer_targets WHERE owner_id=? AND namespace=? AND source_thread_id=?)")
        .bind(owner.to_string()).bind(namespace.to_string()).bind(SOURCE_THREAD)
        .fetch_one(&mut **tx).await.map_err(unavailable)
}

/// The text of the occurrence and the end of its claim key. For a goals timer that is the goal due
/// now followed by what the timer itself says, and no run without one; the next pass skips it.
/// Every other timer keeps its own text.
pub(super) async fn occurrence(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &OwnerId,
    namespace: Uuid,
    conversation: &str,
    instruction: String,
    due: i64,
    now: i64,
) -> Result<(String, String)> {
    if !managed(tx, owner, namespace).await? {
        return Ok((instruction, String::new()));
    }
    let (owner, timer) = (owner.to_string(), namespace.to_string());
    let (id, text) = goal(tx, &owner, conversation, &timer, due, now)
        .await?
        .ok_or(HistoryError::Conflict)?;
    Ok((format!("{text}\n\n{instruction}"), format!(":{id}")))
}

/// Whether this message is a session that must not start any more: its goal changed since it was put
/// in line, or the owner wrote after it. Every other message, also of another timer, is `false`.
pub(crate) async fn outdated(
    c: &mut SqliteConnection,
    owner: &OwnerId,
    conversation: &ConversationId,
    message: &MessageId,
) -> sqlx::Result<bool> {
    let session: Option<(String, i64, String)> = sqlx::query_as(
        "SELECT i.namespace,i.scope_sequence,k.request_key FROM dormant_timer_inputs i
         JOIN dormant_timer_claims k ON k.claim_id=i.claim_id
         WHERE i.message_id=? AND k.request_key GLOB 'durable:*:*:*:*'",
    )
    .bind(message.to_string())
    .fetch_optional(&mut *c)
    .await?;
    let Some((timer, sequence, key)) = session else {
        return Ok(false);
    };
    sqlx::query_scalar(&format!(
        "SELECT EXISTS(SELECT 1 FROM dormant_timer_targets
             WHERE owner_id=?3 AND namespace=?5 AND source_thread_id=?6)
           AND ({} OR NOT EXISTS(SELECT 1 FROM {} AND g.owner_id=?3 AND g.id=substr(?4,-36)
             AND ?4 GLOB '*:'||g.revision||':'||g.id))",
        owner_wrote_after("?1", "?2"),
        worked_on()
    ))
    .bind(conversation.to_string())
    .bind(sequence)
    .bind(owner.to_string())
    .bind(key)
    .bind(timer)
    .bind(SOURCE_THREAD)
    .fetch_one(c)
    .await
}

async fn enable(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &OwnerId,
    conversation: &ConversationId,
    timer: &TimerReceipt,
    instruction: String,
    now: i64,
) -> Result<()> {
    let request = TimerEnableRequest {
        namespace: timer.namespace,
        expected_revision: timer.revision,
        request_key: format!("goal-on:{}", timer.revision),
        conversation_id: conversation.clone(),
    };
    let request = DurableTimerEnable {
        timer: request,
        instruction,
    };
    enable_durable_in(tx, owner, &request, now).await?;
    Ok(())
}

async fn create(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &OwnerId,
    conversation: &ConversationId,
    now: i64,
) -> Result<()> {
    // A goal from before the switch existed: its chat must be able to record what it did.
    sqlx::query("INSERT OR IGNORE INTO ledger_goal_settings(owner_id,conversation_id) VALUES(?,?)")
        .bind(owner.to_string())
        .bind(conversation.to_string())
        .execute(&mut **tx)
        .await
        .map_err(unavailable)?;
    let namespace = agent::agent_namespace(owner, conversation, SOURCE_THREAD);
    // An own minute for every chat, from 07:01 to 19:59 and never on the hour.
    let place = (namespace.as_u128() % (13 * 59)) as u16;
    let (hour, minute) = (7 + place / 59, 1 + place % 59);
    let rule = CalendarRule {
        timezone: "Europe/Berlin".into(),
        weekdays: Vec::new(),
        start_minute: hour * 60 + minute,
        end_minute: hour * 60 + minute,
        every_hours: 1,
        minutes: vec![minute as u8],
    };
    let request = TimerImportRequest {
        namespace,
        source_namespace: CALENDAR_SOURCE.into(),
        source_timer_id: namespace.to_string(),
        source_enabled: false,
        schedule: TimerSchedule::Calendar(rule),
    };
    let target = TimerTarget {
        conversation_id: conversation.clone(),
        label: LABEL.into(),
        source_thread_id: SOURCE_THREAD.into(),
    };
    let timer = target::import_for_in(tx, owner, &request, &target).await?;
    policy::write_in(tx, owner, namespace, None, now, |policy, _| {
        policy.silent_mode = SilentMode::UnlessChanged;
    })
    .await?;
    enable(tx, owner, conversation, &timer, INSTRUCTION.into(), now).await
}

/// Off, and with `on` a new generation with the same rhythm and text.
async fn switch(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &OwnerId,
    conversation: &ConversationId,
    mut timer: TimerReceipt,
    on: bool,
    now: i64,
) -> Result<()> {
    if timer.state == TimerState::Enabled {
        let request = TimerControlRequest {
            namespace: timer.namespace,
            expected_revision: timer.revision,
            request_key: format!("{REST}{}", timer.revision),
            action: TimerControl::Disable,
        };
        timer = control::control_in_transaction(tx, owner, &request).await?;
    }
    if on {
        let text = instruction_update::latest_in(tx, owner, timer.namespace)
            .await?
            .ok_or(HistoryError::Conflict)?;
        enable(tx, owner, conversation, &timer, text, now).await?;
    }
    Ok(())
}

/// The chats whose goals timer Core has something to do for: a plain read, mostly none.
pub(crate) async fn due(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &OwnerId,
) -> Result<Vec<ConversationId>> {
    let now = store_clock(tx).await?;
    let mut due = Vec::new();
    for chat in chats(tx, &owner.to_string(), None).await? {
        if chat.step(tx, owner, now).await?.is_some() {
            due.push(chat.conversation()?);
        }
    }
    Ok(due)
}

pub(crate) async fn settle(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &OwnerId,
    conversation: &ConversationId,
) -> Result<()> {
    let now = store_clock(tx).await?;
    let found = chats(tx, &owner.to_string(), Some(&conversation.to_string())).await?;
    let Some(chat) = found.into_iter().next() else {
        return Ok(());
    };
    let Some(step) = chat.step(tx, owner, now).await? else {
        return Ok(());
    };
    let Some(namespace) = chat.namespace.as_deref() else {
        return create(tx, owner, conversation, now).await;
    };
    let namespace = Uuid::parse_str(namespace).map_err(unavailable)?;
    let timer = receipt(&row(tx, owner, namespace).await?)?;
    match step {
        Step::Create => Ok(()),
        Step::Rest => switch(tx, owner, conversation, timer, false, now).await,
        Step::Renew => switch(tx, owner, conversation, timer, true, now).await,
        Step::Skip => policy_pause::refresh_timer(tx, owner, namespace, now, true).await,
    }
}
