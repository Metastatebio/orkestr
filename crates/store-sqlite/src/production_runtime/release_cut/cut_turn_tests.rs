//! Core continues a turn a release cut: each once, nothing the owner stopped.
use super::super::ledger_fixture::{Cut, LedgerCase};
use super::*;
use crate::source_context::ReleasedContinuation;
use orkestr_v2_application::IntakeStore;
use orkestr_v2_contracts::RunId;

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
    assert!(candidates(&case).await.is_empty());
    assert_eq!(go(&case, run).await, CutTurn::Over);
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
    case.message(&c, "newer", "Says newer", None, true).await;
    case.start_turn(&c, "turn-2").await;
    assert!(!state(&case, &c, input).await.cut);
    assert_eq!(go(&case, run).await, CutTurn::Over);
    case.finish().await;
}
