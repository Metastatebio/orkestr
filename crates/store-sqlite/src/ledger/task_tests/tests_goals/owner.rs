use super::*;

fn owner_set(target: GoalSetTarget, objective: &str) -> LedgerCommand {
    LedgerCommand::GoalSet(GoalSet {
        target,
        position: None,
        tell_thread: false,
        fields: GoalFields {
            title: "Maintain sample coverage".into(),
            objective: objective.into(),
            status: GoalStatus::Active,
            progress: None,
            next_step: None,
        },
    })
}

#[tokio::test]
async fn goal_set_audits_owner_actions_and_supersedes_proposals_on_scope_edits() {
    let lab = Lab::new().await;
    let create = owner_set(
        GoalSetTarget::Create {
            conversation_id: lab.c.clone(),
        },
        "Two verified samples are available",
    );
    let first = lab.owner("set", create.clone()).await.unwrap();
    let id = first.goal.unwrap().id;
    assert!(lab.owner("set", create).await.unwrap().duplicate);
    enabled(&lab, true).await.unwrap();
    let pending = lab
        .agent("propose", proposal(id, "Add a third sample"))
        .await
        .unwrap()
        .request
        .unwrap();
    let edit = owner_set(
        GoalSetTarget::Edit {
            goal_id: id,
            expected_revision: 2,
        },
        "Two verified samples with receipts are available",
    );
    let edited = lab.owner("edit", edit).await.unwrap().goal.unwrap();
    assert_eq!(edited.revision, 3);
    let goal = page(&lab).await.goals.remove(0);
    assert!(goal.state.owner_authored);
    assert!(goal.pending_decision.is_none());
    assert_eq!(goal.latest_decision.unwrap().state, RequestState::Cancelled);
    let late = lab
        .owner("answer-old", respond(pending.id, 1, choose("approve")))
        .await
        .unwrap();
    assert!(!late.applied);
    assert_eq!(
        lab.count("SELECT count(*) FROM ledger_goal_events WHERE event='goal.set' AND actor='owner' AND agent_run_id IS NULL").await,
        2
    );
    let new = lab
        .agent(
            "new-proposal",
            proposal(id, "Publish two independently verified samples"),
        )
        .await
        .unwrap()
        .request
        .unwrap();
    let before = page(&lab).await.goals.remove(0);
    assert_ne!(
        before.state.objective.as_deref(),
        Some("Publish two independently verified samples")
    );
    lab.owner("approve-new", respond(new.id, 1, choose("approve")))
        .await
        .unwrap();
    let after = page(&lab).await.goals.remove(0);
    assert_eq!(
        after.state.objective.as_deref(),
        Some("Publish two independently verified samples")
    );
    assert!(after.state.owner_authored);
    lab.finish().await;
}

#[tokio::test]
async fn goals_keep_dense_priority_across_agent_adds_and_owner_moves() {
    let lab = Lab::new().await;
    let add = || GoalSetTarget::Create {
        conversation_id: lab.c.clone(),
    };
    let first = lab
        .owner("first", owner_set(add(), "First outcome"))
        .await
        .unwrap()
        .goal
        .unwrap()
        .id;
    enabled(&lab, true).await.unwrap();
    let agent_goal = LedgerGoalId(Uuid::new_v4());
    lab.agent(
        "agent-goal",
        update(agent_goal, json!({"title":"Sample audit"})),
    )
    .await
    .unwrap();
    let last = lab
        .owner("last", owner_set(add(), "Last outcome"))
        .await
        .unwrap()
        .goal
        .unwrap()
        .id;
    let positions = |goals: Vec<LedgerGoal>| {
        goals
            .into_iter()
            .map(|goal| (goal.id, goal.state.priority.unwrap()))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        positions(page(&lab).await.goals),
        [(first, 1), (agent_goal, 2), (last, 3)]
    );
    let LedgerCommand::GoalSet(mut main) = owner_set(
        GoalSetTarget::Edit {
            goal_id: last,
            expected_revision: 1,
        },
        "Last outcome",
    ) else {
        unreachable!()
    };
    main.position = Some(1);
    lab.owner("prioritize", LedgerCommand::GoalSet(main))
        .await
        .unwrap();
    let agent = lab
        .store()
        .ledger_agent_snapshot(&lab.grant, &lab.c)
        .await
        .unwrap();
    assert_eq!(
        positions(agent.goals),
        [(last, 1), (first, 2), (agent_goal, 3)]
    );
    let authored = page(&lab).await.goals;
    assert_eq!(
        authored
            .iter()
            .map(|goal| goal.revision)
            .collect::<Vec<_>>(),
        [2, 2, 2]
    );
    assert_eq!(
        lab.count("SELECT count(*) FROM ledger_goal_events WHERE event='goal.reordered'")
            .await,
        2
    );
    lab.finish().await;
}

#[tokio::test]
async fn goal_notice_is_delivered_once_by_the_next_existing_deep_turn() {
    let lab = Lab::new().await;
    lab.case.finish_turn(&lab.c, "turn-1").await;
    let LedgerCommand::GoalSet(mut create) = owner_set(
        GoalSetTarget::Create {
            conversation_id: lab.c.clone(),
        },
        "A durable result",
    ) else {
        unreachable!()
    };
    create.tell_thread = true;
    let pending_notice =
        "SELECT count(*) FROM ledger_goals WHERE json_extract(state, '$.notify_revision')=1";
    let inputs = lab.count("SELECT count(*) FROM messages").await;
    let runs = lab.count("SELECT count(*) FROM production_runs").await;
    lab.owner("mark", LedgerCommand::GoalSet(create))
        .await
        .unwrap();
    enabled(&lab, false).await.unwrap();
    assert_eq!(lab.count("SELECT count(*) FROM messages").await, inputs);
    assert_eq!(
        lab.count("SELECT count(*) FROM production_runs").await,
        runs
    );
    assert_eq!(lab.count(pending_notice).await, 1);
    lab.message(
        "goals-off",
        "Synthetic owner message",
        Some(orkestr_v2_contracts::InputAuthor::Owner),
    )
    .await;
    let off = lab.case.dispatch_next(&lab.c, "goals-off").await;
    assert!(!off.goals_enabled());
    assert!(!off.goal_notice());
    assert_eq!(lab.count(pending_notice).await, 1);

    enabled(&lab, true).await.unwrap();
    crate::ledger::tests_system_cut::system_input(&lab).await;
    lab.case.finish_turn(&lab.c, "goals-off").await;
    let dispatch = lab.case.dispatch_next(&lab.c, "system").await;
    assert!(
        dispatch
            .text()
            .starts_with(crate::ledger::tests_system_cut::SYSTEM_TEXT),
        "{}",
        dispatch.text()
    );
    assert!(dispatch.goals_enabled());
    assert!(dispatch.goal_notice());
    lab.case.finish_turn(&lab.c, "system").await;
    lab.message(
        "no-repeat",
        "Synthetic owner message",
        Some(orkestr_v2_contracts::InputAuthor::Owner),
    )
    .await;
    assert!(!lab
        .case
        .dispatch_next(&lab.c, "no-repeat")
        .await
        .goal_notice());
    lab.case.finish_turn(&lab.c, "no-repeat").await;
    assert_eq!(lab.count(pending_notice).await, 0);
    lab.finish().await;
}

#[tokio::test]
async fn owner_goal_limit_and_legacy_priorities_match_both_reads() {
    let lab = Lab::new().await;
    let add = GoalSetTarget::Create {
        conversation_id: lab.c.clone(),
    };
    for n in 0..GOALS_PER_CONVERSATION {
        let LedgerCommand::GoalSet(mut goal) = owner_set(add.clone(), "An outcome") else {
            unreachable!()
        };
        goal.fields.status = GoalStatus::Paused;
        lab.owner(&format!("create-{n}"), LedgerCommand::GoalSet(goal))
            .await
            .unwrap();
    }
    assert!(matches!(
        lab.owner("overflow", owner_set(add, "Another outcome"))
            .await,
        Err(ResourceError::Conflict("ledger_goal_limit"))
    ));
    sqlx::query("UPDATE ledger_goals SET state=json_remove(state,'$.priority')")
        .execute(&lab.store().pool)
        .await
        .unwrap();
    let thread = page(&lab).await;
    assert!(thread
        .goals
        .windows(2)
        .all(|pair| pair[0].id.0 < pair[1].id.0));
    let global = lab
        .store()
        .task_center_goals_all(
            lab.case.browser(),
            lab.case.owner(),
            &orkestr_v2_contracts::task_center::GoalListQuery::default(),
        )
        .await
        .unwrap();
    assert_eq!(global.total, GOALS_PER_CONVERSATION as u64);
    for (index, row) in global.rows.iter().enumerate() {
        assert_eq!(row.goal, thread.goals[index]);
        assert_eq!(row.goal.state.priority, Some(index as u32 + 1));
    }
    lab.finish().await;
}

#[tokio::test]
async fn a_fourth_open_goal_is_refused_and_a_chat_with_more_keeps_them() {
    let lab = Lab::new().await;
    enabled(&lab, true).await.unwrap();
    let full = Err(ResourceError::Conflict("ledger_goal_open_limit"));
    let add = GoalSetTarget::Create {
        conversation_id: lab.c.clone(),
    };
    let mut ids = Vec::new();
    for n in 0..OPEN_GOALS_MAX {
        let receipt = lab
            .owner(&format!("create-{n}"), owner_set(add.clone(), "An outcome"))
            .await
            .unwrap();
        ids.push(receipt.goal.unwrap().id);
    }
    let fourth = owner_set(add, "Another outcome");
    assert_eq!(lab.owner("fourth", fourth.clone()).await, full);
    let own = update(LedgerGoalId(Uuid::new_v4()), json!({"title": "Own goal"}));
    assert_eq!(lab.agent("own", own).await, full);
    // A failed goal counts too, and so does one whose linked task is paused.
    // WhatsApp shows both as active.
    let task = lab.task("step").await;
    let link = LedgerCommand::TaskSetGoal(TaskSetGoal {
        task_id: task,
        expected_revision: lab.detail(task).await.task.revision,
        goal_id: Some(ids[0]),
    });
    lab.owner("link", link).await.unwrap();
    lab.owner("pause-step", control(task, TaskControlOp::Pause, None))
        .await
        .unwrap();
    assert!(page(&lab)
        .await
        .goals
        .iter()
        .any(|goal| goal.state.status == GoalStatus::Paused));
    sqlx::query("UPDATE ledger_goals SET state=json_set(state,'$.status','failed') WHERE id=?")
        .bind(ids[1].to_string())
        .execute(&lab.store().pool)
        .await
        .unwrap();
    assert_eq!(lab.owner("after-failure", fourth.clone()).await, full);
    let shown = lab
        .store()
        .ledger_whatsapp_goals(lab.case.adapter(), lab.case.owner(), &lab.c)
        .await
        .unwrap();
    let active = orkestr_v2_contracts::ledger::whatsapp_goals::WhatsappGoalStatus::Active;
    assert!(shown.goals.iter().all(|goal| goal.status == active));

    let edit = |id, status| {
        let goal = GoalSetTarget::Edit {
            goal_id: id,
            expected_revision: 1,
        };
        let LedgerCommand::GoalSet(mut set) = owner_set(goal, "An outcome") else {
            unreachable!()
        };
        set.fields.status = status;
        LedgerCommand::GoalSet(set)
    };
    lab.owner("pause", edit(ids[0], GoalStatus::Paused))
        .await
        .unwrap();
    lab.owner("fourth", fourth.clone()).await.unwrap();
    let LedgerCommand::GoalSet(mut resume) = edit(ids[0], GoalStatus::Active) else {
        unreachable!()
    };
    resume.target = GoalSetTarget::Edit {
        goal_id: ids[0],
        expected_revision: 2,
    };
    assert_eq!(
        lab.owner("resume", LedgerCommand::GoalSet(resume)).await,
        full
    );

    // A chat from before the limit: every goal stays readable and editable.
    sqlx::query("UPDATE ledger_goals SET state=json_set(state,'$.status','active')")
        .execute(&lab.store().pool)
        .await
        .unwrap();
    assert_eq!(page(&lab).await.goals.len(), 4);
    let mut renamed = edit(ids[1], GoalStatus::Active);
    if let LedgerCommand::GoalSet(set) = &mut renamed {
        set.fields.title = "Renamed".into();
    }
    assert!(lab.owner("rename", renamed).await.unwrap().applied);
    assert_eq!(lab.owner("fifth", fourth).await, full);
    lab.finish().await;
}

#[test]
fn goal_set_rejects_coordinator_and_whatsapp_callers() {
    let owner = OwnerId(Uuid::new_v4());
    let result = crate::ledger::goals::authorize_set(&Caller::Coordinator {
        owner: owner.clone(),
        conversation: ConversationId(Uuid::new_v4()),
    });
    assert!(matches!(result, Err(ResourceError::Unauthorized)));
    let result = crate::ledger::goals::authorize_set(&Caller::Owner {
        owner,
        channel: LedgerChannel::Whatsapp,
        source_message: Some(Uuid::new_v4()),
        binding: Some(MessageBinding::ReplyQuote),
    });
    assert!(matches!(result, Err(ResourceError::Unauthorized)));
}

#[tokio::test]
async fn sidebar_goal_previews_pick_the_main_goal_for_visible_browser_threads() {
    use orkestr_v2_contracts::SidebarKey;

    let lab = Lab::new().await;
    let add = GoalSetTarget::Create {
        conversation_id: lab.c.clone(),
    };
    lab.owner("sidebar-first", owner_set(add.clone(), "An outcome"))
        .await
        .unwrap();
    let LedgerCommand::GoalSet(mut main) = owner_set(add, "Another outcome") else {
        unreachable!()
    };
    main.position = Some(1);
    main.fields.title = "Main sample coverage".into();
    lab.owner("sidebar-main", LedgerCommand::GoalSet(main))
        .await
        .unwrap();
    let empty = lab.case.conversation("Enrolled-without-a-goal").await;
    let hidden = lab.case.conversation("Hidden-synthetic-conversation").await;
    let (store, browser, owner) = (lab.store(), lab.case.browser(), lab.case.owner());
    for id in [&empty, &hidden] {
        assert!(store.ledger_enroll(browser, owner, id, true).await.unwrap());
    }
    lab.owner(
        "sidebar-hidden",
        owner_set(
            GoalSetTarget::Create {
                conversation_id: hidden.clone(),
            },
            "A hidden outcome",
        ),
    )
    .await
    .unwrap();
    store
        .set_sidebar_hidden(browser, owner, &SidebarKey::V2(hidden.clone()), true, None)
        .await
        .unwrap();
    let ids = [lab.c.clone(), empty.clone(), hidden];
    let previews = store
        .sidebar_goal_previews(browser, owner, &ids)
        .await
        .unwrap();
    assert_eq!(previews.len(), 2);
    let main = &previews[&lab.c.to_string()];
    assert_eq!(
        (main.title.as_deref(), main.total, main.enrolled),
        (Some("Main sample coverage"), 2, true)
    );
    let empty = &previews[&empty.to_string()];
    assert_eq!(
        (empty.title.as_deref(), empty.total, empty.enrolled),
        (None, 0, true)
    );
    assert_eq!(
        store
            .sidebar_goal_previews(lab.case.token(), owner, &ids)
            .await,
        Err(ResourceError::Unauthorized)
    );
    lab.finish().await;
}

#[tokio::test]
async fn whatsapp_goals_summary_is_the_footer_for_an_owner_session_and_none_unenrolled() {
    let lab = Lab::new().await;
    let add = GoalSetTarget::Create {
        conversation_id: lab.c.clone(),
    };
    lab.owner("create-1", owner_set(add.clone(), "An outcome"))
        .await
        .unwrap();
    lab.owner("create-2", owner_set(add, "Another outcome"))
        .await
        .unwrap();
    let summary = lab
        .store()
        .ledger_whatsapp_goals_summary(lab.case.browser(), lab.case.owner(), &lab.c)
        .await
        .unwrap()
        .expect("an enrolled conversation has a summary");
    let main = summary.main_goal.as_ref().unwrap();
    assert_eq!(
        (main.n, main.title.as_str()),
        (1, "Maintain sample coverage")
    );
    assert_eq!(summary.extra_goals, 1);
    let other = lab.case.conversation("Unenrolled").await;
    assert_eq!(
        lab.store()
            .ledger_whatsapp_goals_summary(lab.case.browser(), lab.case.owner(), &other)
            .await
            .unwrap(),
        None
    );
    assert!(matches!(
        lab.store()
            .ledger_whatsapp_goals_summary("not-a-session", lab.case.owner(), &lab.c)
            .await,
        Err(ResourceError::Unauthorized)
    ));
    lab.finish().await;
}

#[tokio::test]
async fn a_pause_by_the_owner_holds_and_does_not_change_who_wrote_the_goal() {
    let lab = Lab::new().await;
    enabled(&lab, true).await.unwrap();
    let id = LedgerGoalId(Uuid::new_v4());
    let active = json!({"title": "Qualify a sample list", "status": "active"});
    lab.agent("first", update(id, active.clone()))
        .await
        .unwrap();
    for (key, status, revision) in [
        ("pause", GoalStatus::Paused, 1),
        ("resume", GoalStatus::Active, 2),
        ("pause-again", GoalStatus::Paused, 3),
    ] {
        let target = GoalSetTarget::Status {
            goal_id: id,
            expected_revision: revision,
        };
        let LedgerCommand::GoalSet(mut set) = owner_set(target, "Qualify a sample list") else {
            unreachable!()
        };
        // What the button shows is not written: here another next step.
        set.fields.next_step = Some("A recommendation still open".into());
        set.fields.status = status;
        lab.owner(key, LedgerCommand::GoalSet(set)).await.unwrap();
        let goal = page(&lab).await.goals.remove(0);
        assert_eq!((goal.state.status, goal.revision), (status, revision + 1));
        assert!(!goal.state.owner_authored && goal.state.objective.is_none());
        assert_eq!(goal.state.title, "Qualify a sample list");
        assert!(goal.state.next_recommendation.is_none());
    }
    assert_eq!(
        lab.agent("restart", update(id, active)).await,
        Err(ResourceError::Conflict("ledger_goal_paused"))
    );
    lab.finish().await;
}
