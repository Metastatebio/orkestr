use super::*;
use orkestr_v2_contracts::task_center::{GoalListQuery, GoalThreadFilter, TaskListQuery};
use std::collections::BTreeSet;

#[path = "links/backfill.rs"]
mod backfill;

async fn authored(lab: &Lab, key: &str) -> GoalRef {
    lab.owner(
        key,
        LedgerCommand::GoalSet(GoalSet {
            target: GoalSetTarget::Create {
                conversation_id: lab.c.clone(),
            },
            position: None,
            tell_thread: false,
            fields: GoalFields {
                title: format!("Synthetic goal {key}"),
                objective: "Verify the recorded sample.".into(),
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
}

async fn assign(lab: &Lab, key: &str, task: LedgerTaskId, goal: Option<LedgerGoalId>) {
    let revision = lab.detail(task).await.task.revision;
    lab.owner(
        key,
        LedgerCommand::TaskSetGoal(TaskSetGoal {
            task_id: task,
            expected_revision: revision,
            goal_id: goal,
        }),
    )
    .await
    .unwrap();
}

async fn write_legacy_list(lab: &Lab, goal: LedgerGoalId, tasks: &[LedgerTaskId]) {
    sqlx::query(
        "UPDATE ledger_goals SET state=json_set(state,'$.linked_task_ids',json(?)) WHERE id=?",
    )
    .bind(serde_json::to_string(tasks).unwrap())
    .bind(goal.to_string())
    .execute(&lab.store().pool)
    .await
    .unwrap();
}

async fn assert_views(lab: &Lab, goal: LedgerGoalId, expected: &[LedgerTaskId]) {
    let snapshot = lab
        .store()
        .ledger_agent_snapshot(&lab.grant, &lab.c)
        .await
        .unwrap();
    let projected = snapshot.goals.iter().find(|row| row.id == goal).unwrap();
    assert_eq!(projected.state.linked_task_ids, expected);
    let current = snapshot.current_work.as_ref().unwrap();
    assert_eq!(current.state, CurrentWorkState::Available);
    for id in expected {
        assert!(current.tasks.iter().any(|task| task.id == *id));
    }
    for task in &current.tasks {
        assert_eq!(task.goal_id == Some(goal), expected.contains(&task.id));
    }
    let local = page(lab).await;
    assert_eq!(
        local
            .goals
            .iter()
            .find(|row| row.id == goal)
            .unwrap()
            .state
            .linked_task_ids,
        expected,
    );
    let panel = lab
        .store()
        .task_center_conversation_tasks(
            lab.case.browser(),
            lab.case.owner(),
            &lab.c,
            &TaskListQuery::default(),
        )
        .await
        .unwrap();
    assert!(!panel.truncated);
    let group = panel
        .groups
        .iter()
        .find(|row| row.goal_id == Some(goal))
        .unwrap();
    assert!(group.tasks.iter().all(|task| task.goal_id == Some(goal)));
    assert_eq!(
        group
            .tasks
            .iter()
            .map(|task| task.task_id)
            .collect::<BTreeSet<_>>(),
        expected.iter().copied().collect(),
    );
    let threads = lab
        .store()
        .task_center_threads(
            lab.case.browser(),
            lab.case.owner(),
            &ThreadListQuery {
                goals: Some(GoalThreadFilter::WithGoals),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let thread = threads
        .rows
        .iter()
        .find(|row| row.conversation.id == lab.c)
        .unwrap();
    assert_eq!(thread.goals, local.goals);
    let global = lab
        .store()
        .task_center_goals_all(
            lab.case.browser(),
            lab.case.owner(),
            &GoalListQuery::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        global
            .rows
            .iter()
            .find(|row| row.goal.id == goal)
            .unwrap()
            .goal
            .state
            .linked_task_ids,
        expected,
    );
}

#[tokio::test]
async fn goal_projection_matches_task_assignments_without_mutating_authored_state() {
    let lab = Lab::new().await;
    enabled(&lab, true).await.unwrap();
    let goal = authored(&lab, "linked").await;
    let first = lab.task("first").await;
    let second = lab.task("second").await;
    let third = lab.task("third").await;
    assert!(matches!(
        lab.agent(
            "agent-cannot-list-owner-goal-tasks",
            update(goal.id, json!({"linked_task_ids": [first]})),
        )
        .await,
        Err(ResourceError::Conflict("ledger_goal_owner_authored"))
    ));
    for (key, task) in [
        ("link-third", third),
        ("link-first", first),
        ("link-second", second),
    ] {
        assign(&lab, key, task, Some(goal.id)).await;
    }
    let stored = sqlx::query_as::<_, (String, i64, String, Option<String>)>(
        "SELECT state,revision,last_actor,last_agent_run_id FROM ledger_goals WHERE id=?",
    )
    .bind(goal.id.to_string())
    .fetch_one(&lab.store().pool)
    .await
    .unwrap();
    assert!(serde_json::from_str::<GoalState>(&stored.0)
        .unwrap()
        .linked_task_ids
        .is_empty());
    let events = lab.count("SELECT count(*) FROM ledger_goal_events").await;
    assert_views(&lab, goal.id, &[first, second, third]).await;
    assert_eq!(
        sqlx::query_as::<_, (String, i64, String, Option<String>)>(
            "SELECT state,revision,last_actor,last_agent_run_id FROM ledger_goals WHERE id=?",
        )
        .bind(goal.id.to_string())
        .fetch_one(&lab.store().pool)
        .await
        .unwrap(),
        stored,
    );
    assert_eq!(
        lab.count("SELECT count(*) FROM ledger_goal_events").await,
        events
    );
    assert!(matches!(
        lab.agent(
            "agent-cannot-unlink-owner",
            LedgerCommand::TaskSetGoal(TaskSetGoal {
                task_id: first,
                expected_revision: lab.detail(first).await.task.revision,
                goal_id: None,
            }),
        )
        .await,
        Err(ResourceError::Unauthorized)
    ));
    lab.owner(
        "pause-linked-task",
        control(second, TaskControlOp::Pause, None),
    )
    .await
    .unwrap();
    let projected = page(&lab).await.goals.remove(0);
    assert_eq!(projected.state.status, GoalStatus::Paused);
    assert_eq!(projected.recorded.unwrap().status, GoalStatus::Active);
    assert_eq!(projected.revision, goal.revision);
    assert_views(&lab, goal.id, &[first, second, third]).await;
    lab.finish().await;
}

#[tokio::test]
async fn the_agent_links_its_tasks_to_a_goal_of_the_owner() {
    let lab = Lab::new().await;
    let goal = authored(&lab, "agreed").await;
    let task = lab.task("step").await;
    let link = |revision, id| {
        LedgerCommand::TaskSetGoal(TaskSetGoal {
            task_id: task,
            expected_revision: revision,
            goal_id: Some(id),
        })
    };
    let revision = lab.detail(task).await.task.revision;
    assert!(matches!(
        lab.agent("unknown-goal", link(revision, LedgerGoalId(Uuid::new_v4())))
            .await,
        Err(ResourceError::NotFound)
    ));
    lab.agent("link", link(revision, goal.id)).await.unwrap();
    assert_views(&lab, goal.id, &[task]).await;
    // An instruction of the owner that Core checked keeps the link in place.
    sqlx::query(
        "INSERT INTO ledger_work_authority_sources(owner_id,conversation_id,task_id,goal_id,message_id)
         VALUES(?,?,?,?,?)",
    )
    .bind(lab.case.owner().to_string())
    .bind(lab.c.to_string())
    .bind(task.to_string())
    .bind(goal.id.to_string())
    .bind(lab.input.to_string())
    .execute(&lab.store().pool)
    .await
    .unwrap();
    let revision = lab.detail(task).await.task.revision;
    let detach = LedgerCommand::TaskSetGoal(TaskSetGoal {
        task_id: task,
        expected_revision: revision,
        goal_id: None,
    });
    assert!(matches!(
        lab.agent("detach-mandate", detach).await,
        Err(ResourceError::Unauthorized)
    ));
    sqlx::query("DELETE FROM ledger_work_authority_sources")
        .execute(&lab.store().pool)
        .await
        .unwrap();
    // Pausing a task that the owner did not link does not pause the goal.
    lab.owner("pause-step", control(task, TaskControlOp::Pause, None))
        .await
        .unwrap();
    assert_eq!(page(&lab).await.goals[0].state.status, GoalStatus::Active);
    // The owner confirms the link: now it is his, and the agent cannot move it.
    assign(&lab, "owner-confirms", task, Some(goal.id)).await;
    let revision = lab.detail(task).await.task.revision;
    assert!(matches!(
        lab.agent(
            "agent-unlinks",
            LedgerCommand::TaskSetGoal(TaskSetGoal {
                task_id: task,
                expected_revision: revision,
                goal_id: None,
            })
        )
        .await,
        Err(ResourceError::Unauthorized)
    ));
    assert_no_work(&lab).await;
    lab.finish().await;
}

#[tokio::test]
async fn the_agent_sets_target_and_date_without_goal_tracking() {
    let lab = Lab::new().await;
    let id = LedgerGoalId(Uuid::new_v4());
    lab.agent(
        "own-goal",
        update(
            id,
            json!({"title":"Synthetic goal","status":"active","target":"50 per week","due":"2027-01-31"}),
        ),
    )
    .await
    .unwrap();
    let agreed = authored(&lab, "agreed").await;
    lab.agent(
        "aim-agreed",
        update(
            agreed.id,
            json!({"target":"One report","due":"2027-02-28","expected_revision":1}),
        ),
    )
    .await
    .unwrap();
    // A date changes only from the revision it was read at.
    for (key, revision) in [("no-revision", None), ("old-revision", Some(9))] {
        let stale = update(id, json!({"due":"", "expected_revision": revision}));
        assert!(matches!(
            lab.agent(key, stale).await,
            Err(ResourceError::Conflict("ledger_revision_conflict"))
        ));
    }
    let cleared = lab
        .agent(
            "clear-date",
            update(id, json!({"due":"","expected_revision":1})),
        )
        .await
        .unwrap();
    assert_eq!(cleared.goal_event_sequence, None);
    // A command that was under way does not bring the cleared date back.
    for (key, revision) in [("late-no-revision", None), ("late-revision", Some(1))] {
        let late = update(
            id,
            json!({"due":"2027-01-31", "expected_revision": revision}),
        );
        assert!(matches!(
            lab.agent(key, late).await,
            Err(ResourceError::Conflict("ledger_revision_conflict"))
        ));
    }
    // Progress together with a date: the receipt names the progress event.
    let both = lab
        .agent(
            "progress-and-date",
            update(
                id,
                json!({"due":"2027-03-31","progress":"Half done","expected_revision":2}),
            ),
        )
        .await
        .unwrap();
    assert_eq!(
        lab.count(&format!(
            "SELECT count(*) FROM ledger_goal_events WHERE event='goal.updated' AND sequence={}",
            both.goal_event_sequence.unwrap()
        ))
        .await,
        1
    );
    let goals = page(&lab).await.goals;
    let find = |id| goals.iter().find(|goal| goal.id == id).unwrap();
    assert_eq!(find(id).state.target.as_deref(), Some("50 per week"));
    assert_eq!(find(id).state.due.as_deref(), Some("2027-03-31"));
    assert_eq!(find(agreed.id).state.target.as_deref(), Some("One report"));
    assert_eq!(find(agreed.id).state.due.as_deref(), Some("2027-02-28"));
    assert!(matches!(
        lab.agent("bad-date", update(id, json!({"due":"tomorrow"})))
            .await,
        Err(ResourceError::Invalid)
    ));
    // Creation reports once; each new target or date is its own kind of event.
    for (event, count) in [("goal.updated", 2), ("goal.retargeted", 4)] {
        let events = format!("SELECT count(*) FROM ledger_goal_events WHERE event='{event}'");
        assert_eq!(lab.count(&events).await, count, "{event}");
    }
    assert_eq!(lab.count("SELECT count(*) FROM ledger_requests").await, 0);
    assert_no_work(&lab).await;
    lab.finish().await;
}

#[tokio::test]
async fn legacy_goal_lists_never_restore_reassigned_or_unlinked_owner_tasks() {
    let lab = Lab::new().await;
    enabled(&lab, true).await.unwrap();
    let task = lab.task("historical-link").await;
    let old = LedgerGoalId(Uuid::new_v4());
    lab.agent(
        "legacy-goal-report",
        update(
            old,
            json!({
                "title":"Synthetic historical goal", "status":"active",
            }),
        ),
    )
    .await
    .unwrap();
    write_legacy_list(&lab, old, &[task]).await;
    let new = authored(&lab, "new-owner-goal").await;
    assign(&lab, "owner-selects-old", task, Some(old)).await;
    assert_views(&lab, old, &[task]).await;
    assign(&lab, "owner-reassigns", task, Some(new.id)).await;
    assert_views(&lab, old, &[]).await;
    assert_views(&lab, new.id, &[task]).await;
    assign(&lab, "owner-unlinks", task, None).await;
    lab.owner(
        "pause-unlinked-task",
        control(task, TaskControlOp::Pause, None),
    )
    .await
    .unwrap();
    Store::open(&lab.case.database())
        .await
        .unwrap()
        .close()
        .await;
    assert_views(&lab, old, &[]).await;
    assert_views(&lab, new.id, &[]).await;
    let old_view = page(&lab)
        .await
        .goals
        .into_iter()
        .find(|goal| goal.id == old)
        .unwrap();
    assert_eq!(old_view.state.status, GoalStatus::Active);
    assert!(old_view.recorded.is_none());
    let stored: String = sqlx::query_scalar("SELECT state FROM ledger_goals WHERE id=?")
        .bind(old.to_string())
        .fetch_one(&lab.store().pool)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<GoalState>(&stored)
            .unwrap()
            .linked_task_ids,
        [task]
    );
    assert_eq!(lab.detail(task).await.task.control, TaskControl::Paused);
    lab.finish().await;
}

#[tokio::test]
async fn reported_goal_lists_warn_without_assigning_tasks_even_when_unchanged() {
    let lab = Lab::new().await;
    enabled(&lab, true).await.unwrap();
    let first = lab.task("reported-first").await;
    let second = lab.task("reported-second").await;
    let id = LedgerGoalId(Uuid::new_v4());
    let reported = update(
        id,
        json!({
            "title":"Synthetic reported membership", "linked_task_ids":[second, first],
        }),
    );
    let created = lab
        .agent("reported-members", reported.clone())
        .await
        .unwrap();
    assert!(created.applied);
    assert!(created.note.unwrap().contains("task.set_goal"));
    assert_eq!(
        lab.count("SELECT count(*) FROM ledger_task_goal_links")
            .await,
        0
    );
    let stored: String = sqlx::query_scalar("SELECT state FROM ledger_goals WHERE id=?")
        .bind(id.to_string())
        .fetch_one(&lab.store().pool)
        .await
        .unwrap();
    assert!(serde_json::from_str::<GoalState>(&stored)
        .unwrap()
        .linked_task_ids
        .is_empty());
    let unchanged = lab
        .agent("same-report-new-command", reported.clone())
        .await
        .unwrap();
    assert!(!unchanged.applied);
    assert!(unchanged.note.unwrap().contains("expected_revision"));
    assert_views(&lab, id, &[]).await;
    assign(&lab, "canonical-first", first, Some(id)).await;
    assign(&lab, "canonical-second", second, Some(id)).await;
    let matched = lab
        .agent("same-members-different-order", reported)
        .await
        .unwrap();
    assert!(!matched.applied);
    assert_eq!(matched.note.as_deref(), Some("unchanged"));
    assert_views(&lab, id, &[first, second]).await;
    lab.finish().await;
}

#[tokio::test]
async fn startup_backfill_preserves_existing_rows_and_does_not_repeat() {
    let lab = Lab::new().await;
    enabled(&lab, true).await.unwrap();
    let imported = lab.task("legacy-task").await;
    let assigned = lab.task("assigned-task").await;
    let legacy = LedgerGoalId(Uuid::new_v4());
    let current = LedgerGoalId(Uuid::new_v4());
    for (key, id) in [("legacy", legacy), ("current", current)] {
        lab.agent(key, update(id, json!({"title": key})))
            .await
            .unwrap();
    }
    sqlx::query("INSERT INTO ledger_task_goal_links VALUES(?,?,?,'owner',1)")
        .bind(lab.case.owner().to_string())
        .bind(assigned.to_string())
        .bind(current.to_string())
        .execute(&lab.store().pool)
        .await
        .unwrap();
    let legacy_ids = [imported, assigned, LedgerTaskId(Uuid::new_v4())];
    write_legacy_list(&lab, legacy, &legacy_ids).await;

    let read_links = || async {
        sqlx::query_as::<_, (String, String, String, i64)>(
            "SELECT task_id,goal_id,set_by,set_ms FROM ledger_task_goal_links ORDER BY task_id",
        )
        .fetch_all(&lab.store().pool)
        .await
        .unwrap()
    };
    let reopen = || async {
        Store::open(&lab.case.database())
            .await
            .unwrap()
            .close()
            .await
    };
    let before = read_links().await;
    reopen().await;
    let after = read_links().await;
    assert_eq!(after.len(), 2);
    assert!(after.contains(&before[0]));
    let row = after
        .iter()
        .find(|row| row.0 == imported.to_string())
        .unwrap();
    assert_eq!(row.1, legacy.to_string());
    assert_eq!(row.2, "agent");
    assert_views(&lab, legacy, &[imported]).await;
    assert_views(&lab, current, &[assigned]).await;

    reopen().await;
    assert_eq!(read_links().await, after);
    lab.agent(
        "progress",
        update(legacy, json!({"progress": "Checked the sample"})),
    )
    .await
    .unwrap();
    assign(&lab, "unlink", imported, None).await;
    reopen().await;
    assert_eq!(read_links().await, before);
    assert_views(&lab, legacy, &[]).await;
    let (state, migrated): (String, i64) = sqlx::query_as(
        "SELECT state,json_extract(state,'$.task_links_backfilled.migrated') FROM ledger_goals WHERE id=?",
    )
    .bind(legacy.to_string())
    .fetch_one(&lab.store().pool)
    .await
    .unwrap();
    assert_eq!(migrated, 1);
    assert_eq!(
        serde_json::from_str::<GoalState>(&state)
            .unwrap()
            .linked_task_ids,
        legacy_ids
    );
    lab.finish().await;
}

#[tokio::test]
async fn linked_task_pause_ranks_goal_after_active_goals_across_pages() {
    let lab = Lab::new().await;
    enabled(&lab, true).await.unwrap();
    let paused_goal = LedgerGoalId(Uuid::from_u128(1));
    let active_goal = LedgerGoalId(Uuid::from_u128(2));
    for (key, id) in [("paused", paused_goal), ("active", active_goal)] {
        lab.agent(key, update(id, json!({"title": key, "status": "active"})))
            .await
            .unwrap();
    }
    let task = lab.task("paused-task").await;
    assign(&lab, "link", task, Some(paused_goal)).await;
    lab.owner("pause", control(task, TaskControlOp::Pause, None))
        .await
        .unwrap();
    let (store, browser, owner) = (lab.store(), lab.case.browser(), lab.case.owner());
    let list = |query| async move {
        store
            .task_center_goals_all(browser, owner, &query)
            .await
            .unwrap()
    };
    let query = GoalListQuery {
        limit: Some(1),
        ..Default::default()
    };
    let first = list(query.clone()).await;
    assert_eq!(first.rows[0].goal.id, active_goal);
    assert!(first.next_cursor.is_some());
    let second = list(GoalListQuery {
        cursor: first.next_cursor,
        ..query
    })
    .await;
    assert!(second.next_cursor.is_none());
    let goal = &second.rows[0].goal;
    assert_eq!(goal.id, paused_goal);
    assert_eq!(goal.state.linked_task_ids, [task]);
    assert_eq!(goal.state.status, GoalStatus::Paused);
    assert_eq!(goal.recorded.as_ref().unwrap().status, GoalStatus::Active);
    lab.finish().await;
}
