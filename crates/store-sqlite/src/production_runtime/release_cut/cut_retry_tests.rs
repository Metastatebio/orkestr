use super::*;
use crate::StrandedExecutionWindow;
use orkestr_v2_application::runtime::RuntimeStoreError;
use orkestr_v2_contracts::{
    ExecutionWindowReconciliationActor as Actor, ExecutionWindowReconciliationDecision as Decision,
    ExecutionWindowStatus, ExecutionWindowTerminalOutcome as Outcome,
};

struct Incident {
    case: LedgerCase,
    conversation: ConversationId,
    timer: ExecutionWindowRequest,
    namespace: Uuid,
    claim: String,
    next_due: Option<i64>,
    cut: String,
    cut_run: Uuid,
}

impl Incident {
    async fn new() -> Self {
        let (case, conversation, cut_run) = busy().await;
        let message = case.timer_input(&conversation, "failed-opens").await;
        let event: Uuid = event_of(&case, message).await.parse().unwrap();
        let (claim, namespace, next_due): (String, String, Option<i64>) = sqlx::query_as(
            "SELECT i.claim_id,i.namespace,t.next_due_ms FROM dormant_timer_inputs i
             JOIN dormant_timers t ON t.owner_id=i.owner_id AND t.namespace=i.namespace
             WHERE i.message_id=?",
        )
        .bind(message.to_string())
        .fetch_one(&case.store().pool)
        .await
        .unwrap();
        let mut timer = ExecutionWindowRequest {
            request_key: format!("timer-window:{event}"),
            input_message_id: MessageId(message),
            input_event_id: EventId(event),
            input_request_key: format!("timer:{claim}"),
            expected_generation: 0,
            window_id: None,
            predecessor_window_id: None,
        };
        let first = dispatch(&case, &conversation, &timer).await.unwrap();
        fail_open(&case, &conversation, &first, &timer.input_event_id).await;
        timer.request_key.push_str(":retry1");
        timer.expected_generation = first.generation;
        timer.predecessor_window_id = Some(first.window_id);
        let second = dispatch(&case, &conversation, &timer).await.unwrap();
        fail_open(&case, &conversation, &second, &timer.input_event_id).await;
        assert_eq!(intent(&case, message).await.1, "queued");
        case.stop_turn(&conversation, &release_key(cut_run), Cut::Guarded)
            .await;
        let cut = boundary(&case, cut_run).await;
        assert!(held(&case, message).await);
        Self {
            case,
            conversation,
            timer,
            namespace: namespace.parse().unwrap(),
            claim,
            next_due,
            cut,
            cut_run,
        }
    }

    async fn pass(&self, wait: bool, deadline_passed: bool) -> CutReleasePass {
        self.case
            .store()
            .release_cut_holds(&self.cut, rule(wait, deadline_passed), &HashSet::new(), 50)
            .await
            .unwrap()
    }

    async fn resume(&self) {
        resume(&self.case, &self.conversation, self.cut_run).await;
        self.case
            .start_turn(&self.conversation, "resume-after-wait")
            .await;
    }

    async fn run_count(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM production_runs WHERE event_id=? OR message_id=?")
            .bind(self.timer.input_event_id.to_string())
            .bind(self.timer.input_message_id.to_string())
            .fetch_one(&self.case.store().pool)
            .await
            .unwrap()
    }

    async fn disposition(&self) -> String {
        sqlx::query_scalar("SELECT reason FROM owner_input_retirements WHERE event_id=?")
            .bind(self.timer.input_event_id.to_string())
            .fetch_one(&self.case.store().pool)
            .await
            .unwrap()
    }
}

async fn dispatch(
    case: &LedgerCase,
    conversation: &ConversationId,
    request: &ExecutionWindowRequest,
) -> Result<ExecutionWindowStatus, RuntimeStoreError> {
    case.store()
        .admit_execution_window_authenticated(case.browser(), conversation, request)
        .await
        .map(|receipt| receipt.status)
}

async fn fail_open(
    case: &LedgerCase,
    conversation: &ConversationId,
    status: &ExecutionWindowStatus,
    event: &EventId,
) {
    let store = case.store();
    store
        .reconcile_execution_window_authenticated(
            case.browser(),
            conversation,
            status.window_id,
            status.generation,
        )
        .await
        .unwrap();
    let decision = Decision::AbandonUnaccepted;
    let actor = Actor::Owner;
    let StrandedExecutionWindow::Pending(plan) = store
        .plan_stranded_execution_window_authenticated(
            case.browser(),
            conversation,
            status.window_id,
            status.generation,
            decision,
            actor,
        )
        .await
        .unwrap()
    else {
        panic!("failed window must be pending")
    };
    let receipt = store
        .reconcile_stranded_execution_window_authenticated(case.browser(), &plan, decision, actor)
        .await
        .unwrap();
    assert_eq!(receipt.outcome, Outcome::Failed);
    assert_eq!(
        &receipt.released_input_event_ids,
        std::slice::from_ref(event)
    );
}

/// It never started, so it runs after any number of cuts, once.
#[tokio::test]
async fn a_timer_whose_windows_failed_to_open_survives_two_cuts() {
    let incident = Incident::new().await;
    let (case, message) = (&incident.case, incident.timer.input_message_id.0);
    let listed = || async {
        let rows = case
            .store()
            .conversation_timer_inputs(case.browser(), case.owner(), &incident.conversation, 0, 10)
            .await
            .unwrap();
        (rows[0].held, rows[0].cut_retry_pending)
    };
    assert_eq!(listed().await, (true, true));
    let waiting = incident.pass(true, false).await;
    assert!(waiting.released.is_empty() && !waiting.parked.is_empty());
    assert_eq!(waiting.remaining, 1);
    incident.resume().await;
    let (a, b) = tokio::join!(incident.pass(true, false), incident.pass(true, false));
    assert_eq!(a.released.len() + b.released.len(), 1);
    assert!(a.skipped.is_empty() && b.skipped.is_empty());
    assert_eq!(listed().await, (false, false));
    let base = format!("timer-window:{}", incident.timer.input_event_id);
    assert_eq!(
        intent(case, message).await,
        (format!("{base}:retry2"), "queued".into())
    );
    let (next_due, claims): (Option<i64>, i64) = sqlx::query_as(
        "SELECT next_due_ms,(SELECT count(*) FROM dormant_timer_claims WHERE namespace=t.namespace)
         FROM dormant_timers t WHERE namespace=?",
    )
    .bind(incident.namespace.to_string())
    .fetch_one(&case.store().pool)
    .await
    .unwrap();
    assert_eq!((next_due, claims), (incident.next_due, 1));

    // The turn that resumed is cut as well while the occurrence still waits.
    let (second, _) = case.running_run(&incident.conversation).await;
    case.stop_turn(&incident.conversation, &release_key(second), Cut::Guarded)
        .await;
    assert!(held(case, message).await);
    let again = pass(case, &boundary(case, second).await, false).await;
    assert_eq!(messages(&again), ids(&[message]));
    case.start_turn(&incident.conversation, "turn-after-two-cuts")
        .await;
    assert_eq!(case.running_run(&incident.conversation).await.1, message);
    assert_eq!(incident.run_count().await, 1);
    incident.case.finish().await;
}

/// The owner's changes still count: neither starts after the cut.
#[tokio::test]
async fn a_cancelled_occurrence_does_not_start_after_the_cut() {
    let incident = Incident::new().await;
    let store = incident.case.store();
    sqlx::query("UPDATE dormant_timer_claims SET cancelled=1 WHERE claim_id=?")
        .bind(&incident.claim)
        .execute(&store.pool)
        .await
        .unwrap();
    let kept = incident.pass(false, false).await;
    assert!(kept.released.is_empty() && kept.refused.len() == 1);
    let over = incident.pass(false, true).await;
    assert_eq!(over.skipped.len(), 1);
    assert_eq!(
        incident.disposition().await,
        crate::production_runtime::cut_release::PASSED_OVER
    );
    assert_eq!(incident.run_count().await, 0);
    incident.case.finish().await;
}

/// Several firings of one timer waited behind the busy turn: the newest runs,
/// the older ones are recorded as covered by it. Another timer is not touched.
#[tokio::test]
async fn only_the_newest_of_several_waiting_firings_of_one_timer_runs() {
    let (case, c, run) = busy().await;
    let older = case.timer_input(&c, "same").await;
    let other = case.timer_input(&c, "other").await;
    let newer = case.timer_input(&c, "later-firing").await;
    // The fixture gives each input its own timer; make the last one a second
    // firing of the first.
    let mut db = case.store().pool.acquire().await.unwrap();
    sqlx::query("PRAGMA foreign_keys=OFF")
        .execute(&mut *db)
        .await
        .unwrap();
    for table in ["dormant_timer_inputs", "dormant_timer_claims"] {
        sqlx::query(&format!(
            "UPDATE {table} SET namespace=(SELECT namespace FROM dormant_timer_inputs WHERE message_id=?1){}
             WHERE claim_id=(SELECT claim_id FROM dormant_timer_inputs WHERE message_id=?2)",
            if table == "dormant_timer_claims" { ",due_ms=due_ms+1,request_key='second-firing'" } else { "" }
        ))
        .bind(older.to_string())
        .bind(newer.to_string())
        .execute(&mut *db)
        .await
        .unwrap();
    }
    sqlx::query("PRAGMA foreign_keys=ON")
        .execute(&mut *db)
        .await
        .unwrap();
    drop(db);
    case.stop_turn(&c, &release_key(run), Cut::Guarded).await;
    let released = pass(&case, &boundary(&case, run).await, false).await;
    assert_eq!(messages(&released), ids(&[other, newer]));
    assert_eq!(released.skipped[0].message_id, older.to_string());
    let reason: String =
        sqlx::query_scalar("SELECT reason FROM owner_input_retirements WHERE message_id=?")
            .bind(older.to_string())
            .fetch_one(&case.store().pool)
            .await
            .unwrap();
    assert_eq!(reason, crate::production_runtime::cut_release::OUTDATED);
    assert_eq!(intent(&case, older).await.1, "withdrawn");
    let asked: i64 = sqlx::query_scalar("SELECT count(*) FROM ledger_requests")
        .fetch_one(&case.store().pool)
        .await
        .unwrap();
    assert_eq!(asked, 0, "no owner message");
    case.finish().await;
}
