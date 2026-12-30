use super::super::super::view::{GoalFooter, ViewError, ViewResult};
use super::*;
use orkestr_v2_store_sqlite::whatsapp_egress::AnswerState;
use serde_json::json;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const MESSAGE: &str = "10000000-0000-4000-8000-000000000001";
const EVENT: &str = "20000000-0000-4000-8000-000000000001";
const FAILED: &str = "30000000-0000-4000-8000-000000000001";
const ACCEPTED: &str = "30000000-0000-4000-8000-000000000002";

/// A message with a failed run and, after it, one whose answer may be accepted.
struct View {
    accepted: bool,
    journal_reads: AtomicUsize,
    /// The next status read fails.
    unreadable: AtomicBool,
}

impl View {
    fn new(accepted: bool) -> Self {
        Self {
            accepted,
            journal_reads: AtomicUsize::new(0),
            unreadable: AtomicBool::new(false),
        }
    }
}

fn unused<T>() -> ViewResult<T> {
    Err(ViewError::unavailable("unused"))
}

impl CoreView for View {
    async fn execution(&self, run_id: &str, _fast: bool) -> ViewResult<Option<Value>> {
        if self.unreadable.swap(false, Ordering::Relaxed) {
            return unused();
        }
        let phase = if run_id == FAILED {
            "failed"
        } else {
            "completed"
        };
        Ok(Some(json!({"run_id": run_id, "phase": phase})))
    }
    async fn answer_state(&self, _message: &str) -> ViewResult<Option<AnswerState>> {
        Ok(Some(AnswerState {
            runs: vec![FAILED.into(), ACCEPTED.into()],
            accepted: self.accepted,
            ..AnswerState::default()
        }))
    }
    async fn events(&self, after: i64, _limit: u16) -> ViewResult<Vec<Value>> {
        self.journal_reads.fetch_add(1, Ordering::Relaxed);
        if after >= 8 {
            return Ok(Vec::new());
        }
        Ok(vec![json!({
            "sequence": 8, "schema_version": 5,
            "source_message_id": MESSAGE, "source_event_id": EVENT,
            "payload_ref_or_safe_payload": {"kind": "provider_observed", "run_id": FAILED},
        })])
    }
    async fn accepted_results(&self, _after: i64, _limit: u16) -> ViewResult<Value> {
        unused()
    }
    async fn payload(&self, _payload_id: &str) -> ViewResult<Value> {
        unused()
    }
    async fn window(&self) -> ViewResult<Option<Value>> {
        unused()
    }
    async fn timer_inputs(&self, _after: i64, _limit: u16, _ledger: bool) -> ViewResult<Value> {
        unused()
    }
    async fn timer_outcome(&self, _claim_id: &str, _text: &str) -> ViewResult<Value> {
        unused()
    }
    async fn thread_ask_inputs(&self, _after: i64, _limit: u16) -> ViewResult<Value> {
        unused()
    }
    async fn snapshot(&self, _after: Option<i64>, _limit: u16) -> ViewResult<Value> {
        unused()
    }
    async fn render_reply(&self, _text: &str) -> ViewResult<Value> {
        unused()
    }
    async fn whatsapp_footer(&self, _text: &str) -> ViewResult<Value> {
        unused()
    }
    async fn goal_footer(&self) -> ViewResult<GoalFooter> {
        unused()
    }
    async fn whatsapp_inputs(&self, _after: i64, _limit: u16) -> ViewResult<Value> {
        unused()
    }
}

fn watch() -> InputWatch {
    InputWatch::new(MESSAGE, EVENT, 7, 0, Origin::Person)
}

/// After a restart: the accepted run is taken, not the failed one before it,
/// and the journal stays unread.
#[tokio::test]
async fn an_accepted_input_is_answered_without_its_journal() {
    let view = View::new(true);
    let mut watch = watch();
    let deep = own_run(&view, &mut watch).await.unwrap().unwrap();
    assert_eq!(run_id(&deep), ACCEPTED);
    assert_eq!(view.journal_reads.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn an_input_without_an_accepted_answer_reads_the_journal() {
    let view = View::new(false);
    let mut watch = watch();
    let deep = own_run(&view, &mut watch).await.unwrap().unwrap();
    assert_eq!(run_id(&deep), FAILED);
    assert!(view.journal_reads.load(Ordering::Relaxed) > 0);
    assert_eq!(watch.cursor, 8);
}

/// A read that fails for a moment, here or later while the answer is prepared,
/// does not lose the accepted run: the next pass finds it again.
#[tokio::test]
async fn an_accepted_input_is_asked_for_again_after_a_failed_read() {
    let view = View::new(true);
    view.unreadable.store(true, Ordering::Relaxed);
    let mut watch = watch();
    assert!(own_run(&view, &mut watch).await.is_err());
    for _ in 0..2 {
        let deep = own_run(&view, &mut watch).await.unwrap().unwrap();
        assert_eq!(run_id(&deep), ACCEPTED);
    }
    assert_eq!(view.journal_reads.load(Ordering::Relaxed), 0);
}
