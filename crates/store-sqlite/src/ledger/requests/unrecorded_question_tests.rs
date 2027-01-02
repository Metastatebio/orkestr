use super::staged_question::tests::task_with_goal;
use super::*;
use crate::ledger::tests_fixture::*;
use crate::timers::zoned;
use orkestr_v2_contracts::InputAuthor;

fn question(task: LedgerTaskId) -> RequestOpen {
    RequestOpen {
        context: Some("Either format works for the test.".into()),
        ..ask("late", Some(task))
    }
}

async fn stage(lab: &Lab, id: &str, task: LedgerTaskId) -> StagedQuestion {
    let command = LedgerCommand::RequestStage(question(task));
    let receipt = lab.agent(id, command).await.unwrap();
    *receipt.staged_question.unwrap()
}

fn line(stage: &StagedQuestion) -> String {
    format!("{} {}", request_ref(stage.number), stage.draft.question)
}

/// The agent's own read, where the helper finds the repair.
async fn unpublished(lab: &Lab) -> Option<UnpublishedQuestion> {
    let snapshot = lab.store().ledger_agent_snapshot(&lab.grant, &lab.c).await;
    let questions = snapshot
        .unwrap()
        .current_work
        .unwrap()
        .unpublished_questions;
    questions.into_iter().next()
}

async fn goal(lab: &Lab, status: &str) {
    sqlx::query("UPDATE ledger_goals SET revision=revision+1,state=json_set(state,'$.status',?)")
        .bind(status)
        .execute(&lab.store().pool)
        .await
        .unwrap();
}

/// A question that was asked while its goal was paused, so not recorded.
async fn asked_but_not_recorded(lab: &Lab) -> (LedgerTaskId, StagedQuestion) {
    let task = task_with_goal(lab).await;
    let stage = stage(lab, "stage", task).await;
    goal(lab, "paused").await;
    let answer = format!("The draft is ready.\n\n{}\n\nMore context", line(&stage));
    lab.case
        .finish_turn_with_parts(&lab.c, "turn-1", &[&answer])
        .await;
    assert_eq!(lab.count("SELECT count(*) FROM ledger_requests").await, 0);
    goal(lab, "active").await;
    (task, stage)
}

#[tokio::test]
async fn a_question_recorded_late_keeps_its_number_and_is_in_the_daily_list() {
    let lab = Lab::new().await;
    let (task, stage) = asked_but_not_recorded(&lab).await;
    lab.message("check", "Nightly check", Some(InputAuthor::V1Agent))
        .await;
    let turn = lab.case.dispatch_next(&lab.c, "turn-2").await;
    let told = turn.work_context().snapshot.clone().unwrap();
    let told = &told.current_work.unwrap().unpublished_questions[0];
    let notice = told.notice.as_deref().unwrap();
    assert!(notice.contains(&format!("request-record {}", request_ref(stage.number))));
    assert_eq!(
        told.repair, None,
        "the turn text does not carry the content"
    );

    // Its task changes too before the question is recorded.
    let checkpoint = LedgerCommand::TaskCheckpoint(TaskCheckpoint {
        task_id: task,
        expected_revision: None,
        checkpoint: "The draft is ready".into(),
        next_step: None,
    });
    lab.agent("checkpoint", checkpoint).await.unwrap();
    let repair = unpublished(&lab).await.unwrap().repair.unwrap();
    let command = LedgerCommand::RequestPublish(*repair);
    let recorded = lab.agent("record", command.clone()).await.unwrap();
    assert!(recorded.applied);
    let request = recorded.request.unwrap();
    assert_eq!(
        (request.id, request.short_ref),
        (stage.id, request_ref(stage.number))
    );
    assert!(!lab.agent("again", command).await.unwrap().applied);
    for (table, rows) in [
        ("ledger_requests", 1),
        ("ledger_request_sources", 1),
        ("ledger_responses", 0),
        ("conversation_posts", 0),
    ] {
        let sql = format!("SELECT count(*) FROM {table}");
        assert_eq!(lab.count(&sql).await, rows, "{table}");
    }
    assert!(unpublished(&lab).await.is_none());

    let needs = lab
        .store()
        .ledger_needs_you(lab.case.browser(), lab.case.owner())
        .await
        .unwrap();
    assert_eq!(needs.items.len(), 1);
    assert_eq!(needs.items[0].request.id, stage.id);
    let setting = WeeklyOverview {
        conversation: lab.c.clone(),
        timezone: "Europe/Berlin".into(),
        weekday: 1,
        minute_of_day: 480,
    };
    let evening = zoned::next(&setting.timezone, None, 18 * 60, now_ms()).unwrap();
    let mut c = lab.store().pool.acquire().await.unwrap();
    let link = "https://example.test/list";
    let list = draft_needs_you(&mut c, lab.case.owner(), &setting, link, evening).await;
    let list = list.unwrap().unwrap().1;
    assert!(list.contains(&stage.draft.question), "{list}");
    drop(c);
    lab.finish().await;
}

#[tokio::test]
async fn nothing_is_recorded_after_the_owner_wrote() {
    let lab = Lab::new().await;
    let (task, stage) = asked_but_not_recorded(&lab).await;
    lab.message("answer", "Either is fine", Some(InputAuthor::Owner))
        .await;
    lab.case.dispatch_next(&lab.c, "turn-2").await;
    let source: String =
        sqlx::query_scalar("SELECT completion_event_id FROM production_acceptances WHERE run_id=?")
            .bind(stage.run_id.to_string())
            .fetch_one(&lab.store().pool)
            .await
            .unwrap();
    let record = LedgerCommand::RequestPublish(RequestPublish {
        request: stage.draft.clone(),
        source: Some(RequestSourceRef {
            kind: RequestSourceKind::Result,
            id: source.parse().unwrap(),
        }),
    });
    assert!(matches!(
        lab.agent("record", record).await,
        Err(ResourceError::Conflict("ledger_question_owner_wrote_since"))
    ));
    assert_eq!(lab.count("SELECT count(*) FROM ledger_requests").await, 0);

    // His message started this turn, which is told once to look at it.
    let told = unpublished(&lab).await.unwrap();
    assert_eq!(told.repair, None);
    assert!(told.notice.unwrap().contains("If the owner has answered"));
    lab.case.finish_turn(&lab.c, "turn-2").await;
    lab.message("later", "Another matter", Some(InputAuthor::Owner))
        .await;
    lab.case.dispatch_next(&lab.c, "turn-3").await;
    assert_eq!(unpublished(&lab).await.unwrap().notice, None);

    // Asked again, it is the same question with the same number.
    let again = self::stage(&lab, "stage-again", task).await;
    assert_eq!((again.id, again.number), (stage.id, stage.number));
    lab.case
        .finish_turn_with_parts(&lab.c, "turn-3", &[&format!("Intro\n{}", line(&again))])
        .await;
    assert_eq!(lab.count("SELECT count(*) FROM ledger_requests").await, 1);
    lab.finish().await;
}

#[tokio::test]
async fn a_question_in_code_or_a_quote_opens_nothing_and_has_no_repair() {
    for mark in ["> ", "    "] {
        let lab = Lab::new().await;
        let task = task_with_goal(&lab).await;
        let stage = stage(&lab, "stage", task).await;
        let answer = format!("Earlier answer:\n\n{mark}{}", line(&stage));
        lab.case
            .finish_turn_with_parts(&lab.c, "turn-1", &[&answer])
            .await;
        lab.message("check", "Nightly check", Some(InputAuthor::V1Agent))
            .await;
        lab.case.dispatch_next(&lab.c, "turn-2").await;
        assert_eq!(lab.count("SELECT count(*) FROM ledger_requests").await, 0);
        let told = unpublished(&lab).await.unwrap();
        assert_eq!(told.repair, None);
        assert!(told.notice.unwrap().contains("outside code and quotes"));
        lab.finish().await;
    }
}
