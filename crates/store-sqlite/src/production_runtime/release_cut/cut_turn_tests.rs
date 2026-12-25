//! Core continues a turn a release cut: each once, nothing the owner stopped.
use super::super::ledger_fixture::{Cut, LedgerCase};
use super::*;
use crate::source_context::ReleasedContinuation;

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

async fn listed(case: &LedgerCase, c: &ConversationId) -> Vec<(String, String)> {
    case.store()
        .conversation_timer_inputs(case.token(), case.owner(), c, 0, 10)
        .await
        .unwrap()
        .into_iter()
        .map(|row| (row.message_id, row.claim_id.to_string()))
        .collect()
}

#[tokio::test]
async fn a_cut_timer_turn_continues_once_and_its_answer_belongs_to_the_timer() {
    let mut case = LedgerCase::new().await;
    let (c, timer, run) = timer_turn(&case).await;
    assert!(candidates(&case).await.is_empty(), "still running");
    case.stop_turn(&c, &release_key(run), Cut::Guarded).await;
    assert_eq!(candidates(&case).await, [run.to_string()]);
    let CutTurn::Continued(message) = go(&case, run).await else {
        panic!("not continued");
    };
    // A second attempt, also after a restart, finds nothing to do.
    assert_eq!(go(&case, run).await, CutTurn::Over);
    case.restart().await;
    assert_eq!(go(&case, run).await, CutTurn::Over);
    // The chat's answer is awaited as the occurrence's own.
    let rows = listed(&case, &c).await;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].0, timer.to_string());
    assert_eq!(rows[1], (message.to_string(), rows[0].1.clone()));
    // It runs next; cut again, its continuation is still the timer's.
    let text = case.start_turn_text(&c, "turn-2").await;
    assert!(text.contains("not from the owner"), "{text}");
    let (second, input) = case.running_run(&c).await;
    assert_eq!(input, message.0);
    assert!(candidates(&case).await.is_empty(), "a later turn has it");
    case.stop_turn(&c, &release_key(second), Cut::Guarded).await;
    assert_eq!(candidates(&case).await, [second.to_string()]);
    assert!(matches!(go(&case, second).await, CutTurn::Continued(_)));
    let rows = listed(&case, &c).await;
    assert!(rows.len() == 3 && rows.iter().all(|row| row.1 == rows[0].1));
    case.finish().await;
}

#[tokio::test]
async fn an_agents_note_continues_and_the_held_inputs_wait_for_it() {
    let case = LedgerCase::new().await;
    let c = case.conversation("Cut").await;
    case.running_turn(&c, "turn-1").await;
    let (run, _) = case.running_run(&c).await;
    case.stop_turn(&c, &release_key(run), Cut::Guarded).await;
    assert!(matches!(go(&case, run).await, CutTurn::Continued(_)));
    assert!(listed(&case, &c).await.is_empty(), "no timer answer");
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
        let (run, _) = case.running_run(&c).await;
        case.stop_turn(&c, &key, cut).await;
        assert_eq!(go(&case, run).await, CutTurn::Over, "{key}");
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
    let (run, _) = case.running_run(&c).await;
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
    assert_eq!(go(&case, run).await, CutTurn::Over);
    case.finish().await;
}
