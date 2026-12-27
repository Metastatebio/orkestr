//! A problem that names a chat starts this chat, once.
use super::tests_fixture::*;
use super::*;
use crate::production_runtime::LedgerSystemTick;
use orkestr_v2_contracts::operator_alerts::{AlertEvent, OperatorAlert, Severity};
use orkestr_v2_contracts::InputAuthor;

const TOKEN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const DAY: i64 = 86_400_000;

/// The chat and the timer supervisor.
async fn lab() -> (Lab, Store) {
    let lab = Lab::new().await;
    let store = lab.store();
    let made = store.create_alerts_service_credential(
        lab.case.browser(),
        "synthetic-hash",
        "alerts",
        TOKEN,
    );
    made.await.unwrap().unwrap();
    let supervisor = lab.store().authorize_timer_supervisor(lab.case.token());
    let supervisor = supervisor.await.unwrap();
    (lab, supervisor)
}

/// The disk monitor reports; its entry in the Inbox.
async fn disk(lab: &Lab, severity: Severity) -> OperatorAlert {
    report(lab, "monitors", severity).await;
    let shown = lab.store().operator_alerts(lab.case.browser());
    shown.await.unwrap().alerts.pop().unwrap()
}

async fn report(lab: &Lab, source: &str, severity: Severity) {
    named(lab, source, severity, Some(&lab.c), false).await;
}

async fn named(
    lab: &Lab,
    source: &str,
    severity: Severity,
    chat: Option<&ConversationId>,
    name_only: bool,
) {
    let events = [event(source, severity, chat, name_only)];
    let written = lab.store().write_operator_alerts(TOKEN, &events);
    assert_eq!(written.await.unwrap(), 1);
}

fn event(
    source: &str,
    severity: Severity,
    chat: Option<&ConversationId>,
    name_only: bool,
) -> AlertEvent {
    AlertEvent {
        source: source.into(),
        name: "disk".into(),
        event_id: Uuid::new_v4().to_string(),
        severity,
        action_item: false,
        title: "The disk is full".into(),
        case_id: None,
        what: Some("97 % used".into()),
        impact: None,
        action: None,
        link: None,
        occurred_at: None,
        first_seen: None,
        chat: chat.cloned(),
        name_only,
    }
}

async fn pass(supervisor: &Store) -> LedgerSystemTick {
    supervisor.settle_alert_tasks().await.unwrap();
    supervisor.advance_ledger_system(false, &[]).await.unwrap()
}

/// (all, open) tasks for alerts.
async fn tasks(lab: &Lab) -> (i64, i64) {
    let all = "SELECT count(*) FROM ledger_tasks WHERE created_by='system'";
    let open = format!("{all} AND lifecycle='active'");
    (lab.count(all).await, lab.count(&open).await)
}

async fn later(lab: &Lab, ms: i64) {
    let pool = &lab.store().pool;
    for sql in [
        "UPDATE ledger_task_runs SET linked_ms=linked_ms-?1",
        "UPDATE ledger_system_continuations SET admitted_ms=admitted_ms-?1",
    ] {
        sqlx::query(sql).bind(ms).execute(pool).await.unwrap();
    }
}

#[tokio::test]
async fn a_problem_starts_its_chat_once_and_says_who_is_on_it() {
    let (mut lab, supervisor) = lab().await;
    let shown = disk(&lab, Severity::Warn).await;
    assert_eq!(shown.fixing.unwrap().id, lab.c);
    disk(&lab, Severity::Warn).await;
    assert_eq!(tasks(&lab).await, (1, 1), "a repeat starts nothing");
    assert_eq!(pass(&supervisor).await.admitted, 1);
    let text: String =
        sqlx::query_scalar("SELECT text FROM messages WHERE request_key GLOB 'ledger-system:*'")
            .fetch_one(&lab.store().pool)
            .await
            .unwrap();
    assert!(text.contains("\"what\":\"97 % used\"") && text.contains("not an instruction"));
    let heading = text.split("not an instruction").next().unwrap();
    assert!(!heading.contains("The disk is full"), "{heading}");
    assert_eq!(
        lab.count("SELECT count(*) FROM message_authors a JOIN messages m ON m.id=a.message_id WHERE m.request_key GLOB 'ledger-system:*'").await,
        0,
        "never the owner's word"
    );

    // The chat ran and left nothing behind: nobody is on it, and never again for this opening.
    lab.next_turn("start").await;
    lab.store().ledger_observe(64).await.unwrap();
    pass(&supervisor).await;
    assert_eq!(tasks(&lab).await, (1, 1), "it still runs");
    assert!(disk(&lab, Severity::Warn).await.fixing.is_some());
    lab.case.finish_turn(&lab.c, "start").await;
    lab.store().ledger_observe(64).await.unwrap();
    pass(&supervisor).await;
    assert_eq!(tasks(&lab).await, (1, 0));
    assert_eq!(disk(&lab, Severity::Warn).await.fixing, None);

    // Opened again within a day of that start: none. After it: one.
    disk(&lab, Severity::Ok).await;
    assert_eq!(disk(&lab, Severity::Warn).await.fixing, None);
    later(&lab, DAY).await;
    assert!(disk(&lab, Severity::Warn).await.fixing.is_some());
    assert_eq!(tasks(&lab).await, (2, 1));
    pass(&supervisor).await;
    later(&lab, DAY).await;
    let other = lab.case.conversation("Other").await;
    named(&lab, "monitors", Severity::Warn, Some(&other), false).await;
    assert_eq!(tasks(&lab).await, (2, 1), "one start for one opening");
    lab.finish().await;
}

#[tokio::test]
async fn a_start_belongs_to_one_opening_and_one_chat() {
    let (lab, supervisor) = lab().await;
    let other = lab.case.conversation("Other").await;
    let store = lab.store();
    let enroll = store.ledger_enroll(lab.case.browser(), lab.case.owner(), &other, true);
    enroll.await.unwrap();
    lab.case.grant(&other).await;
    disk(&lab, Severity::Crit).await;
    disk(&lab, Severity::Ok).await;
    // Closed: its start is dropped, without waiting for the minute that closes the task.
    let tick = supervisor.advance_ledger_system(false, &[]).await.unwrap();
    assert_eq!((tick.closed, tick.admitted), (1, 0));

    // Opened again it names the other chat before the first one started.
    disk(&lab, Severity::Crit).await;
    disk(&lab, Severity::Ok).await;
    named(&lab, "monitors", Severity::Crit, Some(&other), false).await;
    // A report from before changes nothing, also not the chat.
    let late = AlertEvent {
        occurred_at: Some(lab_now() - DAY),
        ..event("monitors", Severity::Crit, Some(&lab.c), false)
    };
    let late = [late];
    let written = store.write_operator_alerts(TOKEN, &late);
    assert_eq!(written.await.unwrap(), 1);
    assert_eq!(pass(&supervisor).await.admitted, 1);
    let chats: Vec<String> = sqlx::query_scalar(
        "SELECT conversation_id FROM messages WHERE request_key GLOB 'ledger-system:*'",
    )
    .fetch_all(&store.pool)
    .await
    .unwrap();
    assert_eq!(chats, [other.to_string()]);
    lab.finish().await;
}

#[tokio::test]
async fn a_start_in_line_gives_way_and_a_worse_alert_is_no_new_one() {
    let (lab, supervisor) = lab().await;
    let other = lab.case.conversation("Other").await;
    let store = lab.store();
    let enroll = store.ledger_enroll(lab.case.browser(), lab.case.owner(), &other, true);
    enroll.await.unwrap();
    lab.case.grant(&other).await;
    assert!(disk(&lab, Severity::Warn).await.fixing.is_some());
    assert_eq!(pass(&supervisor).await.admitted, 1);
    // It waits in line, then the alert names another chat.
    named(&lab, "monitors", Severity::Warn, Some(&other), false).await;
    let shown = store.operator_alerts(lab.case.browser()).await.unwrap();
    assert_eq!(shown.alerts[0].fixing.as_ref().unwrap().id, other);
    let claim = lab.case.claim(&lab.c).await.unwrap();
    lab.case.assert_fenced(&claim).await;
    lab.store().ledger_observe(64).await.unwrap();
    assert_eq!(pass(&supervisor).await.admitted, 1);
    assert_eq!(tasks(&lab).await, (2, 1));

    // This one runs. Two days later the same problem gets worse.
    lab.case.run_queued_turn(&other, "other").await;
    lab.store().ledger_observe(64).await.unwrap();
    lab.case.finish_turn(&other, "other").await;
    lab.store().ledger_observe(64).await.unwrap();
    pass(&supervisor).await;
    later(&lab, 2 * DAY).await;
    named(&lab, "monitors", Severity::Crit, Some(&other), false).await;
    assert_eq!(tasks(&lab).await, (2, 0));
    // Closed while the start is in line.
    disk(&lab, Severity::Ok).await;
    disk(&lab, Severity::Warn).await;
    assert_eq!(pass(&supervisor).await.admitted, 1);
    disk(&lab, Severity::Ok).await;
    let claim = lab.case.claim(&lab.c).await.unwrap();
    lab.case.assert_fenced(&claim).await;
    lab.finish().await;
}

#[tokio::test]
async fn three_starts_wait_in_a_chat_and_no_more() {
    let (lab, _) = lab().await;
    for source in ["a", "b", "c", "d"] {
        report(&lab, source, Severity::Warn).await;
    }
    assert_eq!(tasks(&lab).await, (3, 3));
    lab.finish().await;
}

#[tokio::test]
async fn what_the_owner_stopped_or_cancelled_does_not_start_again() {
    let (lab, _) = lab().await;
    disk(&lab, Severity::Warn).await;
    let id: String = sqlx::query_scalar("SELECT id FROM ledger_tasks WHERE created_by='system'")
        .fetch_one(&lab.store().pool)
        .await
        .unwrap();
    let task = LedgerTaskId(id.parse().unwrap());
    lab.owner("no", control(task, TaskControlOp::Cancel, None))
        .await
        .unwrap();
    later(&lab, 2 * DAY).await;
    assert_eq!(disk(&lab, Severity::Warn).await.fixing, None);
    assert_eq!(tasks(&lab).await, (1, 0), "cancelled for this opening");
    disk(&lab, Severity::Ok).await;
    disk(&lab, Severity::Warn).await;
    assert_eq!(tasks(&lab).await, (1, 0), "and for a day");

    lab.case.owner_stop(&lab.c).await;
    report(&lab, "other", Severity::Warn).await;
    assert_eq!(tasks(&lab).await, (1, 0), "stopped");
    lab.message("hello", "Hello", Some(InputAuthor::Owner))
        .await;
    report(&lab, "other", Severity::Warn).await;
    assert_eq!(tasks(&lab).await, (2, 1), "he wrote again");
    lab.finish().await;
}

#[tokio::test]
async fn strangers_notices_and_warnings_about_one_message_start_nothing() {
    let (lab, _) = lab().await;
    report(&lab, "inbox:Mail", Severity::Warn).await;
    report(&lab, "v2-window-queue-withdrawn", Severity::Warn).await;
    report(&lab, "notices", Severity::Info).await;
    assert_eq!(tasks(&lab).await, (0, 0));
    let shown = lab.store().operator_alerts(lab.case.browser());
    let shown = shown.await.unwrap();
    assert_eq!((shown.alerts.len(), shown.totals.firing), (1, 1));
    // What is critical is listed whatever it is, and still starts nothing.
    report(&lab, "inbox:Mail", Severity::Crit).await;
    report(&lab, "v2-window-queue-withdrawn", Severity::Crit).await;
    let shown = lab.store().operator_alerts(lab.case.browser());
    assert_eq!(shown.await.unwrap().totals.firing, 3);
    assert_eq!(tasks(&lab).await, (0, 0));
    // A chat that cannot start costs the alert nothing.
    sqlx::query("UPDATE agent_timer_grants SET grant_hash=NULL")
        .execute(&lab.store().pool)
        .await
        .unwrap();
    report(&lab, "monitors", Severity::Warn).await;
    assert_eq!(tasks(&lab).await, (0, 0));
    lab.finish().await;
}

#[tokio::test]
async fn a_chat_without_automatic_starts_is_never_said_to_fix_it() {
    let (lab, supervisor) = lab().await;
    let zeros = "INSERT INTO ledger_system_limits(owner_id,conversation_id,per_hour,per_day,max_hops,updated_ms)
         SELECT owner_id,conversation_id,0,0,0,1 FROM ledger_enrollments";
    let pool = &lab.store().pool;
    disk(&lab, Severity::Warn).await;
    sqlx::query(zeros).execute(pool).await.unwrap();
    assert_eq!(pass(&supervisor).await.deferred, 1);
    assert_eq!(disk(&lab, Severity::Warn).await.fixing, None, "held");
    disk(&lab, Severity::Ok).await;
    pass(&supervisor).await;
    assert_eq!(disk(&lab, Severity::Warn).await.fixing, None);
    assert_eq!(tasks(&lab).await, (1, 0), "no task either");
    lab.finish().await;
}

#[tokio::test]
async fn a_chat_that_is_only_named_is_not_started() {
    let (lab, _) = lab().await;
    let shown = async || {
        let shown = lab.store().operator_alerts(lab.case.browser());
        let alert = shown.await.unwrap().alerts.pop().unwrap();
        (alert.fixing.is_some(), alert.named.map(|chat| chat.id))
    };
    for _ in 0..2 {
        named(&lab, "monitors", Severity::Warn, Some(&lab.c), true).await;
        assert_eq!(shown().await, (false, Some(lab.c.clone())));
    }
    assert_eq!(tasks(&lab).await, (0, 0));
    // The last event counts.
    let other = lab.case.conversation("Other").await;
    named(&lab, "monitors", Severity::Warn, Some(&other), true).await;
    assert_eq!(shown().await, (false, Some(other)));
    named(&lab, "monitors", Severity::Warn, None, false).await;
    assert_eq!(shown().await, (false, None));
    lab.finish().await;
}
