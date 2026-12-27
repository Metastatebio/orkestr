//! One automatic start before the deadline of a task.

// The timer supervisor's pass finds open tasks whose deadline is near: one day before it,
// or, when less than a day was left at the task's last change, after half of that time.
// The start is an ordinary system continuation that is due now, so the gate, the limits and
// the owner's Stop apply as to any other. The satisfied dependency `deadline:<ms>` is the
// mark: one start per deadline. Nothing is planned ahead, so a moved deadline or a closed
// task needs no clean-up, and a wait the chat set itself is never replaced.

use super::rows::load_task;
use super::system_limits::chain;
use super::wait::{schedule_with_log, Schedule};
use super::*;
use crate::production_runtime::cut_release::occurred_ms;

const DAY_MS: i64 = 86_400_000;
/// Starts per pass; a later pass takes the rest.
const PASS_LIMIT: i64 = 8;

/// Tasks whose deadline start is due (?1 owner, ?2 now). Not one that waits for the owner's
/// answer (it is under Needs you) or that has a follow-up scheduled already.
async fn near(c: &mut Conn, owner: &str, now: i64) -> Result<Vec<(String, i64)>> {
    sqlx::query_as(
        "SELECT t.id,t.deadline_ms FROM ledger_tasks t
         WHERE t.owner_id=?1 AND t.lifecycle IN ('planned','active') AND t.control='enabled'
           AND t.deadline_ms>?2
           AND t.deadline_ms-CASE WHEN t.deadline_ms-t.updated_ms>?3 THEN ?3
               ELSE (t.deadline_ms-t.updated_ms)/2 END<=?2
           AND NOT EXISTS(SELECT 1 FROM ledger_dependencies d WHERE d.owner_id=t.owner_id
               AND d.task_id=t.id AND d.dependency_key='deadline:'||t.deadline_ms)
           AND NOT EXISTS(SELECT 1 FROM ledger_system_continuations s WHERE s.owner_id=t.owner_id
               AND s.task_id=t.id AND s.state='scheduled' AND s.cause='dependency_satisfied')
           AND NOT EXISTS(SELECT 1 FROM ledger_requests r WHERE r.owner_id=t.owner_id
               AND r.task_id=t.id AND r.blocking=1 AND r.state IN ('open','response_received'))
         ORDER BY t.deadline_ms,t.id LIMIT ?4",
    )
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
    for (id, deadline) in near(c, owner, now).await? {
        let task = load_task(c, owner, Uuid::parse_str(&id).map_err(unavailable)?).await?;
        let conversation = task.conversation_id.to_string();
        // An owner Stop after the task's last change also stops this start.
        let stop_cut: i64 = sqlx::query_scalar(&format!(
            "SELECT coalesce(max(e.sequence),0) FROM production_stop_boundaries b
             JOIN events e ON e.id=b.event_id
             WHERE b.owner_id=? AND b.conversation_id=? AND {}<=?",
            occurred_ms("e")
        ))
        .bind(owner)
        .bind(&conversation)
        .bind(task.updated_ms)
        .fetch_one(&mut *c)
        .await
        .map_err(unavailable)?;
        let dependency = Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO ledger_dependencies(id,owner_id,conversation_id,task_id,dependency_key,
               kind,description,state,satisfied_by,satisfied_reason,satisfied_ms,created_ms,updated_ms)
             VALUES(?1,?2,?3,?4,'deadline:'||?5,'fact','The deadline is near','satisfied',
               'system','The deadline is near',?6,?6,?6)",
        )
        .bind(&dependency)
        .bind(owner)
        .bind(&conversation)
        .bind(&id)
        .bind(deadline)
        .bind(now)
        .execute(&mut *c)
        .await
        .map_err(unavailable)?;
        let hop = chain(c, owner, &conversation).await?;
        let log = Log {
            owner,
            actor: LedgerActor::System,
            channel: LedgerChannel::System,
            command_id: &format!("deadline:{dependency}"),
            now,
        };
        let start = Schedule {
            task: &task,
            cause: SystemCause::DependencySatisfied,
            dependency: &dependency,
            parent: None,
            hop: hop.min(i64::from(LEDGER_SYSTEM_HOP_CEILING)),
            due_ms: now,
            run: None,
        };
        schedule_with_log(c, &log, start, Some(stop_cut)).await?;
    }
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
