//! Goal sessions: one ordinary timer per chat with an active goal.
//!
//! Core creates the timer once, a day apart, at the chat's own minute between 07:00 and 20:00.
//! From then on it is a timer like any other: the owner and the chat change its rhythm or switch it
//! off, and Core does not undo that. Core only adds what a timer cannot know: the goal that is due
//! (`ledger/goal_tracking/goals/session.rs`), a run left out when there is none or it is late, a
//! waiting run withdrawn when the owner writes, and the rest between a Stop and his next message.
use super::authority::{enable_durable_in, store_clock, DurableTimerEnable};
use super::calendar_timer::CALENDAR_SOURCE;
use super::input::{owner_stopped_after, stop_revoked};
use super::policy::SilentMode;
use super::*;
use crate::ledger::goal_session::{session, WORKED_ON};
use crate::production_runtime::unavailable_conversation;
use sqlx::SqliteConnection;

/// `source_thread_id` of the timer.
pub(super) const SOURCE_THREAD: &str = "orkestr:goals";
const LABEL: &str = "Work on goals";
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
    /// Withdraw the run that waits in line.
    Withdraw,
}

#[derive(sqlx::FromRow)]
struct Chat {
    id: String,
    namespace: Option<String>,
    state: Option<String>,
    next_due_ms: Option<i64>,
    /// An owner Stop that no message of his followed.
    stopped: bool,
    /// The timer was enabled before an owner Stop.
    revoked: bool,
    /// Core switched it off at a Stop.
    rests: bool,
    /// A run waits in line and the owner has written since, or its goal is not active any more.
    outdated: bool,
}

/// Chats with an active goal or a goals timer in use; `only` one of them.
async fn chats(c: &mut SqliteConnection, owner: &str, only: Option<&str>) -> Result<Vec<Chat>> {
    let stopped = owner_stopped_after("?1", "c.id", "c.said");
    let revoked = stop_revoked("?1", "c.id", "p.stop_sequence");
    sqlx::query_as(&format!(
        "WITH here(id) AS (SELECT g.conversation_id FROM {WORKED_ON} AND g.owner_id=?1
             UNION SELECT conversation_id FROM dormant_timer_targets
             WHERE owner_id=?1 AND source_thread_id=?2),
         c AS (SELECT id,coalesce((SELECT m.sequence FROM messages m
             LEFT JOIN message_authors a ON a.message_id=m.id
             LEFT JOIN message_request_sources b ON b.message_id=m.id
             WHERE m.conversation_id=here.id
               AND coalesce(a.author,b.session_kind,'') IN ('owner','v1_owner','browser')
             ORDER BY m.sequence DESC LIMIT 1),0) AS said FROM here WHERE ?3 IS NULL OR id=?3)
         SELECT c.id,t.namespace,t.state,t.next_due_ms,
           {stopped} AS stopped,p.stop_sequence IS NOT NULL AND {revoked} AS revoked,
           coalesce((SELECT request_key FROM dormant_timer_controls WHERE owner_id=?1
             AND namespace=t.namespace ORDER BY receipt_revision DESC LIMIT 1) GLOB '{REST}*',0) AS rests,
           EXISTS(SELECT 1 FROM reasoning_inbox r JOIN dormant_timer_inputs i ON i.event_id=r.event_id
             JOIN dormant_timer_claims k ON k.claim_id=i.claim_id AND k.cancelled=0
             WHERE r.conversation_id=c.id AND r.state='queued' AND i.namespace=t.namespace
               AND i.generation=t.generation
               AND (r.sequence<c.said OR k.request_key GLOB 'durable:*:*:*' AND NOT EXISTS(SELECT 1 FROM ledger_goals g
                 WHERE g.owner_id=?1 AND g.id=substr(k.request_key,-36)
                   AND json_extract(g.state,'$.status')='active'))) AS outdated
         FROM c LEFT JOIN dormant_timer_targets n ON n.owner_id=?1 AND n.conversation_id=c.id
           AND n.source_thread_id=?2
         LEFT JOIN dormant_timers t ON t.owner_id=?1 AND t.namespace=n.namespace
         LEFT JOIN dormant_timer_input_guards p ON p.owner_id=?1 AND p.namespace=t.namespace
           AND p.generation=t.generation"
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
        let me = owner.to_string();
        let timer = self.namespace.as_deref().zip(self.state.as_deref());
        let step = match timer.map(|(_, state)| state) {
            None if !self.stopped => Some(Step::Create),
            Some("enabled") if self.revoked && self.stopped => Some(Step::Rest),
            Some("enabled") if self.revoked => Some(Step::Renew),
            Some("enabled") if self.outdated => Some(Step::Withdraw),
            Some("enabled") => match self.next_due_ms.filter(|due| *due <= now) {
                Some(due)
                    if now - due > LATE_MS
                        || goal(c, &me, &self.id, timer.unwrap_or_default().0, now)
                            .await?
                            .is_none() =>
                {
                    Some(Step::Skip)
                }
                _ => None,
            },
            Some("disabled") if self.rests && !self.stopped => Some(Step::Renew),
            _ => None,
        };
        // An archived or restricted chat gets nothing new.
        if matches!(step, Some(Step::Create | Step::Renew))
            && unavailable_conversation(c, owner, &self.id)
                .await
                .map_err(unavailable)?
        {
            return Ok(None);
        }
        Ok(step)
    }
}

async fn goal(
    c: &mut SqliteConnection,
    owner: &str,
    conversation: &str,
    namespace: &str,
    now: i64,
) -> Result<Option<(String, String)>> {
    session(c, owner, conversation, namespace, now)
        .await
        .map_err(unavailable)
}

/// The text of the occurrence and the end of its claim key. For a goals timer that is the goal due
/// now followed by what the timer itself says; every other timer keeps its own text.
pub(super) async fn occurrence(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &OwnerId,
    namespace: Uuid,
    conversation: &str,
    instruction: String,
    now: i64,
) -> Result<(String, String)> {
    let ours: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM dormant_timer_targets WHERE owner_id=? AND namespace=? AND source_thread_id=?)")
        .bind(owner.to_string()).bind(namespace.to_string()).bind(SOURCE_THREAD)
        .fetch_one(&mut **tx).await.map_err(unavailable)?;
    if !ours {
        return Ok((instruction, String::new()));
    }
    let owner = owner.to_string();
    let (id, text) = goal(tx, &owner, conversation, &namespace.to_string(), now)
        .await?
        .ok_or(HistoryError::Conflict)?;
    Ok((format!("{text}\n\n{instruction}"), format!(":{id}")))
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
        Step::Withdraw => {
            let (generation, revision) = (timer.generation, timer.revision);
            replacement::retire_queued_in(tx, owner, namespace, generation, revision, now)
                .await
                .map(|_| ())
        }
    }
}
