//! The owner starts a broken turn again: once, and never one that something else took on.
use super::super::ledger_fixture::{Cut, LedgerCase};
use super::*;
use orkestr_v2_contracts::InputAuthor;

const LIMIT: &str = "execution-window-work-deadline";
const SHUTDOWN: &str = "isolated-runtime-shutdown";

/// The first moment at which every broken turn shows, one cut at the work deadline included.
fn soon() -> i64 {
    crate::conversation_resources::now_ms() + HOST_JOB_MS + 1_000
}

/// Run, cause and whether it can start, of each broken turn at `now`.
async fn shown(case: &LedgerCase, now: i64) -> Vec<(Uuid, BrokenCause, bool)> {
    let mut db = case.store().pool.acquire().await.unwrap();
    let owner = case.owner().to_string();
    let turns = broken_turns(&mut db, &owner, now, None).await.unwrap();
    (turns.into_iter())
        .map(|turn| (turn.run_id.0, turn.cause, turn.can_start))
        .collect()
}

async fn start(case: &LedgerCase, c: &ConversationId, run: Uuid) -> bool {
    case.store()
        .start_turn_again_for_browser(case.browser(), c, &RunId(run), soon())
        .await
        .unwrap()
}

/// A running turn of a due timer occurrence, and its run.
async fn timer_turn(case: &LedgerCase) -> (ConversationId, Uuid) {
    let c = case.conversation("Broken").await;
    case.timer_input(&c, "daily").await;
    case.start_turn(&c, "turn-1").await;
    let run = case.running_run(&c).await.0;
    (c, run)
}

async fn execute(case: &LedgerCase, sql: &str, values: &[String]) {
    let mut db = case.store().pool.acquire().await.unwrap();
    for sql in ["PRAGMA foreign_keys=OFF", sql, "PRAGMA foreign_keys=ON"] {
        let mut query = sqlx::query(sql);
        for value in values.iter().filter(|_| !sql.starts_with("PRAGMA")) {
            query = query.bind(value);
        }
        query.execute(&mut *db).await.unwrap();
    }
}

#[tokio::test]
async fn a_broken_timer_turn_starts_again_once_with_the_order_to_check_first() {
    let case = LedgerCase::new().await;
    let (c, run) = timer_turn(&case).await;
    assert!(!start(&case, &c, run).await, "still running");
    case.stop_turn(&c, SHUTDOWN, Cut::Platform).await;
    let now = crate::conversation_resources::now_ms();
    assert!(shown(&case, now).await.is_empty(), "early");
    assert_eq!(shown(&case, now + SETTLE_MS + 1_000).await.len(), 1);
    assert!(shown(&case, soon() + SHOWN_MS).await.is_empty(), "old");
    let row = (run, BrokenCause::Interrupted, true);
    assert_eq!(shown(&case, soon()).await, [row]);
    let other = case.conversation("Other").await;
    assert!(!start(&case, &other, run).await, "another chat");
    let service = (case.store())
        .start_turn_again_for_browser(case.adapter(), &c, &RunId(run), soon())
        .await;
    assert!(matches!(service, Err(RuntimeStoreError::Unauthorized)));
    assert!(start(&case, &c, run).await);
    assert!(!start(&case, &c, run).await, "twice");
    assert!(shown(&case, soon()).await.is_empty());
    let text = case.start_turn_text(&c, "turn-2").await;
    assert!(text.contains("Check at the receiver"), "{text}");
    // The turn that goes on can break as well: that is a turn of its own.
    let second = case.running_run(&c).await.0;
    case.stop_turn(&c, LIMIT, Cut::Platform).await;
    let row = (second, BrokenCause::TimeLimit, true);
    assert_eq!(shown(&case, soon()).await, [row]);
    let host_job = soon() - SETTLE_MS;
    assert!(shown(&case, host_job).await.is_empty(), "the host job's");
    assert!(start(&case, &c, second).await);
    let text = case.start_turn_text(&c, "turn-3").await;
    assert_eq!(text.matches("Check at the receiver").count(), 1, "one note");
    case.finish().await;
}

/// The stopped turn `run` becomes one whose process went away.
async fn lose_process(case: &LedgerCase, run: Uuid) {
    let delete = "DROP TRIGGER IF EXISTS production_cancellations_no_delete";
    execute(case, delete, &[]).await;
    let id = [run.to_string()];
    execute(
        case,
        "DELETE FROM production_cancellations WHERE run_id=?",
        &id,
    )
    .await;
    assert!(shown(case, soon()).await.is_empty());
    let now = crate::conversation_resources::now_ms().to_string();
    execute(
        case,
        "INSERT INTO production_run_lapses SELECT r.id,'w',r.owner_id,r.conversation_id,'server','lease_expired_process_gone',
          'running',r.event_id,r.lease_generation,r.dispatch_fence,1,r.binding_generation,CAST(?2 AS INTEGER)
         FROM production_runs r WHERE r.id=?1",
        &[run.to_string(), now],
    )
    .await;
}

#[tokio::test]
async fn a_lost_process_says_so_and_a_refusal_is_not_offered() {
    let case = LedgerCase::new().await;
    let (c, run) = timer_turn(&case).await;
    case.stop_turn(&c, SHUTDOWN, Cut::Platform).await;
    lose_process(&case, run).await;
    assert_eq!(shown(&case, soon()).await[0].1, BrokenCause::Interrupted);
    let class =
        "INSERT OR REPLACE INTO production_failure_classes(event_id,run_id,class) VALUES('e',?,?)";
    execute(&case, class, &[run.to_string(), "unknown".into()]).await;
    assert_eq!(shown(&case, soon()).await[0].1, BrokenCause::Interrupted);
    execute(&case, class, &[run.to_string(), "policy".into()]).await;
    assert!(shown(&case, soon()).await.is_empty(), "a refusal");
    case.finish().await;
}

#[tokio::test]
async fn a_turn_that_never_got_its_request_starts_again_by_itself_once() {
    let case = LedgerCase::new().await;
    let c = case.conversation("Unread").await;
    let key = "automatic-host-result-synthetic";
    case.message(&c, key, "The result", None, true).await;
    case.start_turn(&c, "turn-1").await;
    let run = case.running_run(&c).await.0;
    case.stop_turn(&c, SHUTDOWN, Cut::Platform).await;
    lose_process(&case, run).await;
    let again = async |run: Uuid| {
        (case.store())
            .start_unread_turn_again(case.browser(), &c, &RunId(run))
            .await
            .unwrap()
    };
    let note = |run: Uuid| case.store().changes().note_unread(&RunId(run));
    assert!(!again(run).await, "nobody proved it");
    note(run);
    assert!(!again(run).await, "it had begun");
    let began = "DELETE FROM production_observations WHERE run_id=?";
    execute(&case, began, &[run.to_string()]).await;
    assert!(!again(run).await, "the proof counts once");
    note(run);
    assert!(again(run).await);
    note(run);
    assert!(!again(run).await, "twice");
    let text = case.start_turn_text(&c, "turn-2").await;
    assert!(text.contains("before you got the request"), "{text}");
    assert!(text.ends_with("The result"), "{text}");
    // The same again: now only the owner starts it.
    let second = case.running_run(&c).await.0;
    case.stop_turn(&c, SHUTDOWN, Cut::Platform).await;
    lose_process(&case, second).await;
    execute(&case, began, &[second.to_string()]).await;
    note(second);
    assert!(!again(second).await);
    assert_eq!(
        shown(&case, soon()).await,
        [(second, BrokenCause::Interrupted, true)]
    );
    case.finish().await;
}

#[tokio::test]
async fn a_turn_that_was_stopped_or_followed_is_not_offered() {
    let case = LedgerCase::new().await;
    let (c, run) = timer_turn(&case).await;
    case.owner_stop(&c).await;
    assert!(shown(&case, soon()).await.is_empty(), "the owner's Stop");
    assert!(!start(&case, &c, run).await);
    case.finish().await;

    let case = LedgerCase::new().await;
    let (c, run) = timer_turn(&case).await;
    case.stop_turn(&c, SHUTDOWN, Cut::Platform).await;
    let author = Some(InputAuthor::Owner);
    case.message(&c, "later", "Next", author, true).await;
    assert_eq!(shown(&case, soon()).await.len(), 1, "it only waits");
    case.start_turn(&c, "turn-2").await;
    assert!(shown(&case, soon()).await.is_empty(), "a newer turn ran");
    assert!(!start(&case, &c, run).await);
    case.finish().await;

    let case = LedgerCase::new().await;
    let (c, run) = timer_turn(&case).await;
    case.stop_turn(&c, SHUTDOWN, Cut::Platform).await;
    let off = "UPDATE dormant_timers SET state='disabled',next_due_ms=NULL";
    execute(&case, off, &[]).await;
    assert!(shown(&case, soon()).await.is_empty(), "its timer is off");
    assert!(!start(&case, &c, run).await);
    case.finish().await;
}

/// The owner's message ran before a timer occurrence that had arrived first.
/// The occurrence is the later turn, whatever the arrival order says.
#[tokio::test]
async fn a_broken_turn_that_a_newer_message_had_passed_is_offered() {
    let case = LedgerCase::new().await;
    let c = case.conversation("Broken").await;
    case.timer_input(&c, "daily").await;
    let author = Some(InputAuthor::Owner);
    let asked = case.message(&c, "asked", "First this", author, true).await;
    case.start_turn(&c, "turn-1").await;
    assert_eq!(case.running_run(&c).await.1, asked);
    case.finish_turn(&c, "turn-1").await;
    case.start_turn(&c, "turn-2").await;
    let run = case.running_run(&c).await.0;
    case.stop_turn(&c, SHUTDOWN, Cut::Platform).await;
    // A lost process leaves no Stop boundary.
    execute(&case, "DELETE FROM production_held_inputs", &[]).await;
    execute(&case, "DELETE FROM production_stop_boundaries", &[]).await;
    let status = (case.store())
        .execution_status(case.owner(), &c)
        .await
        .unwrap();
    assert_eq!(status.unwrap().run_id, Some(RunId(run)), "the last turn");
    let row = (run, BrokenCause::Interrupted, true);
    assert_eq!(shown(&case, soon()).await, [row]);
    assert!(start(&case, &c, run).await);
    case.finish().await;
}

#[tokio::test]
async fn a_paused_timer_chat_or_task_keeps_its_line_without_a_button() {
    let case = LedgerCase::new().await;
    let (c, run) = timer_turn(&case).await;
    case.stop_turn(&c, SHUTDOWN, Cut::Platform).await;
    for (on, off) in [
        ("INSERT INTO timer_policies(owner_id,namespace,revision,silent_mode,pause_until_ms,skip_dates_json,updated_ms)
          SELECT owner_id,namespace,1,'off',9e15,'[]',1 FROM dormant_timers", "DELETE FROM timer_policies"),
        ("INSERT INTO conversation_timer_pauses SELECT owner_id,conversation_id,9e15,1 FROM dormant_timers",
         "DELETE FROM conversation_timer_pauses"),
        ("INSERT INTO ledger_tasks(id,owner_id,conversation_id,number,task_key,title,outcome,acceptance,lifecycle,control,
           paused_by,priority,revision,created_by,created_ms,updated_ms)
          SELECT namespace,owner_id,conversation_id,1,'t','t','t','t','active','paused','owner',0,1,'owner',1,1 FROM dormant_timers;
          INSERT INTO ledger_continuations(id,owner_id,conversation_id,task_id,purpose,dedupe_key,state,message_id,created_ms,updated_ms)
          SELECT t.namespace,i.owner_id,t.conversation_id,t.namespace,'continue_task_step','c','started',i.message_id,1,1
          FROM dormant_timer_inputs i JOIN dormant_timers t ON t.namespace=i.namespace",
         "UPDATE ledger_tasks SET control='enabled',paused_by=NULL"),
    ] {
        execute(&case, on, &[]).await;
        let row = (run, BrokenCause::Interrupted, false);
        assert_eq!(shown(&case, soon()).await, [row], "{on}");
        assert!(!start(&case, &c, run).await);
        execute(&case, off, &[]).await;
    }
    assert!(start(&case, &c, run).await, "resumed");
    case.finish().await;
}

#[tokio::test]
async fn the_time_limit_counts_for_every_turn_and_other_breaks_for_automatic_ones() {
    for (key, cut, expected) in [
        ("web-1".to_owned(), SHUTDOWN, None),
        ("web-1".to_owned(), LIMIT, Some(true)),
        (
            "web-1".to_owned(),
            "execution-run-budget-expired",
            Some(true),
        ),
        (
            "web-1".to_owned(),
            "execution-idle-budget-expired",
            Some(true),
        ),
        // The WhatsApp recovery decides about its own messages.
        (format!("{READMIT_REQUEST_PREFIX}one"), LIMIT, Some(false)),
    ] {
        let case = LedgerCase::new().await;
        let c = case.conversation("Limit").await;
        let author = Some(InputAuthor::Owner);
        case.message(&c, &key, "Do it", author, true).await;
        case.start_turn(&c, "turn-1").await;
        let run = case.running_run(&c).await.0;
        case.stop_turn(&c, cut, Cut::Platform).await;
        let found = shown(&case, soon()).await;
        assert_eq!(found.first().map(|row| row.2), expected, "{key} {cut}");
        if expected == Some(true) {
            // The host job took it on already.
            let key = format!("deadline-continuation-{run}");
            case.message(&c, &key, "go on", None, true).await;
            assert!(shown(&case, soon()).await.is_empty());
        }
        assert!(!start(&case, &c, run).await);
        case.finish().await;
    }
}
