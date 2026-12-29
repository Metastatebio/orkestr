//! Recovery decisions with a live row and a row rebuilt from Core evidence.

use super::*;
use crate::whatsapp::egress::{
    identity::{uuid5, NOTICE},
    observer::{
        notices::{final_export, restore},
        EgressLedger,
    },
};
use orkestr_v2_store_sqlite::whatsapp_egress::{
    EgressRecord, RecoveryAttempt, RecoveryEvidence, RecoveryRun,
};

fn attempt(n: u64, admitted_ms: i64) -> RecoveryAttempt {
    RecoveryAttempt {
        message_id: ident(1, n),
        event_id: ident(2, n),
        sequence: n as i64,
        request_key: format!("input:{n}"),
        text: "Synthetic request".into(),
        admitted_ms,
        inbox_state: "queued".into(),
        retirement: None,
        retired_ms: None,
        queue_state: Some("dispatched".into()),
        queued_ms: Some(admitted_ms),
        hold_ms: None,
        window_id: Some(ident(3, n)),
        window_state: Some("closed".into()),
        window_reconciled: false,
        window_deadline_ms: Some(admitted_ms + 120_000),
        window_ended_ms: Some(admitted_ms + 120_000),
        retry_of: None,
        source_run_id: None,
        source_provider: None,
        provider_generation: None,
    }
}

fn evidence(attempts: Vec<RecoveryAttempt>) -> RecoveryEvidence {
    RecoveryEvidence {
        attempts,
        runs: vec![],
        joined: false,
        joined_live: false,
        joined_run: None,
        unconfirmed: false,
        settling: false,
        joining: vec![],
        waiting_behind: false,
        waited_until_ms: None,
    }
}

fn rebuild(core: &RecoveryEvidence, ledger: &EgressLedger) -> InputState {
    let mut row = InputState {
        remote_id: core.attempts[0].message_id.clone(),
        ..InputState::default()
    };
    restore::apply(&mut row, core, ledger);
    if final_export(ledger, &row.remote_id) {
        row.phase = "completed".into();
    }
    row
}

async fn step(
    row: &mut InputState,
    core: &RecoveryEvidence,
    now: f64,
) -> (Outcome, Vec<Value>, Vec<NoticeExport>) {
    let attempt = core.attempts.last().unwrap();
    let mut stub = Stub {
        snapshot: json!({
            "window": {"window_id": attempt.window_id,
                       "state": attempt.window_state, "work_deadline_ms": attempt.window_deadline_ms},
            "queue": [{"state": attempt.queue_state, "input_event_id": attempt.event_id}],
            "retire": {&attempt.message_id: "retired"}
        }),
        now,
        ..Stub::default()
    };
    let deep = core
        .runs
        .first()
        .map(|run| json!({"run_id": run.run_id, "phase": "cancelled"}));
    let seen = Observation {
        deep,
        ids: core.runs.iter().map(|run| run.run_id.clone()).collect(),
        caught_up: true,
    };
    let binding = Binding::default();
    let mut pass = Pass::new(&mut stub, &binding, now);
    let result = pass.drive(row, &seen).await;
    let exports = pass.exports;
    (result, stub.calls, exports)
}

#[tokio::test]
async fn restart_keeps_the_wait_limit_for_a_queued_successor() {
    let mut root = attempt(1, 1_000);
    root.queue_state = Some("queued".into());
    let evidence = evidence(vec![root]);
    let ledger = EgressLedger::default();
    let mut uninterrupted = rebuild(&evidence, &ledger);
    let until = 121.0 + RETIRE_WAIT_S;
    let pending = step(&mut uninterrupted, &evidence, until - 1.0).await;
    assert!(pending.1.is_empty() && pending.2.is_empty());
    let next = step(&mut uninterrupted, &evidence, until).await;
    assert_eq!(next.0, Outcome::Refused("window_setup_failed".into()));

    let mut restarted = rebuild(&evidence, &ledger);
    assert_eq!(step(&mut restarted, &evidence, until).await, next);
}

/// Its window did not become ready: Core closes the window and puts the message
/// back in line, so it waits instead of failing after ten minutes.
#[test]
fn a_message_whose_window_never_got_ready_waits() {
    let mut root = attempt(1, 1_000);
    root.window_state = Some("reconciliation_required".into());
    let mut evidence = evidence(vec![root]);
    let ledger = EgressLedger::default();
    assert_eq!(rebuild(&evidence, &ledger).phase, "waiting_for_window");
    assert!(restore::waits_since(&evidence, 301_000));
    // A turn of its own ran there: the recovery decides, as before.
    evidence.runs.push(RecoveryRun {
        run_id: ident(4, 1),
        terminal_ms: Some(85_000),
    });
    assert_eq!(rebuild(&evidence, &ledger).phase, "running");
}

#[test]
fn queue_age_starts_after_the_preceding_turn_stops() {
    let mut root = attempt(1, 1_000);
    root.window_id = None;
    root.queue_state = Some("queued".into());
    let mut evidence = evidence(vec![root]);
    evidence.waiting_behind = true;
    assert!(!restore::waits_since(&evidence, 120_000));
    evidence.waiting_behind = false;
    evidence.waited_until_ms = Some(120_000);
    assert!(!restore::waits_since(&evidence, 120_000));
    assert!(restore::waits_since(&evidence, 120_001));
    let first = rebuild(&evidence, &EgressLedger::default());
    drop(first);
    assert_eq!(
        rebuild(&evidence, &EgressLedger::default()).waiting_behind_at,
        Some(120.0)
    );
}

#[tokio::test]
async fn retry_link_preserves_backoff_and_ended_confirmation() {
    for linked in [false, true] {
        let root = attempt(1, 1_000);
        let mut retry = attempt(2, 1_000);
        retry.retry_of = Some(root.message_id.clone());
        let evidence = evidence(if linked {
            vec![root, retry]
        } else {
            vec![root]
        });
        let ledger = EgressLedger::default();
        let mut uninterrupted = rebuild(&evidence, &ledger);
        let expected = 121.0 + if linked { RETRY_BACKOFF_S[1] } else { 0.0 } + ENDED_CONFIRM_S;

        let pending = step(&mut uninterrupted, &evidence, expected - 1.0).await;
        assert!(pending.1.is_empty() && pending.2.is_empty());
        let next = step(&mut uninterrupted, &evidence, expected).await;
        assert_eq!(next.1.len(), 1);
        assert_eq!(
            uninterrupted.readmitted.as_ref().unwrap()["attempt"],
            if linked { 2 } else { 1 }
        );

        let mut restarted = rebuild(&evidence, &ledger);
        assert_eq!(step(&mut restarted, &evidence, expected).await, next);
        assert_eq!(restarted.readmitted, uninterrupted.readmitted);
    }
}

#[tokio::test]
async fn continuation_and_original_age_survive_the_second_attempt() {
    let root = attempt(1, 1_000);
    let mut next = attempt(2, 85_000_000);
    let source = ident(4, 1);
    next.source_run_id = Some(source.clone());
    next.source_provider = Some("codex".into());
    next.provider_generation = Some(3);
    let mut evidence = evidence(vec![root, next]);
    evidence.runs.push(RecoveryRun {
        run_id: ident(4, 2),
        terminal_ms: Some(85_120_000),
    });
    let ledger = EgressLedger::default();
    let mut uninterrupted = rebuild(&evidence, &ledger);
    assert_eq!(
        uninterrupted.continuation_guard.as_ref().unwrap()["source_run_id"],
        source
    );
    assert_eq!(
        uninterrupted.continuation_guard.as_ref().unwrap()["provider_generation"],
        3
    );
    let now = 1.0 + MAX_AGE_S;
    let next = step(&mut uninterrupted, &evidence, now).await;
    assert_eq!(
        uninterrupted.settled.as_ref().unwrap()["outcome"],
        "suppressed"
    );
    assert!(next.1.is_empty() && next.2.is_empty());

    let mut restarted = rebuild(&evidence, &ledger);
    assert_eq!(step(&mut restarted, &evidence, now).await, next);
    assert_eq!(restarted.settled, uninterrupted.settled);
    assert!(restarted.continued());
}

#[tokio::test]
async fn queued_refusal_is_already_complete_on_rebuild() {
    let evidence = evidence(vec![attempt(1, 1_000)]);
    let id = uuid5(NOTICE, &evidence.attempts[0].message_id).to_string();
    let mut uninterrupted = rebuild(&evidence, &EgressLedger::default());
    uninterrupted.phase = "completed".into();
    let ledger = EgressLedger::from_records([EgressRecord {
        send_id: "notice".into(),
        effect: format!("whatsapp-egress:refusal_notice:{id}"),
        kind: Some("refusal_notice".into()),
        identity: Some(id.clone()),
        source_namespace: NOTICE.to_string(),
        source_identity: id,
        sequence: 1,
        part_index: 0,
        output_parts: None,
        state: "queued".into(),
        created_ms: 1_800_000,
        updated_ms: 1_800_000,
        attempted: false,
        accepted_ms: None,
        delivered_ms: None,
    }]);
    let mut restarted = rebuild(&evidence, &ledger);
    let next = step(&mut uninterrupted, &evidence, 1801.0).await;
    assert_eq!(next.0, Outcome::Completed);
    assert_eq!(step(&mut restarted, &evidence, 1801.0).await, next);
}

/// Two releases on one day: a message whose turn was continued or tried again
/// before, and is cut again, goes on once more from the newest cut turn.
#[tokio::test]
async fn a_turn_every_release_cuts_continues_after_every_release() {
    for continued in [true, false] {
        let mut next = attempt(2, 61_000);
        next.text = format!("{RELEASE_PREFIX}Synthetic request");
        if continued {
            next.source_run_id = Some(ident(4, 1));
            next.source_provider = Some("codex".into());
            next.provider_generation = Some(3);
        } else {
            next.retry_of = Some(ident(1, 1));
        }
        let mut evidence = evidence(vec![attempt(1, 1_000), next]);
        let run = ident(4, 2);
        evidence.runs.push(RecoveryRun {
            run_id: run.clone(),
            terminal_ms: Some(90_000),
        });
        let seen = Observation {
            deep: Some(json!({"run_id": run, "phase": "cancelled",
                              "models": {"provider": "codex"}})),
            ids: [run.clone()].into(),
            caught_up: true,
        };
        let binding = Binding {
            release_interruptions: true,
            ..Binding::default()
        };
        for released in [true, false] {
            let mut row = rebuild(&evidence, &EgressLedger::default());
            assert_eq!((row.continued(), row.readmitted()), (continued, !continued));
            let mut stub = Stub {
                snapshot: json!({
                    "window": {"window_id": ident(3, 2), "state": "closed", "work_deadline_ms": 181_000},
                    "settings": {"provider": "codex", "provider_generation": 3},
                    "released": if released { vec![run.clone()] } else { vec![] },
                }),
                now: 95.0,
                ..Stub::default()
            };
            Pass::new(&mut stub, &binding, 95.0)
                .drive(&mut row, &seen)
                .await;
            if released {
                assert_eq!(row.phase, "queued");
                assert_eq!(
                    row.continuation_guard.as_ref().unwrap()["source_run_id"],
                    run
                );
                assert_eq!(
                    row.turn_text(),
                    format!("{RELEASE_PREFIX}Synthetic request")
                );
            } else {
                assert_ne!(row.phase, "queued", "only a release may cut it again");
            }
        }
    }
}

/// A message too old to start is not handed to the agent with the continuation.
#[tokio::test]
async fn an_expired_message_is_not_carried_into_the_continuation() {
    let deep = json!({"run_id": ident(4, 1)});
    for (arrived_at, carried) in [(1_000.0, 0), (MAX_AGE_S + 900.0, 1)] {
        let now = MAX_AGE_S + 1_000.0;
        let ledger = EgressLedger::default();
        let mut head = rebuild(&evidence(vec![attempt(1, 1_000)]), &ledger);
        let mut row = rebuild(&evidence(vec![attempt(2, 1_000)]), &ledger);
        row.remote_id = format!("{}-later", head.remote_id);
        row.arrived_at = Some(arrived_at);
        let message = row.intake_message().unwrap().to_owned();
        let mut stub = Stub {
            snapshot: json!({
                "held": {message.clone(): {"boundary_run_id": ident(4, 1)}},
                "retire": {message: "retired"},
                "window": {"window_id": ident(3, 1), "state": "closed"},
            }),
            rows: vec![head.clone(), row],
            now,
            ..Stub::default()
        };
        let found = Pass::new(&mut stub, &Binding::default(), now)
            .collect(&mut head, &deep)
            .await
            .unwrap_or_else(|_| panic!("carry refused"));
        assert_eq!(found.map(|rows| rows.len()), Some(carried));
    }
}

/// Two messages, one turn: the answer goes out under the first one. The second
/// has no run of its own, and that is no failure.
#[tokio::test]
async fn only_a_message_without_an_answer_gets_the_failure_notice() {
    let ledger = EgressLedger::default();
    let late = 121.0 + RETIRE_WAIT_S;
    let mut second = evidence(vec![attempt(2, 1_000)]);
    second.attempts[0].inbox_state = "consumed".into();
    second.joined = true;
    let mut answered = rebuild(&second, &ledger);
    assert_eq!(answered.phase, "completed");
    let (outcome, calls, notices) = step(&mut answered, &second, late).await;
    assert_eq!(outcome, Outcome::Completed);
    assert!(calls.is_empty() && notices.is_empty());

    // The turn that took both in ends without an answer: the first tells it.
    let mut first = evidence(vec![attempt(1, 1_000)]);
    first.joining = vec![ident(1, 2)];
    first.runs.push(RecoveryRun {
        run_id: ident(4, 1),
        terminal_ms: Some(5_000),
    });
    let mut unanswered = rebuild(&first, &ledger);
    let (outcome, _, notices) = step(&mut unanswered, &first, late).await;
    assert!(matches!(outcome, Outcome::Refused(_)), "{outcome:?}");
    assert_eq!(notices.len(), 1);

    // No turn took it in at all: its own notice.
    let mut alone = evidence(vec![attempt(3, 1_000)]);
    alone.attempts[0].queue_state = Some("queued".into());
    let mut alone_row = rebuild(&alone, &ledger);
    let (outcome, _, notices) = step(&mut alone_row, &alone, late).await;
    assert!(matches!(outcome, Outcome::Refused(_)), "{outcome:?}");
    assert_eq!(notices.len(), 1);
}

/// A message joined another task, which ended without an answer to it. Its own
/// turn fails then: the row must still be open for that.
#[tokio::test]
async fn a_message_that_came_back_from_another_task_is_still_followed() {
    let ledger = EgressLedger::default();
    let mut core = evidence(vec![attempt(1, 1_000)]);
    core.attempts[0].inbox_state = "consumed".into();
    core.joined = true;
    core.joined_live = true;
    let mut row = rebuild(&core, &ledger);
    assert_eq!(row.phase, "waiting_for_window");

    core.joined = false;
    core.joined_live = false;
    core.attempts[0].inbox_state = "queued".into();
    core.attempts[0].queue_state = Some("queued".into());
    core.attempts[0].window_id = None;
    core.attempts[0].window_state = None;
    restore::apply(&mut row, &core, &ledger);
    assert_eq!(row.phase, "waiting_for_window");

    core.attempts[0] = attempt(1, 1_000);
    core.attempts[0].inbox_state = "consumed".into();
    core.runs.push(RecoveryRun {
        run_id: ident(4, 1),
        terminal_ms: Some(5_000),
    });
    restore::apply(&mut row, &core, &ledger);
    assert_ne!(row.phase, "completed");
    let (outcome, _, notices) = step(&mut row, &core, 121.0 + RETIRE_WAIT_S).await;
    assert!(matches!(outcome, Outcome::Refused(_)), "{outcome:?}");
    assert_eq!(notices.len(), 1);

    // The task answered it: closed once that turn has ended.
    let mut answered = evidence(vec![attempt(2, 1_000)]);
    answered.attempts[0].inbox_state = "consumed".into();
    answered.joined = true;
    assert_eq!(rebuild(&answered, &ledger).phase, "completed");
}

/// The turn of two messages is cut by a release: it goes on with both.
#[tokio::test]
async fn a_cut_turn_goes_on_with_every_message_it_took_in() {
    let ledger = EgressLedger::default();
    let run = ident(4, 1);
    let mut first = evidence(vec![attempt(1, 1_000)]);
    first.runs.push(RecoveryRun {
        run_id: run.clone(),
        terminal_ms: Some(90_000),
    });
    first.joining = vec![ident(1, 2)];
    let mut second = evidence(vec![attempt(2, 1_000)]);
    second.attempts[0].text = "Synthetic addition".into();
    second.joined = true;
    let mut head = rebuild(&first, &ledger);
    let mut stub = Stub {
        snapshot: json!({
            "window": {"window_id": ident(3, 1), "state": "closed", "work_deadline_ms": 121_000},
            "settings": {"provider": "codex", "provider_generation": 3},
            "released": [run],
        }),
        rows: vec![head.clone(), rebuild(&second, &ledger)],
        now: 95.0,
        ..Stub::default()
    };
    let seen = Observation {
        deep: Some(json!({"run_id": run, "phase": "cancelled", "models": {"provider": "codex"}})),
        ids: [run.clone()].into(),
        caught_up: true,
    };
    let binding = Binding {
        release_interruptions: true,
        ..Binding::default()
    };
    Pass::new(&mut stub, &binding, 95.0)
        .drive(&mut head, &seen)
        .await;
    assert_eq!(head.phase, "queued");
    let text = head.turn_text();
    assert!(text.contains("1. Synthetic request") && text.contains("2. Synthetic addition"));
}
