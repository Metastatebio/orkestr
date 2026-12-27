use super::*;
use orkestr_v2_contracts::{InputAuthor, MessageRequest, OwnerInputSource};

pub(super) async fn status(lab: &Lab) -> ContinuousGoalStatus {
    lab.store()
        .task_center_goals(lab.case.browser(), lab.case.owner(), &lab.c)
        .await
        .unwrap()
        .goals
        .remove(0)
        .continuous
        .unwrap()
}

pub(super) async fn submit(
    lab: &Lab,
    key: &str,
    mut result: ContinuousGoalResult,
) -> ContinuousGoalResult {
    let receipt = lab
        .agent(key, LedgerCommand::ContinuousGoalResult(result.clone()))
        .await
        .unwrap_or_else(|error| panic!("iteration result {key}: {error:?}"));
    result.evidence_id = receipt.work.unwrap().evidence_id.unwrap();
    result
}

async fn advance(lab: &Lab) {
    next_day(lab).await;
    let sup = lab
        .store()
        .authorize_timer_supervisor(lab.case.token())
        .await
        .unwrap();
    let tick = day_pass(&sup, true).await.unwrap();
    assert_eq!(tick.admitted, 1, "{tick:?}");
    sup.retire_timer_supervisor().await.unwrap();
}

pub(super) async fn finish(lab: &Lab, key: &str) {
    lab.case.finish_turn(&lab.c, key).await;
    lab.store().ledger_observe(5).await.unwrap();
}

pub(super) async fn follow_up(lab: &Lab, key: &str) {
    finish(lab, key).await;
    advance(lab).await;
    lab.case.run_queued_turn(&lab.c, key).await;
    lab.store().ledger_observe(5).await.unwrap();
}

#[tokio::test]
async fn consecutive_no_progress_requires_two_and_new_evidence_resets_it() {
    let lab = Lab::new().await;
    set_limits(
        &lab,
        LedgerSystemLimits {
            max_hops: 5,
            ..LedgerSystemLimits::DEFAULT
        },
    )
    .await;
    let (goal, task) = setup(&lab, 3).await;
    let first = verified_evidence(&lab, goal, task, "baseline").await;
    for (index, input) in [
        Some(first.evidence_id),
        Some(first.evidence_id),
        None,
        Some(Uuid::nil()),
        Some(Uuid::nil()),
    ]
    .into_iter()
    .enumerate()
    {
        let key = format!("attempt-{index}");
        let result = if let Some(id) = input {
            ContinuousGoalResult {
                evidence_id: id,
                expected_task_revision: lab.detail(task).await.task.revision,
                iteration: if index == 0 {
                    first.iteration.clone()
                } else {
                    IterationAudit {
                        kind: IterationKind::Measurement,
                        ..IterationAudit::default()
                    }
                },
                ..first.clone()
            }
        } else {
            verified_evidence(&lab, goal, task, "new-check-results").await
        };
        let result = submit(&lab, &key, result).await;
        assert_eq!(
            status(&lab).await.latest.unwrap().no_progress_passes,
            [0, 1, 0, 1, 2][index]
        );
        if index == 1 {
            assert_ne!(result.evidence_id, first.evidence_id);
        }
        let receipt = lab
            .agent(&format!("{key}-decide"), next(&result))
            .await
            .unwrap();
        if index < 4 {
            assert!(receipt.system_continuation.is_some(), "{key}");
            follow_up(&lab, &key).await;
        } else {
            assert_eq!(receipt.note.as_deref(), Some(CONTINUOUS_NO_PROGRESS));
            assert!(receipt.system_continuation.is_none());
            finish(&lab, &key).await;
        }
    }
    let no_progress = status(&lab).await;
    assert_eq!(no_progress.hold.as_deref(), Some(CONTINUOUS_NO_PROGRESS));
    assert!(no_progress
        .status_line
        .unwrap()
        .contains("Validate the clean synthetic dataset"));
    assert!(lab.detail(task).await.requests.is_empty());
    assert_eq!(lab.count("SELECT count(*) FROM ledger_goal_iterations WHERE recovery_hold='continuous_no_progress'").await, 1);
    lab.finish().await;
}

#[tokio::test]
async fn timed_and_evented_waits_resume_through_their_dependency() {
    for timed in [true, false] {
        let mut lab = Lab::new().await;
        let (goal, task) = setup(&lab, 3).await;
        let result = evidence(&lab, goal, task, "waiting").await;
        let result = submit(&lab, "result", result).await;
        let key = "review-ready";
        let wait_command = if timed {
            wait(task, now_ms() + 60_000)
        } else {
            record(task, key, None)
        };
        let wait = lab
            .agent("record-wait", wait_command)
            .await
            .unwrap()
            .system_continuation;
        lab.agent(
            "wait-decision",
            LedgerCommand::ContinuousGoalDecide(ContinuousGoalDecide {
                goal_id: goal,
                evidence_id: result.evidence_id,
                decision: IterationDecision::Wait {
                    actor: "Fixture reviewer".into(),
                    condition: "Review is returned".into(),
                    reason: "Independent check required".into(),
                    dependency_key: (!timed).then(|| key.into()),
                },
            }),
        )
        .await
        .unwrap();
        let waiting = status(&lab).await;
        assert_eq!(waiting.hold.as_deref(), Some("continuous_waiting"));
        assert!(waiting.status_line.unwrap().contains("Review is returned"));
        let sup = lab
            .store()
            .authorize_timer_supervisor(lab.case.token())
            .await
            .unwrap();
        assert_eq!(day_pass(&sup, true).await.unwrap().admitted, 0);
        sup.retire_timer_supervisor().await.unwrap();
        if let Some(wait) = wait {
            sqlx::query("UPDATE ledger_system_continuations SET due_ms=1 WHERE id=?")
                .bind(wait.id.to_string())
                .execute(&lab.store().pool)
                .await
                .unwrap();
        } else {
            lab.message("review-arrived", "Review result is attached.", None)
                .await;
            lab.next_turn("review-arrived").await;
            assert!(lab
                .agent("satisfy", satisfy(task, key))
                .await
                .unwrap()
                .system_continuation
                .is_some());
        }
        follow_up(&lab, "after-wait").await;
        assert!(status(&lab).await.hold.is_none());
        lab.finish().await;
    }
}

#[tokio::test]
async fn done_uses_canonical_completion_evidence() {
    let lab = Lab::new().await;
    let (goal, task) = setup(&lab, 3).await;
    let result = evidence(&lab, goal, task, "goal-met").await;
    let result = submit(&lab, "result", result).await;
    lab.agent(
        "goal-evidence",
        LedgerCommand::GoalUpdate(GoalUpdate {
            goal_id: goal,
            title: None,
            target: None,
            due: None,
            expected_revision: None,
            status: None,
            owner: None,
            as_of_ms: None,
            progress: None,
            next_step: None,
            blockers: None,
            linked_task_ids: None,
            evidence: Some(vec![GoalEvidence::Message { id: lab.input }]),
        }),
    )
    .await
    .unwrap();
    let revision = lab
        .store()
        .task_center_goals(lab.case.browser(), lab.case.owner(), &lab.c)
        .await
        .unwrap()
        .goals[0]
        .revision;
    let done = lab
        .owner(
            "goal-done",
            LedgerCommand::GoalSet(GoalSet {
                target: GoalSetTarget::Edit {
                    goal_id: goal,
                    expected_revision: revision,
                },
                fields: GoalFields {
                    title: "Synthetic comparison".into(),
                    objective: "Verify which synthetic dataset is suitable.".into(),
                    status: GoalStatus::Done,
                    progress: None,
                    next_step: None,
                },
                position: None,
                tell_thread: false,
            }),
        )
        .await
        .unwrap()
        .goal
        .unwrap();
    let receipt = lab
        .agent(
            "decide-done",
            LedgerCommand::ContinuousGoalDecide(ContinuousGoalDecide {
                goal_id: goal,
                evidence_id: result.evidence_id,
                decision: IterationDecision::Complete {
                    expected_goal_revision: done.revision,
                },
            }),
        )
        .await
        .unwrap();
    assert!(receipt.system_continuation.is_none());
    assert_eq!(status(&lab).await.hold.as_deref(), Some("continuous_done"));
    lab.finish().await;
}

pub(super) async fn owner_text(lab: &Lab, text: &str, native: bool) {
    lab.store()
        .admit_message_request(
            lab.case.browser(),
            lab.case.owner(),
            &lab.c,
            MessageRequest {
                client_message_id: Uuid::new_v4().to_string(),
                text: text.into(),
                reply_to: None,
                expected_provider_generation: None,
                continuation_source_run_id: None,
                author: Some(InputAuthor::Owner),
                retry_of: None,
                local_origin: None,
                whatsapp_ledger_reply: None,
                owner_input_source: native.then_some(OwnerInputSource::WebComposer),
            },
            None,
        )
        .await
        .unwrap();
}

pub(super) async fn set_limits(lab: &Lab, limits: LedgerSystemLimits) {
    lab.store()
        .set_ledger_system_limits(lab.case.browser(), lab.case.owner(), &lab.c, Some(&limits))
        .await
        .unwrap();
}
