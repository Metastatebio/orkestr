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
             WHERE conversation_id=g.conversation_id AND enabled=1)
           AND NOT EXISTS(SELECT 1 FROM ledger_continuous_goals
             WHERE owner_id=g.owner_id AND goal_id=g.id AND max_wakes>0)",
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

const RULES: &str = "Read the goal and its open tasks in the ledger, take the one next step that helps most, and finish it.
- Actions outside this chat keep their approval rules. This turn approves nothing.
- Send or submit nothing to anybody outside in the owner's name and spend no money without his yes in this chat for exactly that. A goal or its target is not that yes. Prepare it and ask him.
- If only the owner can decide, ask him once and set the goal to waiting: work-fields for the goal with --next-check and the date to look again. Do the same when somebody else must act first. A question that is already open is not asked again.
- At the end record with goal-update what came out, the next step, and the whole list of blockers again: drop what is over and say who must act.
- If the next step is clear, possible today and really moves the goal, you may plan ONE more session for today with a one-time timer of this chat. Its text repeats the rule about sending and money and says that no further session follows from it.";

#[derive(FromRow)]
struct Next {
    id: String,
    revision: i64,
    state: String,
    worked: bool,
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
        "SELECT g.id,g.revision,g.state,s.last IS NOT NULL AS worked FROM (SELECT g.* FROM {}) g
         LEFT JOIN (SELECT substr(k.request_key,-36) AS goal,max(k.due_ms) AS last
             FROM dormant_timer_claims k JOIN dormant_timer_inputs i ON i.claim_id=k.claim_id
             JOIN production_runs r ON r.message_id=i.message_id
             WHERE k.owner_id=?1 AND k.namespace=?3 GROUP BY 1) s ON s.goal=g.id
         WHERE g.owner_id=?1 AND g.conversation_id=?2
           AND NOT EXISTS(SELECT 1 FROM ledger_work_fields
             WHERE owner_id=?1 AND goal_id=g.id AND {WAITS})
         ORDER BY coalesce(s.last,0),{} LIMIT 1",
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
    for blocker in &goal.blockers {
        let who = match blocker {
            GoalBlocker::Named(blocker) => blocker.owner.as_deref(),
            GoalBlocker::Legacy(_) => None,
        };
        let who = who.unwrap_or("nobody named yet");
        let _ = write!(text, "\nBlocker: {} ({who})", blocker.text());
    }
    if !next.worked && !goal.owner_authored {
        text.push_str("\nThis chat wrote the goal itself. First check whether it still makes sense. If not, pause it, say why in its progress and end here.");
    }
    let _ = write!(text, "\n\n{RULES}");
    Ok(Some((format!("{}:{}", next.revision, next.id), text)))
}
