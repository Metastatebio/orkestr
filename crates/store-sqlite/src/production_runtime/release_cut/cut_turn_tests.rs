//! Core continues a turn a release cut: each once, nothing the owner stopped.
use super::super::ledger_fixture::{Cut, LedgerCase};
use super::*;
use crate::source_context::ReleasedContinuation;
use orkestr_v2_application::{runtime::RuntimeStore, IntakeStore};
use orkestr_v2_contracts::{
    AgentTimerControl, AgentTimerOperation, InputAuthor, MessageRequest, RunId,
};
use std::time::Duration;

fn release_key(run: Uuid) -> String {
    format!("release-0123456789ab-{run}")
}

fn grant(run: Uuid) -> ReleasedContinuation {
    ReleasedContinuation {
        source_run_id: RunId(run),
        provider_generation: 0,
    }
}

async fn candidates(case: &LedgerCase) -> Vec<String> {
    case.store()
        .cut_turn_candidates(None, i64::MAX, 50)
        .await
        .unwrap()
        .into_iter()
        .map(|cut| cut.run_id)
        .collect()
}

async fn go(case: &LedgerCase, run: Uuid) -> CutTurn {
    case.store().continue_cut_turn(&grant(run)).await.unwrap()
}

/// Whether nothing is left to continue, whatever its record says.
async fn over(case: &LedgerCase, run: Uuid) -> bool {
    case.store().cut_turn_over(&RunId(run)).await.unwrap()
}

/// A running turn of a due timer occurrence: its message and run.
async fn timer_turn(case: &LedgerCase) -> (ConversationId, Uuid, Uuid) {
    let c = case.conversation("Cut").await;
    let timer = case.timer_input(&c, "daily").await;
    case.start_turn(&c, "turn-1").await;
    let (run, message) = case.running_run(&c).await;
    assert_eq!(message, timer);
    (c, timer, run)
}

async fn state(
    case: &LedgerCase,
    c: &ConversationId,
    message: Uuid,
) -> crate::whatsapp_egress::AnswerState {
    let (owner, c) = (case.owner().to_string(), c.to_string());
    case.store()
        .whatsapp_answer_state(&owner, &c, &message.to_string())
        .await
        .unwrap()
}

/// The input message each run event names, by run.
async fn sources(case: &LedgerCase, c: &ConversationId, run: Uuid) -> Vec<Uuid> {
    let events = case.store().events(case.owner(), c, 0, 100).await.unwrap();
    let mut found: Vec<Uuid> = events
        .iter()
        .map(|event| serde_json::to_value(event).unwrap())
        .filter(|event| event["payload_ref_or_safe_payload"]["run_id"] == run.to_string())
        .filter_map(|event| event["source_message_id"].as_str()?.parse().ok())
        .collect();
    found.dedup();
    found
}

#[tokio::test]
async fn a_cut_timer_turn_continues_once_and_every_view_reports_it_as_the_timers() {
    let mut case = LedgerCase::new().await;
    let (c, timer, run) = timer_turn(&case).await;
    assert!(candidates(&case).await.is_empty(), "still running");
    case.stop_turn(&c, &release_key(run), Cut::Guarded).await;
    assert_eq!(candidates(&case).await, [run.to_string()]);
    assert!(state(&case, &c, timer).await.cut, "its answer is awaited");
    let CutTurn::Continued(message) = go(&case, run).await else {
        panic!("not continued");
    };
    let waiting = state(&case, &c, timer).await;
    assert!(waiting.waiting && !waiting.cut);
    // A second attempt, also after a restart, finds nothing to do.
    assert_eq!(go(&case, run).await, CutTurn::Over);
    case.restart().await;
    assert_eq!(go(&case, run).await, CutTurn::Over);
    // It runs next, under the timer's message; cut again, it still is.
    let text = case.start_turn_text(&c, "turn-2").await;
    assert!(text.contains("not from the owner"), "{text}");
    let (second, input) = case.running_run(&c).await;
    assert_eq!(input, message.0);
    let live = state(&case, &c, timer).await;
    assert!(live.live && live.runs.contains(&second.to_string()) && live.runs.len() == 2);
    case.stop_turn(&c, &release_key(second), Cut::Guarded).await;
    assert_eq!(sources(&case, &c, second).await, [timer]);
    assert!(state(&case, &c, timer).await.cut);
    assert!(matches!(go(&case, second).await, CutTurn::Continued(_)));
    case.start_turn(&c, "turn-3").await;
    assert_eq!(state(&case, &c, timer).await.runs.len(), 3);
    // The occurrence itself is listed once, without its continuations.
    let listed = case
        .store()
        .conversation_timer_inputs(case.token(), case.owner(), &c, 0, 10)
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
    case.finish().await;
}

#[tokio::test]
async fn an_agents_note_continues_even_behind_a_full_queue() {
    let case = LedgerCase::new().await;
    let c = case.conversation("Cut").await;
    case.running_turn(&c, "turn-1").await;
    let (run, _) = case.running_run(&c).await;
    case.stop_turn(&c, &release_key(run), Cut::Guarded).await;
    let mut db = case.store().pool.acquire().await.unwrap();
    sqlx::query("PRAGMA foreign_keys=OFF")
        .execute(&mut *db)
        .await
        .unwrap();
    sqlx::query("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<256)
      INSERT INTO execution_window_queue(owner_id,conversation_id,request_key,semantic_digest,message_id,event_id,input_request_key,state,queued_at_ms)
      SELECT ?1,'other','full-'||i,'','m'||i,'e'||i,'full','queued',1 FROM n")
        .bind(case.owner().to_string()).execute(&mut *db).await.unwrap();
    sqlx::query("PRAGMA foreign_keys=ON")
        .execute(&mut *db)
        .await
        .unwrap();
    drop(db);
    assert!(matches!(go(&case, run).await, CutTurn::Continued(_)));
    case.finish().await;
}

#[tokio::test]
async fn nothing_the_owner_stopped_is_continued() {
    let case = LedgerCase::new().await;
    // The owner's own Stop, an operator's and a deadline are no release cut.
    for (n, (key, cut)) in [
        (Uuid::new_v4().to_string(), Cut::Owner { hold: true }),
        ("lead-stop-synthetic".into(), Cut::Guarded),
        ("forced-release-synthetic".into(), Cut::Guarded),
        ("execution-window-work-deadline".into(), Cut::Platform),
    ]
    .into_iter()
    .enumerate()
    {
        let c = case.conversation(&format!("Cut{n}")).await;
        case.running_turn(&c, "turn-1").await;
        let (run, input) = case.running_run(&c).await;
        case.stop_turn(&c, &key, cut).await;
        assert_eq!(go(&case, run).await, CutTurn::Over, "{key}");
        assert!(!state(&case, &c, input).await.cut, "{key}");
    }
    assert!(candidates(&case).await.is_empty());
    // A timer the owner switched off after the cut.
    let (c, _, run) = timer_turn(&case).await;
    case.stop_turn(&c, &release_key(run), Cut::Guarded).await;
    sqlx::query("UPDATE dormant_timers SET state='disabled',next_due_ms=NULL")
        .execute(&case.store().pool)
        .await
        .unwrap();
    assert_eq!(go(&case, run).await, CutTurn::Over);
    case.finish().await;
}

#[tokio::test]
async fn a_whatsapp_message_is_left_to_the_whatsapp_recovery() {
    let case = LedgerCase::new().await;
    let c = case.conversation("Cut").await;
    let key = format!("{INGRESS_REQUEST_PREFIX}synthetic");
    case.message(&c, &key, "Says hello", None, true).await;
    case.start_turn(&c, "turn-1").await;
    let (run, _) = case.running_run(&c).await;
    case.stop_turn(&c, &release_key(run), Cut::Guarded).await;
    // Its chat waits for that continuation; Core admits none itself.
    assert_eq!(candidates(&case).await, [run.to_string()]);
    assert_eq!(go(&case, run).await, CutTurn::NotYet);
    case.finish().await;
}

#[tokio::test]
async fn a_newer_turn_or_another_provider_generation_ends_the_right_to_continue() {
    let case = LedgerCase::new().await;
    let c = case.conversation("Cut").await;
    case.running_turn(&c, "turn-1").await;
    let (run, input) = case.running_run(&c).await;
    case.stop_turn(&c, &release_key(run), Cut::Guarded).await;
    let other = ReleasedContinuation {
        provider_generation: 7,
        ..grant(run)
    };
    assert_eq!(
        case.store().continue_cut_turn(&other).await.unwrap(),
        CutTurn::Over
    );
    assert!(!over(&case, run).await);
    case.message(&c, "newer", "Says newer", None, true).await;
    case.start_turn(&c, "turn-2").await;
    assert!(!state(&case, &c, input).await.cut);
    assert_eq!(go(&case, run).await, CutTurn::Over);
    assert!(over(&case, run).await);
    case.finish().await;
}

/// Two releases on one day: a note's turn goes on after both.
#[tokio::test]
async fn a_note_whose_continuation_is_cut_as_well_continues_again() {
    let case = LedgerCase::new().await;
    let c = case.conversation("Cut").await;
    let note = case
        .message(&c, "note", "Says note", Some(InputAuthor::V1Agent), true)
        .await;
    for turn in ["turn-1", "turn-2", "turn-3"] {
        case.start_turn(&c, turn).await;
        let (run, _) = case.running_run(&c).await;
        case.stop_turn(&c, &release_key(run), Cut::Guarded).await;
        assert!(!over(&case, run).await);
        assert!(matches!(go(&case, run).await, CutTurn::Continued(_)));
        assert!(over(&case, run).await);
        assert_eq!(go(&case, run).await, CutTurn::Over);
    }
    assert_eq!(state(&case, &c, note).await.runs.len(), 3);
    case.finish().await;
}

/// Core admits the recovery's continuation of a WhatsApp turn after every cut.
#[tokio::test]
async fn a_whatsapp_turn_may_continue_after_every_release_that_cuts_it() {
    let case = LedgerCase::new().await;
    let c = case.conversation("Cut").await;
    let key = format!("{INGRESS_REQUEST_PREFIX}synthetic");
    let root = case.message(&c, &key, "Says hello", None, true).await;
    for turn in ["turn-1", "turn-2", "turn-3"] {
        case.start_turn(&c, turn).await;
        let (run, _) = case.running_run(&c).await;
        case.stop_turn(&c, &release_key(run), Cut::Guarded).await;
        assert_eq!(go(&case, run).await, CutTurn::NotYet);
        let request = MessageRequest {
            client_message_id: format!("{READMIT_REQUEST_PREFIX}{root}:{run}"),
            text: "Says hello, continued".into(),
            reply_to: None,
            expected_provider_generation: Some(0),
            continuation_source_run_id: Some(RunId(run)),
            author: None,
            owner_input_source: None,
            retry_of: None,
            local_origin: None,
            whatsapp_ledger_reply: None,
        };
        let admitted = case
            .store()
            .admit_message_request(case.token(), case.owner(), &c, request, Some(&grant(run)))
            .await
            .unwrap();
        assert!(!admitted.duplicate, "{turn}");
        assert_eq!(go(&case, run).await, CutTurn::Over);
    }
    case.finish().await;
}

/// A crash before the Stop was confirmed: admitted now, the continuation would
/// be fenced once the run ends, and its key would allow no other.
#[tokio::test]
async fn a_turn_whose_stop_is_not_confirmed_waits_until_it_has_ended() {
    let case = LedgerCase::new().await;
    let c = case.conversation("Cut").await;
    case.running_turn(&c, "turn-1").await;
    let (run, _) = case.running_run(&c).await;
    case.stop_turn(&c, &release_key(run), Cut::Guarded).await;
    let set = |state: &'static str, binding: &'static str, step: i64| {
        let pool = case.store().pool.clone();
        async move {
            sqlx::query("UPDATE production_runs SET state=? WHERE id=?")
                .bind(state)
                .bind(run.to_string())
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("UPDATE session_bindings SET state=?,generation=generation+? WHERE id=(SELECT session_id FROM production_runs WHERE id=?)")
                .bind(binding)
                .bind(step)
                .bind(run.to_string())
                .execute(&pool)
                .await
                .unwrap();
        }
    };
    set("cancel_requested", "busy", -1).await;
    assert_eq!(go(&case, run).await, CutTurn::NotYet);
    set("cancelled", "ready", 1).await;
    assert!(matches!(go(&case, run).await, CutTurn::Continued(_)));
    case.finish().await;
}

/// The owner turns the timer off, or off and on again, before or after the
/// continuation is queued.
#[tokio::test]
async fn a_continuation_of_a_timer_turned_off_never_starts() {
    for change in [
        "UPDATE dormant_timers SET state='disabled',next_due_ms=NULL",
        "UPDATE dormant_timer_claims SET cancelled=1",
    ] {
        for queued in [false, true] {
            let case = LedgerCase::new().await;
            let (c, _, run) = timer_turn(&case).await;
            case.stop_turn(&c, &release_key(run), Cut::Guarded).await;
            let mut message = None;
            if queued {
                let CutTurn::Continued(admitted) = go(&case, run).await else {
                    panic!("not continued");
                };
                message = Some(admitted);
            }
            sqlx::query(change)
                .execute(&case.store().pool)
                .await
                .unwrap();
            assert_eq!(go(&case, run).await, CutTurn::Over, "{change}");
            if let Some(message) = message {
                let mut tx = case.store().pool.begin().await.unwrap();
                let refused =
                    crate::source_continuation::validate(&mut tx, case.owner(), &c, &message).await;
                assert!(
                    matches!(refused, Err(StoreError::ProviderGenerationMismatch)),
                    "{change}"
                );
            }
            case.finish().await;
        }
    }
}

/// The owner turns the timer off when the continuation has been admitted as a
/// run: it is not dispatched, and one that runs already loses its lease.
#[tokio::test]
async fn a_timer_turned_off_stops_the_continuation_that_was_admitted_or_runs() {
    let off = "UPDATE dormant_timers SET state='disabled',next_due_ms=NULL,generation=generation+1";
    for running in [false, true] {
        let case = LedgerCase::new().await;
        let (c, _, run) = timer_turn(&case).await;
        case.stop_turn(&c, &release_key(run), Cut::Guarded).await;
        assert!(matches!(go(&case, run).await, CutTurn::Continued(_)));
        let handle = case.provider_supervisor();
        if running {
            let dispatch = case.dispatch_next(&c, "turn-2").await;
            let mut renewal = handle.authorize_running_renewal(&dispatch).await.unwrap();
            case.observe_turn_started(&c).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            handle.heartbeat_supervisor().await.unwrap();
            handle.renew_running(&mut renewal).await.unwrap();
            let pool = &case.store().pool;
            sqlx::query(off).execute(pool).await.unwrap();
            let refused = handle.renew_running(&mut renewal).await;
            assert!(matches!(refused, Err(RuntimeStoreError::Fenced)));
        } else {
            let deep = handle.ensure_role_bindings(case.owner(), &c).await;
            let deep = deep.unwrap().deep;
            let lease = Duration::from_secs(60);
            let claim = handle
                .claim_next(case.owner(), &c, &deep.session_id, lease)
                .await
                .unwrap()
                .unwrap();
            let admitted = handle
                .admit_run(&claim, &deep.session_id, deep.generation, "run-2")
                .await
                .unwrap();
            let pool = &case.store().pool;
            sqlx::query(off).execute(pool).await.unwrap();
            let refused = handle.claim_provider_dispatch(&admitted, "reserve-2").await;
            assert!(matches!(refused, Err(RuntimeStoreError::Fenced)));
        }
        case.finish().await;
    }
}

/// Every renewal asks whether a hold is the turn's own cancel: by keys, never
/// by reading the history of the chat.
#[tokio::test]
async fn the_check_of_a_running_turn_reads_no_history() {
    let case = LedgerCase::new().await;
    for sql in [
        OWN_CANCEL_SQL.clone(),
        format!(
            "SELECT 1 FROM (SELECT ?1 AS message_id) own WHERE {}",
            revoked_firing(&first_message("own"))
        ),
    ] {
        let plan: Vec<(i64, i64, i64, String)> =
            sqlx::query_as(&format!("EXPLAIN QUERY PLAN {sql}"))
                .bind("x")
                .fetch_all(&case.store().pool)
                .await
                .unwrap();
        let steps: Vec<String> = plan.into_iter().map(|(.., step)| step).collect();
        let receipt = steps.iter().find(|step| step.starts_with("SEARCH own "));
        let by_key = "(owner_id=? AND scope=? AND command_id=?)";
        assert!(
            receipt.is_some_and(|step| step.ends_with(by_key)),
            "{steps:?}"
        );
        assert!(!steps.iter().any(|step| step.starts_with("SCAN i")
            || step.starts_with("SCAN t")
            || step.starts_with("SCAN c")));
    }
    case.finish().await;
}

/// "Done, stop checking": a timer turn that cancelled its own timer still goes
/// on after a release cut it, and may cancel it only then as well.
#[tokio::test]
async fn a_turn_that_cancelled_its_own_timer_continues_after_a_cut() {
    for cancelled_first in [true, false] {
        let case = LedgerCase::new().await;
        let (c, _, run) = timer_turn(&case).await;
        let timer: String = sqlx::query_scalar("SELECT namespace FROM dormant_timer_inputs")
            .fetch_one(&case.store().pool)
            .await
            .unwrap();
        let grant = case
            .store()
            .issue_agent_timer_grant(case.token(), case.owner(), &c)
            .await
            .unwrap()
            .grant;
        let cancel = || async {
            let request = AgentTimerControl {
                request_key: "done".into(),
                operation: AgentTimerOperation::Cancel,
                until_ms: None,
            };
            case.store()
                .control_agent_timer(&grant, &c, timer.parse().unwrap(), &request)
                .await
                .unwrap()
        };
        if cancelled_first {
            assert!(cancel().await.changed);
        }
        case.stop_turn(&c, &release_key(run), Cut::Guarded).await;
        assert!(matches!(go(&case, run).await, CutTurn::Continued(_)));
        case.start_turn(&c, "turn-2").await;
        if !cancelled_first {
            assert!(cancel().await.changed);
            // The continuation itself is cut: it goes on once more.
            let (second, _) = case.running_run(&c).await;
            case.stop_turn(&c, &release_key(second), Cut::Guarded).await;
            assert!(matches!(go(&case, second).await, CutTurn::Continued(_)));
        }
        case.finish().await;
    }
}

/// An owner message sent during the update keeps its place behind it.
#[tokio::test]
async fn the_continuation_stands_before_everything_else_its_chat_waits_for() {
    let case = LedgerCase::new().await;
    let c = case.conversation("Cut").await;
    case.running_turn(&c, "turn-1").await;
    let (run, _) = case.running_run(&c).await;
    case.stop_turn(&c, &release_key(run), Cut::Guarded).await;
    let newer = case.message(&c, "newer", "Says more", None, true).await;
    let event: String =
        sqlx::query_scalar("SELECT event_id FROM reasoning_inbox WHERE message_id=?")
            .bind(newer.to_string())
            .fetch_one(&case.store().pool)
            .await
            .unwrap();
    let mut tx = case.store().begin_writer().await.unwrap();
    assert!(execution_window::requeue_unheld(&mut tx, &event)
        .await
        .unwrap());
    tx.commit().await.unwrap();
    let CutTurn::Continued(message) = go(&case, run).await else {
        panic!("not continued");
    };
    let queued: Vec<String> = sqlx::query_scalar("SELECT message_id FROM execution_window_queue WHERE conversation_id=? AND state='queued' ORDER BY position")
        .bind(c.to_string())
        .fetch_all(&case.store().pool)
        .await
        .unwrap();
    assert_eq!(queued, [message.to_string(), newer.to_string()]);
    case.finish().await;
}

/// The recovery's "no" frees the chat at once; so does its other way, to send
/// the message again as a new turn.
#[tokio::test]
async fn a_whatsapp_turn_the_recovery_decided_about_is_waited_for_no_longer() {
    for again in [false, true] {
        let case = LedgerCase::new().await;
        let c = case.conversation("Cut").await;
        let key = format!("{INGRESS_REQUEST_PREFIX}synthetic");
        let root = case.message(&c, &key, "Says hello", None, true).await;
        case.start_turn(&c, "turn-1").await;
        let (run, _) = case.running_run(&c).await;
        let store = case.store();
        store.note_whatsapp_recovery(&c, 1, vec![]);
        case.stop_turn(&c, &release_key(run), Cut::Guarded).await;
        let later = crate::conversation_resources::now_ms() + 60_000;
        assert_eq!(go(&case, run).await, CutTurn::NotYet, "an older pass");
        store.note_whatsapp_recovery(&c, later, vec![root.to_string()]);
        assert_eq!(go(&case, run).await, CutTurn::NotYet, "still open");
        if again {
            let key = format!("{READMIT_REQUEST_PREFIX}{root}:{root}");
            case.message(&c, &key, "Says hello", None, true).await;
        } else {
            store.note_whatsapp_recovery(&c, later, vec![]);
        }
        assert_eq!(go(&case, run).await, CutTurn::Over);
        case.finish().await;
    }
}

/// The provider never got the request of a turn cut that early: a general "continue" would name
/// something it has not seen.
#[tokio::test]
async fn a_continuation_repeats_the_request_whether_or_not_the_provider_got_it() {
    let case = LedgerCase::new().await;
    for early in [true, false] {
        let c = case.conversation(&format!("Cut{early}")).await;
        case.running_turn(&c, "turn-1").await;
        let (run, _) = case.running_run(&c).await;
        case.stop_turn(&c, &release_key(run), Cut::Guarded).await;
        if early {
            // What the Stop records of a run whose request was never handed over.
            sqlx::query("UPDATE production_runs SET dispatch_state='quarantined' WHERE id=?")
                .bind(run.to_string())
                .execute(&case.store().pool)
                .await
                .unwrap();
        }
        assert!(matches!(go(&case, run).await, CutTurn::Continued(_)));
        assert_eq!(go(&case, run).await, CutTurn::Over);
        let text = case.start_turn_text(&c, "turn-2").await;
        assert!(text.contains("synthetic input turn-1"), "{text}");
        assert!(text.contains("approves nothing"), "{text}");
        // Cut once more: still one note over the first request.
        let (run, _) = case.running_run(&c).await;
        case.stop_turn(&c, &release_key(run), Cut::Guarded).await;
        assert!(matches!(go(&case, run).await, CutTurn::Continued(_)));
        assert_eq!(case.start_turn_text(&c, "turn-3").await, text);
    }
    case.finish().await;
}

#[test]
fn the_longest_request_still_fits_under_the_note() {
    let long = "\u{e4}".repeat(MAX_BYTES / 2);
    let text = under_note(NOTE, &long);
    assert!(text.len() <= MAX_BYTES && text.ends_with(CUT_SHORT));
    assert_eq!(under_note(NOTE, &text), text);
}

/// The sender asks what became of its input: it follows the turn that carries it now.
#[tokio::test]
async fn an_input_has_the_state_of_the_turn_that_continues_it() {
    let case = LedgerCase::new().await;
    let c = case.conversation("Cut").await;
    case.running_turn(&c, "turn-1").await;
    let (run, input) = case.running_run(&c).await;
    let state = || async {
        case.store()
            .input_state_for_browser(case.browser(), &c, &MessageId(input))
            .await
            .unwrap()
            .state
    };
    assert_eq!(state().await, "running");
    case.stop_turn(&c, &release_key(run), Cut::Guarded).await;
    assert_eq!(state().await, "waiting", "Core will continue it");
    assert!(matches!(go(&case, run).await, CutTurn::Continued(_)));
    assert_eq!(state().await, "waiting");
    case.start_turn(&c, "turn-2").await;
    assert_eq!(state().await, "running");
    case.finish_turn(&c, "turn-2").await;
    assert_eq!(state().await, "done");
    case.finish().await;
}
