//! One automatic start before a task's deadline.
use super::tests_fixture::*;
use super::*;
use crate::production_runtime::LedgerSystemTick;

const MINUTE: i64 = 60_000;
const DAY: i64 = 86_400_000;

async fn deadline(lab: &Lab, id: &str, task: LedgerTaskId, at: Option<i64>) -> LedgerReceipt {
    let revision = lab.detail(task).await.task.revision;
    let command = TaskSetDeadline {
        task_id: task,
        expected_revision: revision,
        deadline_ms: at,
        deadline_timezone: at.map(|_| "Europe/Berlin".into()),
    };
    lab.agent(id, LedgerCommand::TaskSetDeadline(command))
        .await
        .unwrap()
}

/// The task's last change was `ago` ms before now.
async fn changed(lab: &Lab, task: LedgerTaskId, ago: i64) {
    sqlx::query("UPDATE ledger_tasks SET updated_ms=? WHERE id=?")
        .bind(lab_now() - ago)
        .bind(task.to_string())
        .execute(&lab.store().pool)
        .await
        .unwrap();
}

async fn supervisor(lab: &Lab) -> Store {
    lab.store()
        .authorize_timer_supervisor(lab.case.token())
        .await
        .unwrap()
}

async fn pass(supervisor: &Store) -> LedgerSystemTick {
    supervisor.advance_ledger_system(false, &[]).await.unwrap()
}

#[tokio::test]
async fn a_deadline_starts_its_task_once_halfway_or_a_day_before() {
    let mut lab = Lab::new().await;
    let sup = supervisor(&lab).await;
    let (short, long) = (lab.task("short").await, lab.task("long").await);
    // A wait of the chat itself stays as it is.
    lab.agent("w", wait(short, lab_now() + 5 * DAY))
        .await
        .unwrap();
    deadline(&lab, "d1", short, Some(lab_now() + 10 * MINUTE)).await;
    deadline(&lab, "d2", long, Some(lab_now() + DAY + 5 * MINUTE)).await;
    assert_eq!(pass(&sup).await, LedgerSystemTick::default());

    changed(&lab, short, 11 * MINUTE).await;
    changed(&lab, long, 3 * DAY).await;
    assert_eq!(pass(&sup).await.admitted, 1);
    let text: String = sqlx::query_scalar(
        "SELECT text FROM messages WHERE substr(request_key,1,14)='ledger-system:'",
    )
    .fetch_one(&lab.store().pool)
    .await
    .unwrap();
    assert!(text.contains("the task is due") && text.contains("Europe/Berlin"));
    let waits = lab.detail(short).await.dependencies;
    assert!(waits
        .iter()
        .any(|d| d.kind == DependencyKind::ScheduledTime && d.state == DependencyState::Waiting));
    lab.next_turn("start").await;
    assert_eq!(pass(&sup).await, LedgerSystemTick::default());

    deadline(&lab, "d3", long, Some(lab_now() + DAY - MINUTE)).await;
    changed(&lab, long, 3 * DAY).await;
    assert_eq!(pass(&sup).await.admitted, 1);
    lab.finish().await;
}

#[tokio::test]
async fn a_moved_deadline_starts_at_the_new_time_only() {
    let mut lab = Lab::new().await;
    let sup = supervisor(&lab).await;
    let task = lab.task("report").await;
    let first = lab_now() + 10 * MINUTE;
    deadline(&lab, "d1", task, Some(first)).await;
    deadline(&lab, "d2", task, Some(first + 5 * DAY)).await;
    changed(&lab, task, 2 * DAY).await;
    assert_eq!(pass(&sup).await, LedgerSystemTick::default());
    deadline(&lab, "d3", task, Some(first + MINUTE)).await;
    changed(&lab, task, DAY / 2).await;
    assert_eq!(pass(&sup).await.admitted, 1);

    // One that is held back ends with the deadline it was for.
    deadline(&lab, "d4", task, Some(first + 2 * MINUTE)).await;
    changed(&lab, task, DAY / 2).await;
    limits(&lab, 1).await;
    assert_eq!(pass(&sup).await.deferred, 1);
    lab.next_turn("start").await;
    assert_eq!(
        lab.detail(task).await.task.waiting_for.as_deref(),
        Some("Deadline near, not started yet")
    );
    assert_eq!(lab.count("SELECT count(*) FROM ledger_requests").await, 0);
    deadline(&lab, "d5", task, None).await;
    sqlx::query("UPDATE ledger_system_continuations SET retry_ms=NULL WHERE state='scheduled'")
        .execute(&lab.store().pool)
        .await
        .unwrap();
    assert_eq!(pass(&sup).await.closed, 1);
    lab.finish().await;
}

async fn limits(lab: &Lab, max_hops: i64) {
    sqlx::query("INSERT INTO ledger_system_limits(owner_id,conversation_id,per_hour,per_day,max_hops,updated_ms) VALUES(?,?,6,24,?,1)")
        .bind(lab.case.owner().to_string())
        .bind(lab.c.to_string())
        .bind(max_hops)
        .execute(&lab.store().pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn no_start_for_a_closed_paused_waiting_overdue_or_stopped_task() {
    let lab = Lab::new().await;
    let sup = supervisor(&lab).await;
    let mut tasks = Vec::new();
    for key in ["closed", "paused", "asked", "overdue"] {
        let task = lab.task(key).await;
        deadline(&lab, key, task, Some(lab_now() + 10 * MINUTE)).await;
        tasks.push(task);
    }
    lab.agent("done", complete(tasks[0])).await.unwrap();
    lab.owner("pause", control(tasks[1], TaskControlOp::Pause, None))
        .await
        .unwrap();
    lab.open("ask", ask("address", Some(tasks[2]))).await;
    sqlx::query("UPDATE ledger_tasks SET deadline_ms=? WHERE id=?")
        .bind(lab_now() - MINUTE)
        .bind(tasks[3].to_string())
        .execute(&lab.store().pool)
        .await
        .unwrap();
    for task in tasks {
        changed(&lab, task, DAY).await;
    }
    assert_eq!(pass(&sup).await, LedgerSystemTick::default());

    let stopped = lab.task("stopped").await;
    deadline(&lab, "d", stopped, Some(lab_now() + 10 * MINUTE)).await;
    lab.case.owner_stop(&lab.c).await;
    changed(&lab, stopped, DAY).await;
    let tick = pass(&sup).await;
    assert_eq!((tick.admitted, tick.closed), (0, 1));
    assert_eq!(pass(&sup).await, LedgerSystemTick::default());
    lab.finish().await;
}

#[tokio::test]
async fn a_dependency_met_near_the_deadline_takes_over_a_held_start() {
    let lab = Lab::new().await;
    let sup = supervisor(&lab).await;
    let task = lab.task("report").await;
    lab.agent("r", record(task, "reply", None)).await.unwrap();
    deadline(&lab, "d", task, Some(lab_now() + 10 * MINUTE)).await;
    changed(&lab, task, DAY).await;
    lab.owner("pause", control(task, TaskControlOp::Pause, None))
        .await
        .unwrap();
    lab.owner("resume", control(task, TaskControlOp::Resume, None))
        .await
        .unwrap();
    changed(&lab, task, DAY).await;
    sqlx::query("INSERT INTO conversation_timer_pauses(owner_id,conversation_id,pause_until_ms,updated_ms) VALUES(?,?,?,1)")
        .bind(lab.case.owner().to_string())
        .bind(lab.c.to_string())
        .bind(lab_now() + DAY)
        .execute(&lab.store().pool)
        .await
        .unwrap();
    assert_eq!(pass(&sup).await.deferred, 1);
    let met = lab.agent("s", satisfy(task, "reply")).await.unwrap();
    assert!(met.system_continuation.is_some());
    let open = "SELECT count(*) FROM ledger_system_continuations WHERE state='scheduled'";
    assert_eq!(lab.count(open).await, 1);
    lab.finish().await;
}
