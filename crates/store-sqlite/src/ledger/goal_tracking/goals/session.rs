//! Which goal a chat works on when its goals timer fires, and what the chat is told.
//! When it fires is the timer engine's business (`timers/goal_sessions.rs`).
use super::*;
use crate::conversation::archive::archived_sql;
use crate::ledger::enrollment::PARTICIPATING;
use std::fmt::Write as _;

/// SQL: goals `g` a chat works on at its own times. The one check for creating the timer, for its
/// runs and for their start.
pub(crate) fn worked_on() -> String {
    let archived = archived_sql("g.owner_id", "g.conversation_id");
    format!(
        "ledger_goals g
         JOIN ledger_enrollments n USING(owner_id,conversation_id)
         JOIN agent_timer_grants w ON w.owner_id=g.owner_id AND w.conversation_id=g.conversation_id
           AND w.grant_hash IS NOT NULL
         WHERE json_extract(g.state,'$.status')='active' AND g.source_failure IS NULL
           AND NOT {} AND {PARTICIPATING} AND NOT {archived} AND NOT ({LINKED_PAUSE})
           AND NOT EXISTS(SELECT 1 FROM restricted_threads
             WHERE conversation_id=g.conversation_id AND enabled=1)",
        switched_off("g.owner_id", "g.conversation_id")
    )
}

/// SQL: goals were switched off in the chat. Where nobody ever set it, they are on.
pub(super) fn switched_off(owner: &str, conversation: &str) -> String {
    format!(
        "coalesce((SELECT e.event FROM ledger_goal_events e WHERE e.owner_id={owner}
           AND e.conversation_id={conversation} AND e.event IN ('goals.enabled','goals.disabled')
           ORDER BY e.sequence DESC LIMIT 1),'')='goals.disabled'"
    )
}

/// SQL: the work fields record a wait whose date, if it has one, has not come. The day changes in UTC.
const WAITS: &str = "(json_extract(fields,'$.wait.kind')='conditions' AND json_array_length(fields,'$.wait.conditions')>0
       OR json_extract(fields,'$.next_check.kind')='date')
     AND coalesce(json_extract(fields,'$.next_check.date')>date(?4/1000,'unixepoch'),1)";

/// Sessions in a row without a step after which a goal is stuck.
const STUCK_AFTER: i64 = 3;
/// Part of [`RULES`]. Only sessions that were told it count, so a session from before it never does.
const STEP_RULE: &str = "record it with work-progress for the goal";

const RULES: &str = "Read the goal and its open tasks in the ledger, take the one next step that helps most, and finish it.
- Actions outside this chat keep their approval rules. This turn approves nothing.
- Send or submit nothing to anybody outside in the owner's name and spend no money without his yes in this chat for exactly that. A goal or its target is not that yes. Prepare it and ask him.
- If only the owner can decide, publish one question to him as the ledger guide says (request-publish): one line of plain English that names the thing, and for a message or a payment also to whom and how much. Never ask for a code or a fixed wording; a clear yes is enough. Then set the goal to waiting: work-fields for the goal with --next-check and the date to look again. A question that is already open is not asked again. If he answered it in this chat, record the answer first. If he declined or postponed it, close the question; ask again only when his date has come.
- If another chat must act first, send it one peer note: what you need, why, and by when. Then write \"asked DATE, reply by DATE\" in the blocker, name chat:NAME as the one who must act, and wait with --next-check until that date. One note per blocker, ever, and at most one per session. No reply by the date: read that chat once, then go another way or ask the owner.
- If anybody else must act first, wait with --next-check and the date to look again.
- At the end record with goal-update what came out, the next step, and the whole list of blockers again: drop what is over and say who must act. If it waits for an answer to an open question, write the number of the question (R-12) in it.
- A question that Core opened because a task continued itself or missed its turn is yours, not the owner's. It can stand for several stopped tasks of this chat: do the next step of each now or close it, then withdraw the question with request-cancel. If one of them still needs automatic checks, leave the question open; the daily list asks the owner.
- Only two things are a step: the number of the target moved, or something was finished. After goal-update record it with work-progress for the goal and its evidence: --progress-kind checkpoint for the number, deliverable for the finished thing (a message, a pull request or a completed task). Without one of the two record no step.
- If the next step is clear, possible today and really moves the goal, you may plan ONE more session for today with a one-time timer of this chat. Its text repeats the rule about sending and money and says that no further session follows from it.";

/// SQL: sessions of goal `g` that ended since its last step: progress recorded with evidence for the
/// goal or a task linked to it, or such a task completed.
pub(super) fn without_step() -> String {
    const TASKS: &str = "ledger_task_goal_links l WHERE l.owner_id=g.owner_id AND l.goal_id=g.id";
    format!(
        "(SELECT count(*) FROM dormant_timer_targets x
         JOIN dormant_timer_claims k ON k.owner_id=x.owner_id AND k.namespace=x.namespace
         JOIN dormant_timer_inputs i ON i.claim_id=k.claim_id
         JOIN production_runs r ON r.message_id=i.message_id AND r.state='succeeded'
         JOIN messages m ON m.id=i.message_id
         WHERE x.owner_id=g.owner_id AND x.conversation_id=g.conversation_id
           AND x.source_thread_id='orkestr:goals' AND substr(k.request_key,-36)=g.id
           AND instr(m.text,'{STEP_RULE}')>0
           AND k.due_ms>coalesce((SELECT max(e.recorded_ms) FROM ledger_progress_marks p
             JOIN ledger_evidence_refs e ON e.owner_id=p.owner_id AND e.id=p.evidence_id
             WHERE p.owner_id=g.owner_id AND (p.subject_kind='goal' AND p.subject_id=g.id
               OR p.subject_kind='task' AND p.subject_id IN (SELECT l.task_id FROM {TASKS}))),0)
           AND k.due_ms>coalesce((SELECT max(json_extract(t.completion,'$.completed_ms'))
             FROM ledger_tasks t WHERE t.owner_id=g.owner_id
               AND t.id IN (SELECT l.task_id FROM {TASKS})),0))"
    )
}

/// The number of those sessions once there are enough of them.
pub(super) fn stuck(sessions: i64) -> Option<u32> {
    u32::try_from(sessions)
        .ok()
        .filter(|_| sessions >= STUCK_AFTER)
}

#[derive(FromRow)]
struct Next {
    id: String,
    revision: i64,
    state: String,
    worked: bool,
    asked: bool,
    without_step: i64,
}

/// The goal that is due next and the text for its session: the one longest without a session, then
/// the owner's order. One that waits until a later date is passed over. `None`: nothing to do.
/// The goal comes as `<revision>:<id>`.
pub(crate) async fn session(
    c: &mut Conn,
    owner: &str,
    conversation: &str,
    timer: &str,
    now: i64,
) -> Result<Option<(String, String)>> {
    let next: Option<Next> = sqlx::query_as(&format!(
        "SELECT g.id,g.revision,g.state,s.last IS NOT NULL AS worked,
           EXISTS(SELECT 1 FROM ledger_requests q WHERE q.owner_id=?1 AND q.conversation_id=?2
             AND q.state='open' AND coalesce(q.expires_ms>?4,1)) AS asked,
           {} AS without_step FROM (SELECT g.* FROM {}) g
         LEFT JOIN (SELECT substr(k.request_key,-36) AS goal,max(k.due_ms) AS last
             FROM dormant_timer_claims k JOIN dormant_timer_inputs i ON i.claim_id=k.claim_id
             JOIN production_runs r ON r.message_id=i.message_id
             WHERE k.owner_id=?1 AND k.namespace=?3 GROUP BY 1) s ON s.goal=g.id
         WHERE g.owner_id=?1 AND g.conversation_id=?2
           AND NOT EXISTS(SELECT 1 FROM ledger_work_fields
             WHERE owner_id=?1 AND goal_id=g.id AND {WAITS})
         ORDER BY coalesce(s.last,0),{} LIMIT 1",
        without_step(),
        worked_on(),
        order::ORDER
    ))
    .bind(owner)
    .bind(conversation)
    .bind(timer)
    .bind(now)
    .fetch_optional(c)
    .await
    .map_err(unavailable)?;
    let Some(next) = next else {
        return Ok(None);
    };
    let goal: GoalState = serde_json::from_str(&next.state).map_err(unavailable)?;
    let mut text = format!(
        "[Goal session, started by Core at its daily time. Not a message from the owner.]\n\
         Work on this goal of the chat: \"{}\" ({})",
        goal.title, next.id
    );
    let by = goal.due.map(|due| format!("by {due}"));
    for (label, value) in [
        ("Objective", goal.objective),
        ("Target", goal.target),
        ("Date", by),
        ("Last result", goal.progress),
        ("Next step so far", goal.next_recommendation),
    ] {
        if let Some(value) = value {
            let _ = write!(text, "\n{label}: {value}");
        }
    }
    let mut on_owner = false;
    for blocker in &goal.blockers {
        let who = match blocker {
            GoalBlocker::Named(blocker) => {
                on_owner |= blocker.on() == Some(BlockedOn::Owner);
                blocker.owner.as_deref()
            }
            GoalBlocker::Legacy(_) => None,
        };
        let who = who.unwrap_or("nobody named yet");
        let _ = write!(text, "\nBlocker: {} ({who})", blocker.text());
    }
    if on_owner && !next.asked {
        text.push_str("\nThe goal waits for the owner, but no question to him is open in this chat. Ask him today, unless he declined or postponed it: then wait for his date or go another way. Drop the blocker if it is over.");
    }
    if let Some(sessions) = stuck(next.without_step) {
        let _ = write!(text, "\nThis goal is stuck: {sessions} sessions without a step. Do not do the same again. Go another way, or ask the owner one question.");
    }
    if !next.worked && !goal.owner_authored {
        text.push_str("\nThis chat wrote the goal itself. First check whether it still makes sense. If not, pause it, say why in its progress and end here.");
    }
    let _ = write!(text, "\n\n{RULES}");
    Ok(Some((format!("{}:{}", next.revision, next.id), text)))
}
