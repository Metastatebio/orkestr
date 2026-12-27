use super::{tests_fixture::*, *};

/// A moment from now on in which every chat may work: after 09:00, before 22:00.
fn daytime() -> i64 {
    let mut at = now_ms();
    let hour = |at| {
        let at = jiff::Timestamp::from_millisecond(at).unwrap();
        at.in_tz("Europe/Berlin").unwrap().hour()
    };
    while !(9..22).contains(&hour(at)) {
        at += 30 * 60_000;
    }
    at
}

async fn day_pass(
    supervisor: &Store,
    window: bool,
) -> std::result::Result<
    crate::production_runtime::LedgerSystemTick,
    orkestr_v2_application::runtime::RuntimeStoreError,
> {
    supervisor
        .advance_ledger(window, &[], GoalSessions::default(), daytime())
        .await
}

/// The turn asks something that blocks nothing until `reopen_question`.
async fn close_question(lab: &Lab, asks: bool, task: LedgerTaskId) {
    if asks {
        let question = LedgerCommand::RequestOpen(ask("new-blocker", Some(task)));
        lab.agent("new-blocker", question).await.unwrap();
        question_state(lab, "superseded").await;
    }
}

async fn reopen_question(lab: &Lab) {
    question_state(lab, "open").await;
}

async fn question_state(lab: &Lab, state: &str) {
    sqlx::query("UPDATE ledger_requests SET state=? WHERE request_key='new-blocker'")
        .bind(state)
        .execute(&lab.store().pool)
        .await
        .unwrap();
}

/// Every session so far was yesterday.
async fn next_day(lab: &Lab) {
    sqlx::query(
        "UPDATE ledger_system_continuations SET admitted_ms=admitted_ms-86400000,retry_ms=NULL",
    )
    .execute(&lab.store().pool)
    .await
    .unwrap();
}

/// A limit the owner sets now is his own, not one the chat joined with.
async fn joined_long_ago(lab: &Lab) {
    sqlx::query("UPDATE ledger_enrollments SET enrolled_ms=1")
        .execute(&lab.store().pool)
        .await
        .unwrap();
}

async fn setup(lab: &Lab, cap: u8) -> (LedgerGoalId, LedgerTaskId) {
    lab.store()
        .set_task_center_goals(lab.case.browser(), lab.case.owner(), &lab.c, true)
        .await
        .unwrap();
    let goal = lab
        .owner(
            "continuous-goal",
            LedgerCommand::GoalSet(GoalSet {
                target: GoalSetTarget::Create {
                    conversation_id: lab.c.clone(),
                },
                position: None,
                tell_thread: false,
                fields: GoalFields {
                    title: "Synthetic comparison".into(),
                    objective: "Verify which synthetic dataset is suitable.".into(),
                    status: GoalStatus::Active,
                    progress: None,
                    next_step: None,
                },
            }),
        )
        .await
        .unwrap()
        .goal
        .unwrap()
        .id;
    let task = lab
        .owner(
            "standing-task",
            LedgerCommand::TaskOwnerCreate(TaskOwnerCreate {
                conversation_id: lab.c.clone(),
                title: "Compare synthetic datasets".into(),
                done_when: "Record the reproducible evaluation.".into(),
                due_ms: None,
                goal_id: Some(goal),
                source_message_ids: Vec::new(),
                origin: TaskLinkOrigin::Owner,
                start_now: true,
            }),
        )
        .await
        .unwrap()
        .task
        .unwrap()
        .id;
    let cmd = policy(goal, task, 0, cap);
    assert_eq!(
        lab.agent("forbidden-opt-in", cmd.clone()).await,
        Err(ResourceError::Unauthorized)
    );
    lab.owner("opt-in", cmd).await.unwrap();
    (goal, task)
}

fn policy(goal: LedgerGoalId, task: LedgerTaskId, revision: i64, cap: u8) -> LedgerCommand {
    LedgerCommand::ContinuousGoalPolicy(ContinuousGoalPolicy {
        goal_id: goal,
        task_id: task,
        expected_goal_revision: 1,
        expected_policy_revision: revision,
        max_wakes: cap,
    })
}

async fn evidence(
    lab: &Lab,
    goal: LedgerGoalId,
    task: LedgerTaskId,
    key: &str,
) -> ContinuousGoalResult {
    let checkpoint = lab
        .agent(
            &format!("{key}-checkpoint"),
            LedgerCommand::TaskCheckpoint(TaskCheckpoint {
                task_id: task,
                expected_revision: None,
                checkpoint: format!("Synthetic result {key}: first dataset failed validation"),
                next_step: Some("Review alternative datasets".into()),
            }),
        )
        .await
        .unwrap();
    let marked = lab
        .agent(
            &format!("{key}-evidence"),
            LedgerCommand::WorkProgressRecord(WorkProgressRecord {
                subject: WorkSubject::Task { id: task },
                expected_revision: checkpoint.task.unwrap().revision,
                progress_kind: ProgressKind::Checkpoint,
                summary: "First synthetic dataset failed validation".into(),
                evidence: EvidenceInput {
                    kind: WorkEvidenceKind::Receipt,
                    source_id: checkpoint.event_sequence.to_string(),
                    source_ms: now_ms(),
                    verification: Verification::Reported,
                    reason: "Exact synthetic checkpoint".into(),
                },
            }),
        )
        .await
        .unwrap();
    let marked = marked.work.unwrap();
    ContinuousGoalResult {
        goal_id: goal,
        expected_goal_revision: 1,
        expected_task_revision: marked.revision,
        expected_policy_revision: 1,
        evidence_id: marked.evidence_id.unwrap(),
        outcome: IterationOutcome::Negative,
        iteration: IterationAudit {
            kind: IterationKind::OutcomeDelta,
            outcome_metric: Some(format!("Observed result {key}")),
            priorities: None,
            attempted_action: None,
            action_authority: Vec::new(),
        },
    }
}

async fn verified_evidence(
    lab: &Lab,
    goal: LedgerGoalId,
    task: LedgerTaskId,
    key: &str,
) -> ContinuousGoalResult {
    let mark = outcome_mark(lab, task, key).await;
    ContinuousGoalResult {
        goal_id: goal,
        expected_goal_revision: 1,
        expected_task_revision: mark.revision,
        expected_policy_revision: 1,
        evidence_id: mark.evidence_id.unwrap(),
        outcome: IterationOutcome::Progress,
        iteration: IterationAudit {
            kind: IterationKind::OutcomeDelta,
            outcome_metric: Some(format!("Verified deliverable for {key}")),
            ..IterationAudit::default()
        },
    }
}

async fn outcome_mark(lab: &Lab, task: LedgerTaskId, key: &str) -> WorkRevision {
    deliverable_mark(lab, &lab.c, &lab.grant, task, key).await
}

async fn deliverable_mark(
    lab: &Lab,
    conversation: &ConversationId,
    grant: &str,
    task: LedgerTaskId,
    key: &str,
) -> WorkRevision {
    let deliverable = format!("{key}-deliverable");
    let source = lab
        .store()
        .ledger_agent_command(
            grant,
            conversation,
            &env(
                &deliverable,
                LedgerCommand::TaskCreate(create(&deliverable)),
            ),
        )
        .await
        .unwrap()
        .task
        .unwrap()
        .id;
    let completed = lab
        .store()
        .ledger_agent_command(
            grant,
            conversation,
            &env(&format!("{key}-complete"), complete(source)),
        )
        .await
        .unwrap();
    lab.owner(
        &format!("{key}-verify"),
        LedgerCommand::WorkProgressRecord(WorkProgressRecord {
            subject: WorkSubject::Task { id: task },
            expected_revision: lab.detail(task).await.task.revision,
            progress_kind: ProgressKind::Deliverable,
            summary: "The synthetic check report is complete.".into(),
            evidence: EvidenceInput {
                kind: WorkEvidenceKind::Task,
                source_id: source.to_string(),
                source_ms: now_ms(),
                verification: Verification::Verified {
                    receipt: EvidenceReceipt::LedgerEvent {
                        sequence: completed.event_sequence,
                    },
                },
                reason: "The completion receipt records the synthetic report.".into(),
            },
        }),
    )
    .await
    .unwrap()
    .work
    .unwrap()
}

fn next(result: &ContinuousGoalResult) -> LedgerCommand {
    LedgerCommand::ContinuousGoalDecide(ContinuousGoalDecide {
        goal_id: result.goal_id,
        evidence_id: result.evidence_id,
        decision: IterationDecision::Continue {
            action: "Validate the clean synthetic dataset".into(),
            reason: "Its manifest meets the input requirements".into(),
            alternatives: vec![RejectedAlternative {
                action: "Reuse the first sample".into(),
                reason: "Its checksum failed".into(),
            }],
        },
    })
}

#[tokio::test]
async fn continuous_negative_result_reaches_one_new_run_with_a_distinct_action() {
    let lab = Lab::new().await;
    let (goal, task) = setup(&lab, 2).await;
    let result = evidence(&lab, goal, task, "failed-sample").await;
    let mut invalid = result.clone();
    invalid.evidence_id = Uuid::new_v4();
    assert_eq!(
        lab.agent(
            "unknown-evidence",
            LedgerCommand::ContinuousGoalResult(invalid)
        )
        .await,
        Err(ResourceError::Conflict(
            "continuous_result_requires_checkpoint_evidence"
        )),
    );
    let command = LedgerCommand::ContinuousGoalResult(result.clone());
    let (a, b) = tokio::join!(
        lab.agent("result", command.clone()),
        lab.agent("result", command)
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_ne!(a.duplicate, b.duplicate);
    assert_eq!(
        lab.agent(
            "another-result-command",
            LedgerCommand::ContinuousGoalResult(result.clone())
        )
        .await
        .unwrap()
        .note
        .as_deref(),
        Some("continuous_result_already_recorded")
    );
    assert!(lab.count(ROLLBACK_0127_CHECK).await > 0);
    assert_eq!(
        lab.agent(
            "unverified-completion",
            LedgerCommand::ContinuousGoalDecide(ContinuousGoalDecide {
                goal_id: goal,
                evidence_id: result.evidence_id,
                decision: IterationDecision::Complete {
                    expected_goal_revision: 1
                },
            })
        )
        .await,
        Err(ResourceError::Conflict(
            "ledger_turn_goal_completion_unverified"
        ))
    );
    let planned = lab.agent("select", next(&result)).await.unwrap();
    assert!(planned.applied);
    let continuation = planned.system_continuation.unwrap().id;
    lab.case.finish_turn(&lab.c, "finish-score").await;
    let supervisor = lab
        .store()
        .authorize_timer_supervisor(lab.case.token())
        .await
        .unwrap();
    assert_eq!(day_pass(&supervisor, false).await.unwrap().admitted, 1);
    supervisor.retire_timer_supervisor().await.unwrap();

    let reopened = crate::Store::open(&lab.case.database()).await.unwrap();
    let supervisor = reopened
        .authorize_timer_supervisor(lab.case.token())
        .await
        .unwrap();
    assert_eq!(day_pass(&supervisor, false).await.unwrap().admitted, 0);
    supervisor.retire_timer_supervisor().await.unwrap();
    reopened.close().await;

    let input_id: String =
        sqlx::query_scalar("SELECT message_id FROM ledger_system_continuations WHERE id=?")
            .bind(continuation.to_string())
            .fetch_one(&lab.store().pool)
            .await
            .unwrap();
    let text: String = sqlx::query_scalar("SELECT text FROM messages WHERE id=?")
        .bind(&input_id)
        .fetch_one(&lab.store().pool)
        .await
        .unwrap();
    assert!(text.contains("Validate the clean synthetic dataset"));
    let queued_page = lab
        .store()
        .task_center_goals(lab.case.browser(), lab.case.owner(), &lab.c)
        .await
        .unwrap();
    let queued = queued_page.goals[0]
        .continuous
        .as_ref()
        .unwrap()
        .latest
        .as_ref()
        .unwrap();
    assert_eq!(queued.continuation_state.as_deref(), Some("queued"));
    assert_eq!(queued.run_id, None);
    assert_eq!(queued.run_state, None);
    lab.case
        .run_queued_turn(&lab.c, "automatic-successor")
        .await;
    let (run, input) = lab.case.running_run(&lab.c).await;
    assert_ne!(run, lab.run);
    assert_eq!(input.to_string(), input_id);
    assert_eq!(
        lab.count("SELECT count(*) FROM ledger_goal_iterations")
            .await,
        1
    );
    let before = lab.count("SELECT count(*) FROM ledger_events").await;
    let snapshot = lab
        .store()
        .ledger_agent_snapshot(&lab.grant, &lab.c)
        .await
        .unwrap();
    let status = snapshot
        .goals
        .iter()
        .find(|row| row.id == goal)
        .unwrap()
        .continuous
        .as_ref()
        .unwrap();
    let latest = status.latest.as_ref().unwrap();
    assert_eq!(latest.evidence_id, result.evidence_id);
    assert_eq!(latest.continuation_id, Some(continuation));
    assert_eq!(latest.run_id, Some(run));
    assert_eq!(latest.continuation_state.as_deref(), Some("started"));
    assert_eq!(latest.run_state.as_deref(), Some("starting"));
    let stored_state: String =
        sqlx::query_scalar("SELECT state FROM ledger_continuations WHERE id=?")
            .bind(continuation.to_string())
            .fetch_one(&lab.store().pool)
            .await
            .unwrap();
    assert_eq!(stored_state, "queued");
    assert_eq!(
        before,
        lab.count("SELECT count(*) FROM ledger_events").await
    );
    // The new run can report its own result immediately, even before the
    // asynchronous observer updates the ledger's queue marker.
    let next_result = verified_evidence(&lab, goal, task, "clean-sample").await;
    assert!(
        lab.agent(
            "second-result",
            LedgerCommand::ContinuousGoalResult(next_result.clone())
        )
        .await
        .unwrap()
        .applied
    );
    assert!(
        lab.agent("another-selection", next(&next_result))
            .await
            .unwrap()
            .applied
    );
    lab.finish().await;
}

#[tokio::test]
async fn recovery_waits_for_temporary_limits_and_plans_once_after_they_clear() {
    let lab = Lab::new().await;
    let (goal, task) = setup(&lab, 2).await;
    let result = evidence(&lab, goal, task, "failed").await;
    lab.agent("result", LedgerCommand::ContinuousGoalResult(result))
        .await
        .unwrap();
    joined_long_ago(&lab).await;
    let disabled = LedgerSystemLimits {
        per_hour: 0,
        ..LedgerSystemLimits::DEFAULT
    };
    lab.store()
        .set_ledger_system_limits(
            lab.case.browser(),
            lab.case.owner(),
            &lab.c,
            Some(&disabled),
        )
        .await
        .unwrap();
    lab.case.finish_turn(&lab.c, "await-recovery").await;
    let supervisor = lab
        .store()
        .authorize_timer_supervisor(lab.case.token())
        .await
        .unwrap();
    let tick = day_pass(&supervisor, false).await.unwrap();
    assert_eq!((tick.recovered, tick.admitted), (0, 0));
    assert_eq!(
        lab.count("SELECT count(*) FROM ledger_goal_iterations WHERE recovery_hold IS NOT NULL")
            .await,
        0
    );
    lab.store()
        .set_ledger_system_limits(lab.case.browser(), lab.case.owner(), &lab.c, None)
        .await
        .unwrap();
    let tick = day_pass(&supervisor, false).await.unwrap();
    assert_eq!((tick.recovered, tick.admitted), (1, 1));
    let tick = day_pass(&supervisor, false).await.unwrap();
    assert_eq!((tick.recovered, tick.admitted), (0, 0));
    supervisor.retire_timer_supervisor().await.unwrap();
    lab.finish().await;
}

#[tokio::test]
async fn execution_without_an_iteration_result_recovers_planning_without_replay() {
    let lab = Lab::new().await;
    let (goal, task) = setup(&lab, 2).await;
    let result = verified_evidence(&lab, goal, task, "failed").await;
    lab.agent(
        "result",
        LedgerCommand::ContinuousGoalResult(result.clone()),
    )
    .await
    .unwrap();
    lab.agent("select", next(&result)).await.unwrap();
    lab.case.finish_turn(&lab.c, "decision-recorded").await;
    let supervisor = lab
        .store()
        .authorize_timer_supervisor(lab.case.token())
        .await
        .unwrap();
    assert_eq!(day_pass(&supervisor, false).await.unwrap().admitted, 1);
    supervisor.retire_timer_supervisor().await.unwrap();

    lab.case.run_queued_turn(&lab.c, "missing-result").await;
    lab.store().ledger_observe(5).await.unwrap();
    lab.case
        .finish_turn(&lab.c, "report-without-iteration")
        .await;
    let page = lab
        .store()
        .task_center_goals(lab.case.browser(), lab.case.owner(), &lab.c)
        .await
        .unwrap();
    let continuous = page.goals[0].continuous.as_ref().unwrap();
    assert_eq!(
        continuous.hold.as_deref(),
        Some("continuous_execution_result_missing")
    );
    let supervisor = lab
        .store()
        .authorize_timer_supervisor(lab.case.token())
        .await
        .unwrap();
    // The planning turn is a session too, and today's was used.
    let tick = day_pass(&supervisor, false).await.unwrap();
    assert_eq!((tick.recovered, tick.admitted), (1, 0));
    next_day(&lab).await;
    assert_eq!(day_pass(&supervisor, false).await.unwrap().admitted, 1);
    assert_eq!(lab.count("SELECT count(*) FROM ledger_goal_iterations WHERE planning_id IS NOT NULL AND execution_id IS NULL").await, 1);
    supervisor.retire_timer_supervisor().await.unwrap();
    lab.finish().await;
}

#[tokio::test]
async fn continuous_picker_lists_only_active_owner_standing_tasks() {
    let lab = Lab::new().await;
    let (goal, eligible) = setup(&lab, 2).await;
    let planned = lab
        .owner(
            "planned",
            LedgerCommand::TaskOwnerCreate(TaskOwnerCreate {
                conversation_id: lab.c.clone(),
                title: "Future synthetic work".into(),
                done_when: "Verify future work.".into(),
                due_ms: None,
                goal_id: Some(goal),
                source_message_ids: Vec::new(),
                origin: TaskLinkOrigin::Owner,
                start_now: false,
            }),
        )
        .await
        .unwrap()
        .task
        .unwrap()
        .id;
    let page = lab
        .store()
        .task_center_goals(lab.case.browser(), lab.case.owner(), &lab.c)
        .await
        .unwrap();
    assert!(page.goals[0].state.linked_task_ids.contains(&planned));
    assert_eq!(page.goals[0].continuous_task_options, [eligible]);
    lab.finish().await;
}

#[path = "tests_continuous/admission.rs"]
mod admission;
#[path = "tests_continuous/approval.rs"]
mod approval;
#[path = "tests_continuous/audit.rs"]
mod audit;
#[path = "tests_continuous/budgets.rs"]
mod budgets;
#[path = "tests_continuous/effectiveness.rs"]
mod effectiveness;
#[path = "tests_continuous/lifecycle.rs"]
mod lifecycle;
#[path = "tests_continuous/mandate.rs"]
mod mandate;
#[path = "tests_continuous/no_progress_pin.rs"]
mod no_progress_pin;
#[path = "tests_continuous/outcomes.rs"]
mod outcomes;
#[path = "tests_continuous/resource_limits.rs"]
mod resource_limits;
#[path = "tests_continuous/sessions.rs"]
mod sessions;
#[path = "tests_continuous/settling.rs"]
mod settling;
#[path = "tests_continuous/stale_evidence.rs"]
mod stale_evidence;
