//! When a goal works by itself: its first pass, the time of the next one and its rest.

// A pass of the timer supervisor gives every open goal one standing task and one scheduled start.
// A start is an ordinary system continuation that is due now; the gate holds it back until the
// chat may work: it is idle, from 07:00 to 22:00 in Berlin, one session a day, a second and a third
// only after progress and while the provider's weekly allowance lasts. A start that waits in line
// goes back when the owner writes first or when it waits too long, and is planned again. A session is a system input like any
// other: it answers nothing, approves nothing and gives no authority.

use super::*;
use crate::ledger::system_gate::granted;
use crate::ledger::system_limits::{limits_for_goals, RAN_OR_MAY_RUN};
use crate::production_runtime::cut_release::occurred_ms;
use crate::timers::input::owner_stopped_after;

const ZONE: &str = "Europe/Berlin";
const OPENS: i8 = 7;
const CLOSES: i8 = 22;
/// Chats start spread over the first two hours of the day, and of a new goal.
const SPREAD_MIN: i64 = 120;
const GAP_MS: i64 = 4 * 60 * 60 * 1000;
const BUSY_RETRY_MS: i64 = 5 * 60 * 1000;
/// All chats together begin one session in this time, so a backlog never starts at once.
const PACE_MS: i64 = 5 * 60 * 1000;
/// A session in line for longer is planned again: hour, allowance and chat may have changed.
const LINE_MS: i64 = 15 * 60 * 1000;
/// After this time without a word from the owner a goal that stopped looks again.
const REST_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// Dependency of a start that follows no recorded decision.
const KEY: &str = "session:";
/// Task key of the standing task Core creates for a goal.
const TASK_KEY: &str = "goal-session:";

/// `s` belongs to a goal session, or plans its next step.
pub(crate) const GOAL_WORK: &str =
    "(EXISTS(SELECT 1 FROM ledger_goal_iterations gi WHERE gi.owner_id=s.owner_id
        AND s.id IN (gi.planning_id,gi.execution_id))
      OR EXISTS(SELECT 1 FROM ledger_dependencies gd WHERE gd.id=s.dependency_id
        AND gd.kind='fact' AND gd.satisfied_by='system' AND gd.satisfied_run_id IS NULL
        AND gd.dependency_key GLOB 'session:*'))";

/// Whether a second and third session of the day may run, by provider.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GoalSessions {
    pub codex: bool,
    pub claude: bool,
}

struct Day {
    start: i64,
    opens: i64,
    /// How long after the first chats this one begins.
    spread: i64,
    closes: i64,
    /// When this chat may begin tomorrow.
    tomorrow: i64,
}

impl Day {
    fn of(conversation: &str, now: i64) -> Result<Self> {
        let date = jiff::Timestamp::from_millisecond(now)
            .and_then(|at| at.in_tz(ZONE))
            .map_err(unavailable)?
            .date();
        let next = date.tomorrow().map_err(unavailable)?;
        let at = |day: jiff::civil::Date, hour| {
            day.at(hour, 0, 0, 0)
                .in_tz(ZONE)
                .map(|at| at.timestamp().as_millisecond())
                .map_err(unavailable)
        };
        let id: Uuid = conversation.parse().map_err(unavailable)?;
        let spread = i64::from(id.as_fields().0) % SPREAD_MIN * 60_000;
        Ok(Self {
            start: at(date, 0)?,
            opens: at(date, OPENS)? + spread,
            spread,
            closes: at(date, CLOSES)?,
            tomorrow: at(next, OPENS)? + spread,
        })
    }

    /// When the first session of a goal starts.
    fn first(&self, now: i64) -> i64 {
        match self.opens.max(now + self.spread) {
            at if at < self.closes => at,
            _ => self.tomorrow,
        }
    }
}

pub(in crate::ledger) fn midnight(now: i64) -> Result<i64> {
    Ok(Day::of(&Uuid::nil().to_string(), now)?.start)
}

/// Why a session does not start now and when to look again; `None`: it may start.
pub(in crate::ledger) async fn not_yet(
    c: &mut Conn,
    owner: &str,
    conversation: &str,
    id: &str,
    now: i64,
    spare: GoalSessions,
) -> Result<Option<(SystemDeferral, i64)>> {
    let day = Day::of(conversation, now)?;
    if now >= day.closes {
        return Ok(Some((SystemDeferral::DailyLimit, day.tomorrow)));
    }
    if now < day.opens {
        return Ok(Some((SystemDeferral::DailyLimit, day.opens)));
    }
    // Whatever the chat has to do goes first, also another goal's session.
    let busy: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM production_runs WHERE owner_id=?1 AND conversation_id=?2
             AND role='deep' AND state IN ('starting','running'))
           OR EXISTS(SELECT 1 FROM execution_windows WHERE owner_id=?1 AND conversation_id=?2
             AND state IN ('opening','active','retiring'))
           OR EXISTS(SELECT 1 FROM execution_window_queue q
             JOIN reasoning_inbox i ON i.event_id=q.event_id AND i.state='queued'
             WHERE q.owner_id=?1 AND q.conversation_id=?2 AND q.state='queued')",
    )
    .bind(owner)
    .bind(conversation)
    .fetch_one(&mut *c)
    .await
    .map_err(unavailable)?;
    if busy {
        return Ok(Some((SystemDeferral::Carried, now + BUSY_RETRY_MS)));
    }
    let paced: Option<i64> = sqlx::query_scalar(&format!(
        "SELECT max(s.admitted_ms) FROM ledger_system_continuations s
         WHERE s.owner_id=? AND s.admitted_ms>? AND {GOAL_WORK} AND {RAN_OR_MAY_RUN}"
    ))
    .bind(owner)
    .bind(now - PACE_MS)
    .fetch_one(&mut *c)
    .await
    .map_err(unavailable)?;
    if let Some(last) = paced {
        return Ok(Some((SystemDeferral::Carried, last + PACE_MS)));
    }
    let (today, last): (i64, Option<i64>) = sqlx::query_as(&format!(
        "SELECT count(*),max(s.admitted_ms) FROM ledger_system_continuations s
         WHERE s.owner_id=? AND s.conversation_id=? AND s.admitted_ms>=?
           AND {GOAL_WORK} AND {RAN_OR_MAY_RUN}"
    ))
    .bind(owner)
    .bind(conversation)
    .bind(day.start)
    .fetch_one(&mut *c)
    .await
    .map_err(unavailable)?;
    let Some(last) = last else {
        return Ok(None);
    };
    let another = today < i64::from(CONTINUOUS_SESSIONS_PER_DAY)
        && today < allowed(c, owner, id).await?
        && progressed(c, owner, conversation).await?
        && has_spare(c, owner, conversation, spare).await?;
    let next = last + GAP_MS;
    Ok(if !another || next >= day.closes {
        Some((SystemDeferral::DailyLimit, day.tomorrow))
    } else {
        (next > now).then_some((SystemDeferral::HourlyLimit, next))
    })
}

/// The daily number the owner chose for the goal of this start.
async fn allowed(c: &mut Conn, owner: &str, id: &str) -> Result<i64> {
    let allowed: Option<i64> = sqlx::query_scalar(
        "SELECT p.max_wakes FROM ledger_system_continuations s
         JOIN ledger_continuous_goals p ON p.owner_id=s.owner_id AND p.task_id=s.task_id
         WHERE s.id=? AND s.owner_id=? ORDER BY p.max_wakes LIMIT 1",
    )
    .bind(id)
    .bind(owner)
    .fetch_optional(c)
    .await
    .map_err(unavailable)?;
    Ok(allowed.unwrap_or_default())
}

/// The run of the chat's last session itself recorded progress, and Core checked its evidence.
async fn progressed(c: &mut Conn, owner: &str, conversation: &str) -> Result<bool> {
    let last: Option<Option<String>> = sqlx::query_scalar(&format!(
        "SELECT (SELECT i.outcome FROM reasoning_inbox q JOIN ledger_goal_iterations i
               ON i.owner_id=s.owner_id AND i.result_run_id=q.admitted_run_id
             JOIN ledger_progress_marks p ON p.owner_id=i.owner_id
               AND p.evidence_id=i.evidence_id AND p.verified=1
             WHERE q.message_id=s.message_id ORDER BY i.rowid DESC LIMIT 1)
         FROM ledger_system_continuations s
         WHERE s.owner_id=? AND s.conversation_id=? AND s.admitted_ms IS NOT NULL
           AND {GOAL_WORK} AND {RAN_OR_MAY_RUN} ORDER BY s.admitted_ms DESC LIMIT 1"
    ))
    .bind(owner)
    .bind(conversation)
    .fetch_optional(c)
    .await
    .map_err(unavailable)?;
    let Some(last) = last.flatten() else {
        return Ok(false);
    };
    let score = score::Score::decode(&last)?;
    Ok(score.outcome == IterationOutcome::Progress && score.no_progress_passes == 0)
}

/// Whether a session that waited in line may still start: the owner has not written since, and
/// the wait was short and ended before the evening.
pub(in crate::ledger) async fn may_start(c: &mut Conn, id: &str, now: i64) -> Result<bool> {
    let (conversation, queued, wrote): (String, i64, bool) = sqlx::query_as(
        "SELECT s.conversation_id,s.admitted_ms,EXISTS(SELECT 1 FROM messages n
             LEFT JOIN message_authors a ON a.message_id=n.id
             LEFT JOIN message_request_sources b ON b.message_id=n.id
             WHERE n.conversation_id=s.conversation_id AND n.sequence>m.sequence
               AND coalesce(a.author,b.session_kind,'') IN ('owner','v1_owner','browser'))
         FROM ledger_system_continuations s JOIN messages m ON m.id=s.message_id WHERE s.id=?",
    )
    .bind(id)
    .fetch_one(c)
    .await
    .map_err(unavailable)?;
    Ok(!wrote && now < (queued + LINE_MS).min(Day::of(&conversation, queued)?.closes))
}

async fn has_spare(
    c: &mut Conn,
    owner: &str,
    conversation: &str,
    spare: GoalSessions,
) -> Result<bool> {
    let provider: Option<String> = sqlx::query_scalar(
        "SELECT provider_kind FROM session_bindings WHERE owner_id=? AND conversation_id=?
           AND role='deep' AND state<>'retired' ORDER BY deep_slot LIMIT 1",
    )
    .bind(owner)
    .bind(conversation)
    .fetch_optional(c)
    .await
    .map_err(unavailable)?;
    Ok(match provider.as_deref() {
        Some("codex") => spare.codex,
        Some("claude") => spare.claude,
        _ => false,
    })
}

/// The Stop boundary the goal may work past: the last one before the owner wrote in the chat again
/// or changed the goal. The second value is when he did so.
async fn last_word(
    c: &mut Conn,
    owner: &str,
    conversation: &str,
    goal: &str,
) -> Result<(i64, i64)> {
    let at = occurred_ms("e");
    sqlx::query_as(&format!(
        "WITH said AS (SELECT m.sequence,{at} AS at FROM messages m
             JOIN message_authors a ON a.message_id=m.id AND a.author='owner'
             JOIN events e ON e.message_id=m.id AND e.kind='message_accepted'
             WHERE m.owner_id=?1 AND m.conversation_id=?2 ORDER BY m.sequence DESC LIMIT 1),
           edited AS (SELECT max(occurred_ms) AS at FROM ledger_goal_events
             WHERE owner_id=?1 AND goal_id=?3 AND actor='owner')
         SELECT (SELECT coalesce(max(e.sequence),0) FROM production_stop_boundaries b
             JOIN events e ON e.id=b.event_id WHERE b.owner_id=?1 AND b.conversation_id=?2
               AND (e.sequence<(SELECT sequence FROM said) OR {at}<(SELECT at FROM edited))),
           max(coalesce((SELECT at FROM said),0),coalesce((SELECT at FROM edited),0))"
    ))
    .bind(owner)
    .bind(conversation)
    .bind(goal)
    .fetch_one(c)
    .await
    .map_err(unavailable)
}

/// The Stop boundary for the next start of the goal, or `None` while it rests. `own` is the start
/// that asks, if there is one already.
async fn wants(
    c: &mut Conn,
    owner: &str,
    goal: &str,
    policy: &Scope,
    now: i64,
    own: Option<&str>,
) -> Result<Option<i64>> {
    let conversation = &policy.conversation_id;
    if !policy.eligible
        || policy.max_wakes == 0
        || !goals::enabled(c, owner, conversation).await?
        || limits_for_goals(c, owner, conversation).await?.disabled()
        || follow_up::held(c, owner, policy, goal, now, None).await?
    {
        return Ok(None);
    }
    let carried: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM ledger_system_continuations
             WHERE owner_id=?1 AND task_id=?2 AND state='scheduled' AND id IS NOT ?4)
           OR EXISTS(SELECT 1 FROM ledger_continuations
             WHERE owner_id=?1 AND task_id=?2 AND state IN ('pending','queued') AND id IS NOT ?4)
           OR EXISTS(SELECT 1 FROM ledger_goal_iterations WHERE owner_id=?1 AND goal_id=?3
             AND decision IS NULL AND recovery_hold IS NULL)",
    )
    .bind(owner)
    .bind(&policy.task_id)
    .bind(goal)
    .bind(own)
    .fetch_one(&mut *c)
    .await
    .map_err(unavailable)?;
    if carried {
        return Ok(None);
    }
    let (cut, spoke) = last_word(c, owner, conversation, goal).await?;
    let stopped: bool =
        sqlx::query_scalar(&format!("SELECT {}", owner_stopped_after("?1", "?2", "?3")))
            .bind(owner)
            .bind(conversation)
            .bind(cut)
            .fetch_one(&mut *c)
            .await
            .map_err(unavailable)?;
    // The goal stopped itself, two sessions in a row recorded nothing or failed, or the owner let
    // a question pass: it is not asked again before he writes.
    let rests: bool = sqlx::query_scalar(
        "WITH last AS (SELECT decision,recovery_hold,recorded_ms FROM ledger_goal_iterations
             WHERE owner_id=?1 AND goal_id=?2 ORDER BY rowid DESC LIMIT 1),
           silent AS (SELECT s.admitted_ms FROM ledger_system_continuations s
             JOIN ledger_dependencies d ON d.id=s.dependency_id AND d.dependency_key=?3||?2
             JOIN reasoning_inbox q ON q.message_id=s.message_id
             JOIN production_runs r ON r.id=q.admitted_run_id AND r.state IN ('succeeded','failed')
             WHERE s.owner_id=?1 AND s.task_id=?4 AND s.id IS NOT ?6
               AND s.admitted_ms>max(?5,coalesce((SELECT recorded_ms FROM last),0)))
         SELECT EXISTS(SELECT 1 FROM last WHERE recorded_ms>?5 AND
             (json_extract(decision,'$.state')='stop' OR recovery_hold='continuous_no_progress'))
           OR (SELECT count(*) FROM silent)>=2
           OR EXISTS(SELECT 1 FROM ledger_requests WHERE owner_id=?1 AND task_id=?4 AND blocking=1
             AND state IN ('open','response_received','expired') AND expires_ms<=?7 AND created_ms>?8)",
    )
    .bind(owner)
    .bind(goal)
    .bind(KEY)
    .bind(&policy.task_id)
    .bind(spoke.max(now - REST_MS))
    .bind(own)
    .bind(now)
    .bind(spoke)
    .fetch_one(c)
    .await
    .map_err(unavailable)?;
    Ok((!stopped && !rests).then_some(cut))
}

/// The goal a start without a recorded decision is for.
async fn of(c: &mut Conn, owner: &str, id: &str) -> Result<Option<String>> {
    sqlx::query_scalar(&format!(
        "SELECT substr(d.dependency_key,{}) FROM ledger_system_continuations s
         JOIN ledger_dependencies d ON d.id=s.dependency_id
         WHERE s.id=? AND s.owner_id=? AND d.kind='fact' AND d.satisfied_by='system'
           AND d.satisfied_run_id IS NULL AND d.dependency_key GLOB '{KEY}*'",
        KEY.len() + 1
    ))
    .bind(id)
    .bind(owner)
    .fetch_optional(c)
    .await
    .map_err(unavailable)
}

/// Whether such a start is scheduled for the task.
pub(super) async fn started(c: &mut Conn, owner: &str, task: &str) -> Result<bool> {
    sqlx::query_scalar(&format!(
        "SELECT EXISTS(SELECT 1 FROM ledger_system_continuations s
           JOIN ledger_dependencies d ON d.id=s.dependency_id
         WHERE s.owner_id=? AND s.task_id=? AND s.state='scheduled'
           AND d.satisfied_by='system' AND d.dependency_key GLOB '{KEY}*')"
    ))
    .bind(owner)
    .bind(task)
    .fetch_one(c)
    .await
    .map_err(unavailable)
}

/// Whether such a start still fits, at its admission and again when its run begins.
pub(super) async fn admission(c: &mut Conn, owner: &str, id: &str, now: i64) -> Result<Admission> {
    let Some(goal) = of(c, owner, id).await? else {
        return Ok(Admission::Unrelated);
    };
    let Some(policy) = scope(c, owner, &goal).await? else {
        return Ok(Admission::Stale);
    };
    let task: String =
        sqlx::query_scalar("SELECT task_id FROM ledger_system_continuations WHERE id=?")
            .bind(id)
            .fetch_one(&mut *c)
            .await
            .map_err(unavailable)?;
    let ready = task == policy.task_id
        && wants(c, owner, &goal, &policy, now, Some(id))
            .await?
            .is_some();
    Ok(if ready {
        Admission::Ready
    } else {
        Admission::Stale
    })
}

/// What the chat is told when such a start runs.
pub(super) async fn render(c: &mut Conn, owner: &str, id: &str) -> Result<Option<String>> {
    let Some(goal) = of(c, owner, id).await? else {
        return Ok(None);
    };
    let (state, first): (String, bool) = sqlx::query_as(
        "SELECT state,NOT EXISTS(SELECT 1 FROM ledger_goal_iterations i
             WHERE i.owner_id=g.owner_id AND i.goal_id=g.id)
           AND NOT EXISTS(SELECT 1 FROM ledger_goal_events e
             WHERE e.owner_id=g.owner_id AND e.goal_id=g.id AND e.event='goal.approved')
         FROM ledger_goals g WHERE g.id=? AND g.owner_id=?",
    )
    .bind(&goal)
    .bind(owner)
    .fetch_one(c)
    .await
    .map_err(unavailable)?;
    let state: GoalState = serde_json::from_str(&state).map_err(unavailable)?;
    let check = if first && !state.owner_authored {
        "\nThis chat wrote the goal itself. First check whether it still makes sense. Record the answer in the goal's progress. If it does not, pause the goal and end here."
    } else {
        ""
    };
    Ok(Some(format!(
        "work session for goal {goal} \"{}\".{check}\nRead the goal, its target, date and blockers. Take the one next step that helps most, then record the result with goal-iteration-result and one decision with goal-iteration-decide. If only the owner can move it, ask once. If somebody else must act, record a wait with a date",
        state.title
    )))
}

#[derive(sqlx::FromRow)]
struct Open {
    id: String,
    conversation_id: String,
    title: String,
    objective: Option<String>,
}

/// Open goals without a scheduled start (?1 owner). What else holds one back is asked per goal.
async fn open(c: &mut Conn, owner: &str) -> Result<Vec<Open>> {
    sqlx::query_as(&format!(
        "SELECT g.id,g.conversation_id,json_extract(g.state,'$.title') AS title,
             json_extract(g.state,'$.objective') AS objective
         FROM ledger_goals g JOIN ledger_goal_settings USING(owner_id,conversation_id)
         JOIN ledger_enrollments USING(owner_id,conversation_id)
         LEFT JOIN ledger_continuous_goals p ON p.owner_id=g.owner_id AND p.goal_id=g.id
         WHERE g.owner_id=? AND json_extract(g.state,'$.status')='active'
           AND g.source_failure IS NULL AND NOT ({LINKED_PAUSE}) AND coalesce(p.max_wakes,1)>0
           AND NOT EXISTS(SELECT 1 FROM ledger_system_continuations s
             WHERE s.owner_id=g.owner_id AND s.task_id=p.task_id AND s.state='scheduled')
         ORDER BY g.rowid"
    ))
    .bind(owner)
    .fetch_all(c)
    .await
    .map_err(unavailable)
}

/// Whether the goal may get a new standing task. One the owner paused or cancelled is his answer.
async fn replaceable(
    c: &mut Conn,
    owner: &str,
    goal: &Open,
    policy: Option<&Scope>,
) -> Result<bool> {
    if limits_for_goals(c, owner, &goal.conversation_id)
        .await?
        .disabled()
        || !granted(c, owner, &goal.conversation_id).await?
    {
        return Ok(false);
    }
    let Some(policy) = policy else {
        return Ok(true);
    };
    let owners: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM ledger_tasks t
           JOIN ledger_continuous_goals p ON p.owner_id=t.owner_id AND p.task_id=t.id
           WHERE t.id=? AND (t.control='paused'
           OR (t.lifecycle='cancelled' AND EXISTS(SELECT 1 FROM ledger_events e
             WHERE e.entity_id=t.id AND e.entity='task' AND e.event='task.cancelled'
               AND e.actor='owner' AND e.occurred_ms>=p.updated_ms))))",
    )
    .bind(&policy.task_id)
    .fetch_one(c)
    .await
    .map_err(unavailable)?;
    Ok(!owners)
}

/// The goal's standing task: the one it has, or a new one when it has none that can be used.
async fn standing(c: &mut Conn, log: &Log<'_>, goal: &Open) -> Result<Option<Scope>> {
    let owner = log.owner;
    let policy = scope(c, owner, &goal.id).await?;
    if policy.as_ref().is_some_and(|policy| policy.eligible) {
        return Ok(policy);
    }
    if !replaceable(c, owner, goal, policy.as_ref()).await? {
        return Ok(None);
    }
    let id = Uuid::new_v4().to_string();
    let number = next_number(c, false, owner).await?;
    let title: String = format!("Work on: {}", goal.title)
        .chars()
        .take(100)
        .collect();
    let outcome = goal.objective.as_deref().unwrap_or(&goal.title);
    sqlx::query("INSERT INTO ledger_tasks(id,owner_id,conversation_id,number,task_key,title,outcome,acceptance,lifecycle,control,priority,revision,created_by,created_ms,updated_ms) VALUES(?,?,?,?,?,?,?,'The goal is reached or closed.','active','enabled',1,1,'system',?,?)")
        .bind(&id).bind(owner).bind(&goal.conversation_id).bind(number)
        .bind(format!("{TASK_KEY}{id}")).bind(title).bind(outcome).bind(log.now).bind(log.now)
        .execute(&mut *c).await.map_err(unavailable)?;
    log.append(c, &goal.conversation_id, "task", &id, 1, "task.created")
        .await?;
    sqlx::query("INSERT INTO ledger_task_goal_links(owner_id,task_id,goal_id,set_by,set_ms) VALUES(?,?,?,'agent',?)")
        .bind(owner).bind(&id).bind(&goal.id).bind(log.now)
        .execute(&mut *c).await.map_err(unavailable)?;
    sqlx::query("INSERT INTO ledger_continuous_goals VALUES(?,?,?,?,1,?,?)
        ON CONFLICT(owner_id,goal_id) DO UPDATE SET task_id=excluded.task_id,revision=revision+1,updated_ms=excluded.updated_ms")
        .bind(owner).bind(&goal.conversation_id).bind(&goal.id).bind(&id)
        .bind(CONTINUOUS_SESSIONS_PER_DAY).bind(log.now)
        .execute(&mut *c).await.map_err(unavailable)?;
    scope(c, owner, &goal.id).await
}

/// Whether a goal waits for its next start: a plain read, so an idle pass takes no write lock.
pub(crate) async fn needed(c: &mut Conn, owner: &str, now: i64) -> Result<bool> {
    for goal in open(c, owner).await? {
        let ready = match scope(c, owner, &goal.id).await? {
            Some(policy) if policy.eligible => wants(c, owner, &goal.id, &policy, now, None)
                .await?
                .is_some(),
            policy => replaceable(c, owner, &goal, policy.as_ref()).await?,
        };
        if ready {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) async fn schedule_starts(c: &mut Conn, owner: &str, now: i64) -> Result<()> {
    for goal in open(c, owner).await? {
        let command = format!("{KEY}{}", goal.id);
        let log = Log {
            owner,
            actor: LedgerActor::System,
            channel: LedgerChannel::System,
            command_id: &command,
            now,
        };
        let Some(policy) = standing(c, &log, &goal).await? else {
            continue;
        };
        let Some(cut) = wants(c, owner, &goal.id, &policy, now, None).await? else {
            continue;
        };
        let task = policy.task(c, owner).await?;
        let began: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM ledger_system_continuations WHERE task_id=?)",
        )
        .bind(&policy.task_id)
        .fetch_one(&mut *c)
        .await
        .map_err(unavailable)?;
        let dependency: String = sqlx::query_scalar(
            "INSERT INTO ledger_dependencies(id,owner_id,conversation_id,task_id,dependency_key,
               kind,description,state,satisfied_by,satisfied_reason,satisfied_ms,created_ms,updated_ms)
             VALUES(?1,?2,?3,?4,?5,'fact','The goal is open','satisfied','system',
               'The goal is open',?6,?6,?6)
             ON CONFLICT(owner_id,task_id,dependency_key) DO UPDATE SET updated_ms=?6 RETURNING id",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(owner)
        .bind(&goal.conversation_id)
        .bind(&policy.task_id)
        .bind(&command)
        .bind(now)
        .fetch_one(&mut *c)
        .await
        .map_err(unavailable)?;
        let start = Schedule {
            task: &task,
            cause: SystemCause::DependencySatisfied,
            dependency: &dependency,
            parent: None,
            hop: 0,
            due_ms: if began {
                now
            } else {
                Day::of(&goal.conversation_id, now)?.first(now)
            },
            run: None,
        };
        schedule_with_log(c, &log, start, Some(cut)).await?;
    }
    Ok(())
}
