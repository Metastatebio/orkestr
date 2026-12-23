//! WhatsApp recovery across observer restarts with a synthetic Core store.

use super::egress_answers::{binding, relay, sends};
use super::fixture::Case;
use super::ingress_commands::{admitted, Ingress, OWNER};
use orkestr_v2_application::runtime::{NativeSessionConfirmation, RuntimeStore};
use orkestr_v2_contracts::{MessageId, MessageRequest};
use orkestr_v2_server::whatsapp_egress::observer::{
    drive_binding, store_view::StoreView, BindingPolicy, CoreAction, DriveReport, ObserverState,
};
use orkestr_v2_store_sqlite::{whatsapp_ingress::READMIT_REQUEST_PREFIX, ReleasedContinuation};
use sqlx::{sqlite::SqliteConnectOptions, Connection, SqliteConnection};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

async fn db(c: &Case) -> SqliteConnection {
    SqliteConnection::connect_with(
        &SqliteConnectOptions::new().filename(c.root.join("core.sqlite3")),
    )
    .await
    .unwrap()
}

fn view<'a>(c: &'a Case, ingress: &Ingress) -> StoreView<'a> {
    StoreView {
        store: &c.store,
        credential: &c.token,
        owner: c.owner.clone(),
        conversation: c.conversation.clone(),
        binding_id: Some(ingress.scope.binding_id.clone()),
        runs: Default::default(),
    }
}

fn queued(report: &DriveReport, kind: &str) -> usize {
    report
        .queued
        .iter()
        .filter(|(output, _)| *output == kind)
        .count()
}

async fn stored(c: &Case, kind: &str) -> usize {
    let prefix = format!("whatsapp-egress:{kind}:");
    sends(c)
        .await
        .iter()
        .filter(|(effect, _)| effect.starts_with(&prefix))
        .count()
}

#[tokio::test]
async fn restarted_observer_adopts_a_committed_continuation() {
    let c = Case::new(true).await;
    let mut ingress = Ingress::new(&c).await;
    let original = admitted(
        &ingress
            .send(&c, OWNER, "Continue this work.")
            .await
            .unwrap(),
    );
    let bound = &c.bound;
    let deep = bound
        .ensure_role_bindings(&c.owner, &c.conversation)
        .await
        .unwrap()
        .deep;
    let deep = bound
        .confirm_native_session(NativeSessionConfirmation {
            session_id: deep.session_id,
            expected_generation: deep.generation,
            native_session_id: "synthetic-wa-restart".into(),
            protocol_version: "codex-rpc-1".into(),
            source_event_key: "ready:wa-restart".into(),
        })
        .await
        .unwrap();
    let claim = bound
        .claim_next(
            &c.owner,
            &c.conversation,
            &deep.session_id,
            Duration::from_secs(60),
        )
        .await
        .unwrap()
        .expect("WhatsApp input is claimable");
    assert_eq!(claim.message_id, original);
    let run = bound
        .admit_run(&claim, &deep.session_id, deep.generation, "run:wa-restart")
        .await
        .unwrap();
    let run_id = run.provider.run.run_id;
    bound
        .request_platform_cancel(&c.owner, &run_id, "fixture:deadline")
        .await
        .unwrap();
    let now = now_ms();

    // Record a deadline window without running a window manager.
    let mut db = db(&c).await;
    sqlx::query("INSERT INTO execution_windows(id,owner_id,conversation_id,generation,state,
                 input_message_id,input_event_id,opened_at_ms,work_deadline_ms,expires_at_ms,terminal_run_id)
                 VALUES(?,?,?,1,'closed',?,?,?,?,?,?)")
        .bind(Uuid::new_v4().to_string())
        .bind(c.owner.to_string())
        .bind(c.conversation.to_string())
        .bind(original.to_string())
        .bind(claim.event_id.to_string())
        .bind(now - 880_000)
        .bind(now - 10_000)
        .bind(now + 20_000)
        .bind(run_id.to_string())
        .execute(&mut db).await.unwrap();

    let view = view(&c, &ingress);
    let binding = binding(&c, ingress.scope, BindingPolicy::new(relay(), 0), None);
    let mut state = ObserverState::default();
    let first = drive_binding(&binding, &view, &mut state, now, 0)
        .await
        .unwrap();
    assert!(
        matches!(first.core.as_slice(), [CoreAction::Readmit { .. }]),
        "{first:?}"
    );
    assert_eq!(queued(&first, "continuation_notice"), 1, "{first:?}");
    let continuation = state.notices.admissions.pop().unwrap();
    assert_eq!(
        continuation.continuation_source_run_id,
        Some(run_id.to_string())
    );
    let generation = continuation.expected_provider_generation.unwrap();
    drop(state);
    let mut before_receipt = ObserverState::default();
    let replay = drive_binding(&binding, &view, &mut before_receipt, now + 500, 0)
        .await
        .unwrap();
    assert_eq!(replay.core, first.core, "{replay:?}");
    assert_eq!(queued(&replay, "continuation_notice"), 0, "{replay:?}");
    assert_eq!(
        before_receipt.notices.admissions.as_slice(),
        std::slice::from_ref(&continuation)
    );
    // Supply the synthetic release grant at the Core intake boundary. The
    // observer loses its receipt handoff when its state is dropped below.
    let grant = ReleasedContinuation {
        source_run_id: run_id.clone(),
        provider_generation: generation,
    };
    let admitted = c
        .store
        .admit_message_request(
            &c.token,
            &c.owner,
            &c.conversation,
            MessageRequest {
                client_message_id: format!("{READMIT_REQUEST_PREFIX}{original}:{run_id}"),
                text: continuation.text,
                reply_to: None,
                expected_provider_generation: Some(generation),
                continuation_source_run_id: Some(run_id),
                author: continuation.author,
                owner_input_source: None,
                retry_of: None,
                local_origin: None,
                whatsapp_ledger_reply: None,
            },
            Some(&grant),
        )
        .await
        .unwrap()
        .receipt;

    drop(before_receipt);
    let mut fresh = ObserverState::default();
    let replay = drive_binding(&binding, &view, &mut fresh, now + 1_000, 0)
        .await
        .unwrap();
    assert!(replay.errors.is_empty(), "{replay:?}");
    assert!(
        replay.core.is_empty() && queued(&replay, "continuation_notice") == 0,
        "{replay:?}"
    );
    let row = &fresh.notices.rows[0];
    assert!(row.continued());
    assert_eq!(
        row.intake_message(),
        Some(admitted.message_id.to_string().as_str())
    );
    assert_eq!(stored(&c, "continuation_notice").await, 1);
    db.close().await.unwrap();
    c.cleanup().await;
}

#[tokio::test]
async fn restarted_observer_does_not_refuse_an_expired_input_twice() {
    let c = Case::new(true).await;
    let mut ingress = Ingress::new(&c).await;
    let original: MessageId = admitted(&ingress.send(&c, OWNER, "An expired input").await.unwrap());
    let now = now_ms();
    let mut db = db(&c).await;
    sqlx::query("UPDATE events SET occurred_at=strftime('%Y-%m-%dT%H:%M:%fZ','now','-31 minutes') WHERE message_id=?")
        .bind(original.to_string()).execute(&mut db).await.unwrap();
    let view = view(&c, &ingress);
    let binding = binding(&c, ingress.scope, BindingPolicy::new(relay(), 0), None);
    let mut state = ObserverState::default();
    let first = drive_binding(&binding, &view, &mut state, now, 0)
        .await
        .unwrap();
    assert!(first.errors.is_empty(), "{first:?}");
    assert_eq!(queued(&first, "refusal_notice"), 1, "{first:?}");
    assert!(
        first.decisions.iter().any(|d| d.reason == "input_expired"),
        "{first:?}"
    );
    let retired: String =
        sqlx::query_scalar("SELECT state FROM reasoning_inbox WHERE message_id=?")
            .bind(original.to_string())
            .fetch_one(&mut db)
            .await
            .unwrap();
    assert_eq!(retired, "retired");

    drop(state);
    let mut fresh = ObserverState::default();
    let replay = drive_binding(&binding, &view, &mut fresh, now + 1_000, 0)
        .await
        .unwrap();
    assert!(replay.errors.is_empty(), "{replay:?}");
    assert!(
        replay.core.is_empty()
            && queued(&replay, "refusal_notice") == 0
            && replay.decisions.iter().all(|d| d.kind != "refusal_notice"),
        "{replay:?}"
    );
    assert_eq!(stored(&c, "refusal_notice").await, 1);
    db.close().await.unwrap();
    c.cleanup().await;
}

/// The manager never certifies the window of an earlier turn, whose run stays
/// recorded as running. The message behind it does not wait forever: half an
/// hour after that window's deadline it closes with one notice.
#[tokio::test]
async fn a_message_behind_a_window_nobody_can_close_expires_with_one_notice() {
    let c = Case::new(true).await;
    let mut ingress = Ingress::new(&c).await;
    let first = admitted(&ingress.send(&c, OWNER, "The stuck task").await.unwrap());
    let bound = &c.bound;
    let deep = bound
        .ensure_role_bindings(&c.owner, &c.conversation)
        .await
        .unwrap()
        .deep;
    let deep = bound
        .confirm_native_session(NativeSessionConfirmation {
            session_id: deep.session_id,
            expected_generation: deep.generation,
            native_session_id: "synthetic-wa-stuck".into(),
            protocol_version: "codex-rpc-1".into(),
            source_event_key: "ready:wa-stuck".into(),
        })
        .await
        .unwrap();
    let claim = bound
        .claim_next(
            &c.owner,
            &c.conversation,
            &deep.session_id,
            Duration::from_secs(60),
        )
        .await
        .unwrap()
        .expect("WhatsApp input is claimable");
    let run = bound
        .admit_run(&claim, &deep.session_id, deep.generation, "run:wa-stuck")
        .await
        .unwrap()
        .provider
        .run
        .run_id;
    let second: MessageId = admitted(&ingress.send(&c, OWNER, "The next message").await.unwrap());
    let now = now_ms();
    let mut db = db(&c).await;
    sqlx::query("UPDATE production_runs SET state='running' WHERE id=?")
        .bind(run.to_string())
        .execute(&mut db)
        .await
        .unwrap();
    sqlx::query("UPDATE events SET occurred_at=strftime('%Y-%m-%dT%H:%M:%fZ','now','-50 minutes') WHERE message_id=?")
        .bind(second.to_string()).execute(&mut db).await.unwrap();
    let window = Uuid::new_v4().to_string();
    let deadline = now - 10 * 60_000;
    sqlx::query(
        "INSERT INTO execution_windows(id,owner_id,conversation_id,generation,state,
                 input_message_id,input_event_id,opened_at_ms,work_deadline_ms,expires_at_ms)
                 VALUES(?,?,?,1,'reconciliation_required',?,?,?,?,?)",
    )
    .bind(&window)
    .bind(c.owner.to_string())
    .bind(c.conversation.to_string())
    .bind(first.to_string())
    .bind(claim.event_id.to_string())
    .bind(deadline - 900_000)
    .bind(deadline - 30_000)
    .bind(deadline)
    .execute(&mut db)
    .await
    .unwrap();
    let cutoff = |minutes: i64| now - minutes * 60_000;
    let expire = |cutoff_ms| {
        c.store
            .expire_whatsapp_attempt(&c.token, &c.conversation, &second, cutoff_ms)
    };
    assert!(
        !expire(cutoff(30)).await.unwrap(),
        "ten minutes after the deadline it still waits"
    );
    sqlx::query("UPDATE execution_windows SET opened_at_ms=opened_at_ms-1500000,
                 work_deadline_ms=work_deadline_ms-1500000,expires_at_ms=expires_at_ms-1500000 WHERE id=?")
        .bind(&window)
        .execute(&mut db)
        .await
        .unwrap();
    let view = view(&c, &ingress);
    let binding = binding(&c, ingress.scope, BindingPolicy::new(relay(), 0), None);
    let mut state = ObserverState::default();
    let mut reasons = Vec::new();
    for step in 0..6 {
        let report = drive_binding(&binding, &view, &mut state, now + step * 61_000, 0)
            .await
            .unwrap();
        assert!(report.errors.is_empty(), "{report:?}");
        reasons.extend(report.decisions.into_iter().map(|d| d.reason));
    }
    let retired: Option<String> =
        sqlx::query_scalar("SELECT reason FROM owner_input_retirements WHERE message_id=?")
            .bind(second.to_string())
            .fetch_optional(&mut db)
            .await
            .unwrap();
    assert_eq!(
        retired.as_deref(),
        Some("whatsapp_input_expired"),
        "{reasons:?} {:?}",
        state.notices.rows
    );
    assert_eq!(
        reasons.iter().filter(|r| *r == "input_expired").count(),
        1,
        "{reasons:?}"
    );
    db.close().await.unwrap();
    c.cleanup().await;
}
