//! One automatic start before the deadline of a task.

// Setting a deadline plans its start: the event `task.deadline_start:<ms>` says for which moment
// and since when. A turn that another person of a group started saves the date only, as every
// date does that was saved before this existed. The timer supervisor's pass finds open tasks
// whose planned deadline is near: one day before it, or, when less than a day was left at the
// setting, after half of that time. The start is an ordinary system continuation that is due
// now, so the gate, the limits and the owner's Stop apply as to any other. The satisfied
// dependency `deadline:<ms>` names what it is for. A start that was replaced before it was
// queued is planned again. A wait the chat set itself is never replaced.

use super::command::Ctx;
use super::rows::load_task;
use super::system_limits::{chain, limits_or, waits_for_owner, DEADLINE_ALLOWANCE};
use super::wait::{schedule_with_log, Schedule};
use super::*;
use crate::production_runtime::{cut_release::occurred_ms, member_turn};

const DAY_MS: i64 = 86_400_000;
/// Starts per pass; a later pass takes the rest.
const PASS_LIMIT: i64 = 8;

/// The event that planned the start for the current deadline of `ledger_tasks t`: its last
/// setting, unless that one saved the date only.
const PLANNED: &str = "a.sequence=(SELECT max(e.sequence) FROM ledger_events e
    WHERE e.entity_id=t.id AND e.entity='task'
      AND (e.event='task.deadline_set' OR e.event GLOB 'task.deadline_start:*'))
  AND a.event='task.deadline_start:'||t.deadline_ms";

/// Plan the start for the deadline just set, or say why there is none.
pub(super) async fn plan(c: &mut Conn, ctx: &Ctx<'_>, task: &LedgerTask) -> Result<Option<String>> {
    let Some(at) = task.deadline_ms else {
        return Ok(None);
    };
    if let Some(run) = ctx.caller.run() {
        if member_turn(c, &run.to_string())
            .await
            .map_err(unavailable)?
        {
            return Ok(Some("deadline_saved_without_start".into()));
        }
    }
    let conversation = task.conversation_id.to_string();
    let event = format!("task.deadline_start:{at}");
    let id = task.id.to_string();
    ctx.log()
        .append(c, &conversation, "task", &id, task.revision, &event)
        .await?;
    let off = limits_or(c, &ctx.owner, &conversation, DEADLINE_ALLOWANCE)
        .await?
        .disabled();
    Ok(off.then(|| "deadline_starts_off".into()))
}

/// Whether the task's current deadline has a planned start.
pub(super) async fn planned(c: &mut Conn, task: LedgerTaskId) -> Result<bool> {
    sqlx::query_scalar(&format!(
        "SELECT EXISTS(SELECT 1 FROM ledger_tasks t JOIN ledger_events a ON {PLANNED} WHERE t.id=?)"
    ))
    .bind(task.to_string())
    .fetch_one(c)
    .await
    .map_err(unavailable)
}

/// Tasks whose deadline start is due (?1 owner, ?2 now), with the time it was planned. Not one
/// that waits for the owner's answer (it is under Needs you) or that has a follow-up scheduled.
async fn near(c: &mut Conn, owner: &str, now: i64) -> Result<Vec<(String, i64, i64)>> {
    sqlx::query_as(&format!(
        "SELECT t.id,t.deadline_ms,a.occurred_ms FROM ledger_tasks t JOIN ledger_events a ON {PLANNED}
         WHERE t.owner_id=?1 AND t.lifecycle IN ('planned','active') AND t.control='enabled'
           AND t.deadline_ms>?2
           AND t.deadline_ms-min(?3,(t.deadline_ms-a.occurred_ms)/2)<=?2
           AND NOT EXISTS(SELECT 1 FROM ledger_dependencies d
               JOIN ledger_system_continuations s ON s.dependency_id=d.id
               WHERE d.owner_id=t.owner_id AND d.task_id=t.id
                 AND d.dependency_key='deadline:'||t.deadline_ms AND s.created_ms>=a.occurred_ms
                 AND (s.state='admitted' OR s.closed='owner_stop'))
           AND NOT EXISTS(SELECT 1 FROM ledger_system_continuations s WHERE s.owner_id=t.owner_id
               AND s.task_id=t.id AND s.state='scheduled' AND s.cause='dependency_satisfied')
           AND NOT {asked}
         ORDER BY t.deadline_ms,t.id LIMIT ?4",
        asked = waits_for_owner("t.owner_id", "t.id", "?2"),
    ))
    .bind(owner)
    .bind(now)
    .bind(DAY_MS)
    .bind(PASS_LIMIT)
    .fetch_all(c)
    .await
    .map_err(unavailable)
}

/// Whether a start is due: a plain read, so an idle pass takes no write lock.
pub(crate) async fn needed(c: &mut Conn, owner: &str, now: i64) -> Result<bool> {
    Ok(!near(c, owner, now).await?.is_empty())
}

pub(crate) async fn schedule_near(c: &mut Conn, owner: &str, now: i64) -> Result<()> {
    for (id, deadline, since) in near(c, owner, now).await? {
        let task = load_task(c, owner, Uuid::parse_str(&id).map_err(unavailable)?).await?;
        let conversation = task.conversation_id.to_string();
        // An owner Stop since the deadline was set also stops this start.
        let stop_cut: i64 = sqlx::query_scalar(&format!(
            "SELECT coalesce(max(e.sequence),0) FROM production_stop_boundaries b
             JOIN events e ON e.id=b.event_id
             WHERE b.owner_id=? AND b.conversation_id=? AND {}<?",
            occurred_ms("e")
        ))
        .bind(owner)
        .bind(&conversation)
        .bind(since)
        .fetch_one(&mut *c)
        .await
        .map_err(unavailable)?;
        let key = format!("deadline:{deadline}");
        let why = "The deadline is near";
        start_now(c, owner, &task, &key, why, Some(stop_cut), now).await?;
    }
    Ok(())
}

/// Schedules a start of Core's own for the task, due now. The satisfied dependency `key` says what
/// it is for.
pub(super) async fn start_now(
    c: &mut Conn,
    owner: &str,
    task: &LedgerTask,
    key: &str,
    why: &str,
    stop_cut: Option<i64>,
    now: i64,
) -> Result<()> {
    let conversation = task.conversation_id.to_string();
    let dependency: String = sqlx::query_scalar(
        "INSERT INTO ledger_dependencies(id,owner_id,conversation_id,task_id,dependency_key,
           kind,description,state,satisfied_by,satisfied_reason,satisfied_ms,created_ms,updated_ms)
         VALUES(?1,?2,?3,?4,?5,'fact',?6,'satisfied','system',?6,?7,?7,?7)
         ON CONFLICT(owner_id,task_id,dependency_key) DO UPDATE SET updated_ms=?7 RETURNING id",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(owner)
    .bind(&conversation)
    .bind(task.id.to_string())
    .bind(key)
    .bind(why)
    .bind(now)
    .fetch_one(&mut *c)
    .await
    .map_err(unavailable)?;
    let hop = chain(c, owner, &conversation).await?;
    let kind = key.split(':').next().unwrap_or(key);
    let log = Log {
        owner,
        actor: LedgerActor::System,
        channel: LedgerChannel::System,
        command_id: &format!("{kind}:{dependency}"),
        now,
    };
    let start = Schedule {
        task,
        cause: SystemCause::DependencySatisfied,
        dependency: &dependency,
        parent: None,
        hop: hop.min(i64::from(LEDGER_SYSTEM_HOP_CEILING)),
        due_ms: now,
        run: None,
    };
    schedule_with_log(c, &log, start, stop_cut).await?;
    Ok(())
}

/// The deadline a continuation was scheduled for, if it is a deadline start.
pub(super) async fn of(c: &mut Conn, owner: &str, dependency: &str) -> Result<Option<i64>> {
    sqlx::query_scalar(
        "SELECT CAST(substr(dependency_key,10) AS INTEGER) FROM ledger_dependencies
         WHERE id=? AND owner_id=? AND satisfied_by='system' AND dependency_key GLOB 'deadline:[0-9]*'",
    )
    .bind(dependency)
    .bind(owner)
    .fetch_optional(c)
    .await
    .map_err(unavailable)
}
