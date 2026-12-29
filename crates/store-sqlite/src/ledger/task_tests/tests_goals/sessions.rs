//! Goal sessions are runs of one ordinary timer of the chat.
use super::*;
use crate::timers::{
    authority::{DurableTimerEnable, TEST_TIMER_CLOCK_MS},
    TimerControl, TimerControlRequest, TimerEnableRequest,
};
use crate::HistoryError;
use orkestr_v2_contracts::{
    AgentTimerCreate, AgentTimerSchedule, InputAuthor, MessageRequest, OwnerInputSource,
};

const HOUR: i64 = 60 * 60 * 1000;
const DAY: i64 = 24 * HOUR;

#[derive(sqlx::FromRow, Debug, PartialEq, Clone)]
struct Timer {
    namespace: String,
    state: String,
    revision: i64,
    next_due_ms: Option<i64>,
    schedule_json: String,
}

async fn timer(lab: &Lab) -> Timer {
    sqlx::query_as(
        "SELECT t.* FROM dormant_timers t JOIN dormant_timer_targets USING(owner_id,namespace)
         WHERE source_thread_id='orkestr:goals'",
    )
    .fetch_one(&lab.store().pool)
    .await
    .unwrap()
}

/// One pass of the timer controller at `now`: the texts of the runs it starts.
async fn pass(lab: &Lab, now: i64) -> Vec<String> {
    let store = lab.store();
    TEST_TIMER_CLOCK_MS
        .scope(now, async {
            let sup = store.authorize_timer_supervisor(lab.case.token()).await;
            let sup = sup.unwrap();
            sup.advance_goal_sessions().await.unwrap();
            let mut texts = Vec::new();
            for id in sup.due_timer_scheduler_candidates(None, 32).await.unwrap() {
                let issuer = sup.authorize_timer_scheduler(id).await.unwrap();
                let run = sup.admit_authorized_timer_turn(&issuer, id, true).await;
                let text = sqlx::query_scalar("SELECT text FROM messages WHERE id=?")
                    .bind(run.unwrap().input.message_id.to_string())
                    .fetch_one(&store.pool);
                texts.push(text.await.unwrap());
            }
            sup.retire_timer_supervisor().await.unwrap();
            texts
        })
        .await
}

async fn goal(lab: &Lab, title: &str) -> LedgerGoalId {
    let _ = enabled(lab, true).await.unwrap();
    let id = LedgerGoalId(Uuid::new_v4());
    let fields = json!({"title": title, "status": "active", "due": "2030-01-31"});
    lab.agent(title, update(id, fields)).await.unwrap();
    id
}

async fn set_sql(lab: &Lab, sql: &str) {
    sqlx::query(sql).execute(&lab.store().pool).await.unwrap();
}

async fn owner_writes(lab: &Lab) {
    let request = MessageRequest {
        client_message_id: Uuid::new_v4().to_string(),
        text: "Go on.".into(),
        reply_to: None,
        expected_provider_generation: None,
        continuation_source_run_id: None,
        author: Some(InputAuthor::Owner),
        retry_of: None,
        local_origin: None,
        whatsapp_ledger_reply: None,
        owner_input_source: Some(OwnerInputSource::WebComposer),
    };
    let (browser, owner) = (lab.case.browser(), lab.case.owner());
    let sent = lab
        .store()
        .admit_message_request(browser, owner, &lab.c, request, None);
    sent.await.unwrap();
}

/// The queued session runs and ends.
async fn run(lab: &Lab, key: &str) {
    lab.case.run_queued_turn(&lab.c, key).await;
    lab.case.finish_turn(&lab.c, key).await;
}

/// The time of the timer's next run, and the timer.
async fn planned(lab: &Lab) -> (i64, Timer) {
    let timer = timer(lab).await;
    (timer.next_due_ms.unwrap(), timer)
}

#[tokio::test]
async fn a_chat_works_on_its_goals_once_a_day_in_turn() {
    let lab = Lab::new().await;
    let start = lab_now();
    assert!(pass(&lab, start).await.is_empty());
    assert_eq!(lab.count("SELECT count(*) FROM dormant_timers").await, 0);
    let first = goal(&lab, "First").await;
    let second = goal(&lab, "Second").await;
    lab.case.finish_turn(&lab.c, "turn-1").await;

    assert!(pass(&lab, start).await.is_empty());
    let (due, _) = planned(&lab).await;
    let at = jiff::Timestamp::from_millisecond(due).unwrap();
    let hour = at.in_tz("Europe/Berlin").unwrap().hour();
    assert!(due > start && due <= start + DAY + HOUR && (7..20).contains(&hour));
    assert!(pass(&lab, due - 1).await.is_empty());
    let texts = pass(&lab, due).await;
    assert_eq!(texts.len(), 1);
    for part in [
        "\"First\"",
        &first.to_string(),
        "Date: by 2030-01-31",
        "First check whether it still makes sense",
        "A goal or its target is not that yes",
        "ONE more session",
        "Reply NO_REPLY",
    ] {
        assert!(texts[0].contains(part), "{part}: {}", texts[0]);
    }
    assert!(pass(&lab, due + HOUR).await.is_empty(), "once a day");
    run(&lab, "day-1").await;

    // The other goal had no session yet, then the first is the older one again.
    let (due, _) = planned(&lab).await;
    assert!(pass(&lab, due).await[0].contains(&second.to_string()));
    run(&lab, "day-2").await;
    let (due, _) = planned(&lab).await;
    let text = pass(&lab, due).await.remove(0);
    assert!(text.contains(&first.to_string()) && !text.contains("First check whether"));
    run(&lab, "day-3").await;

    // A goal that waits until a date is passed over, and comes back on that day.
    let fields =
        json!({"next_check": {"kind": "date", "date": "2030-01-10", "timezone": "Europe/Berlin"}});
    for goal in [first, second] {
        let mut value = fields.clone();
        value["kind"] = json!("work.fields.update");
        value["subject"] = json!({"kind": "goal", "id": goal});
        value["expected_revision"] = json!(1);
        lab.owner(&format!("wait-{goal}"), command(value))
            .await
            .unwrap();
        let (due, _) = planned(&lab).await;
        let texts = pass(&lab, due).await;
        if goal == first {
            assert!(texts[0].contains(&second.to_string()));
            run(&lab, "day-4").await;
        } else {
            assert!(texts.is_empty(), "nothing to do: no run at all");
            assert!(planned(&lab).await.0 > due);
        }
    }
    lab.finish().await;
}

#[tokio::test]
async fn a_goal_without_a_step_is_stuck_after_three_sessions() {
    let lab = Lab::new().await;
    let id = goal(&lab, "Goal").await;
    let task = lab.task("step").await;
    let link = json!({"kind": "task.set_goal", "task_id": task, "goal_id": id,
        "expected_revision": lab.detail(task).await.task.revision});
    lab.owner("link", command(link)).await.unwrap();
    let mark = json!({"kind": "work.progress.record", "subject": {"kind": "goal", "id": id},
        "expected_revision": page(&lab).await.goals[0].revision, "progress_kind": "deliverable", "summary": "Report sent",
        "evidence": {"kind": "message", "source_id": lab.input, "source_ms": 1,
            "reason": "Synthetic", "verification": {"kind": "reported"}}});
    lab.agent("mark", command(mark)).await.unwrap();
    lab.agent("complete", complete(task)).await.unwrap();
    lab.case.finish_turn(&lab.c, "turn-1").await;
    pass(&lab, lab_now()).await;

    let mut day = 0;
    let stuck = async || page(&lab).await.goals[0].stuck_sessions;
    let mut session = async || {
        let (due, _) = planned(&lab).await;
        let text = pass(&lab, due).await.remove(0);
        day += 1;
        run(&lab, &format!("day-{day}")).await;
        text.contains("This goal is stuck: 3 sessions without a step")
    };
    for sessions in 1..=3 {
        assert!(!session().await, "{sessions}");
        assert_eq!(stuck().await, (sessions == 3).then_some(3));
    }
    assert!(session().await);
    assert_eq!(stuck().await, Some(4));

    // Each kind of step ends it: evidence for the goal, a completed task linked to it.
    let last = "(SELECT max(due_ms)+1 FROM dormant_timer_claims)";
    set_sql(&lab, "DROP TRIGGER ledger_evidence_fixed").await;
    for step in [
        format!("UPDATE ledger_evidence_refs SET recorded_ms={last}"),
        format!("UPDATE ledger_tasks SET completion=json_set(completion,'$.completed_ms',{last})"),
    ] {
        set_sql(&lab, &step).await;
        assert_eq!(stuck().await, None, "{step}");
        for _ in 0..3 {
            assert!(!session().await);
        }
        assert_eq!(stuck().await, Some(3));
    }
    // A session that was not told how to record a step does not count.
    set_sql(
        &lab,
        "UPDATE messages SET text='An older release wrote this.'",
    )
    .await;
    assert_eq!(stuck().await, None);
    lab.finish().await;
}

#[tokio::test]
async fn a_goal_that_waits_for_the_owner_needs_a_question() {
    const ASK: &str = "no question to him is open in this chat";
    let lab = Lab::new().await;
    let id = goal(&lab, "Goal").await;
    let on = |owner: &str| json!({"blockers": [{"text": "Sign the form", "owner": owner}]});
    lab.agent("on-chat", update(id, on("chat:Other")))
        .await
        .unwrap();
    pass(&lab, lab_now()).await;
    let (due, _) = planned(&lab).await;
    let text = async |now| {
        let mut c = lab.store().pool.acquire().await.unwrap();
        let chat = lab.c.to_string();
        let (owner, timer) = (lab.case.owner().to_string(), timer(&lab).await.namespace);
        let next = goal_session::session(&mut c, &owner, &chat, &timer, now);
        next.await.unwrap().unwrap().1
    };
    assert!(!text(due).await.contains(ASK));
    lab.agent("on-owner", update(id, on("owner")))
        .await
        .unwrap();
    assert!(text(due).await.contains(ASK));
    let open = lab.open("ask", ask("form", None)).await;
    assert!(!text(due).await.contains(ASK));
    lab.owner(
        "answer",
        respond(
            open.id,
            open.revision,
            crate::ledger::tests_fixture::text("Yes"),
        ),
    )
    .await
    .unwrap();
    assert!(text(due).await.contains(ASK));
    lab.finish().await;
}

#[tokio::test]
async fn a_late_run_is_left_out_and_a_waiting_one_gives_way() {
    let lab = Lab::new().await;
    let id = goal(&lab, "Goal").await;
    pass(&lab, lab_now()).await;
    let (due, _) = planned(&lab).await;
    assert!(pass(&lab, due + 2 * HOUR + 1).await.is_empty());
    let (next, _) = planned(&lab).await;
    assert!(next > due + 20 * HOUR);

    // Not even when the scheduler takes it before Core looked at the goals.
    let store = lab.store();
    TEST_TIMER_CLOCK_MS
        .scope(next + 2 * HOUR + 1, async {
            let sup = store.authorize_timer_supervisor(lab.case.token()).await;
            let sup = sup.unwrap();
            for id in sup.due_timer_scheduler_candidates(None, 32).await.unwrap() {
                let issuer = sup.authorize_timer_scheduler(id).await.unwrap();
                let run = sup.admit_authorized_timer_turn(&issuer, id, true).await;
                assert!(matches!(run, Err(HistoryError::Conflict)));
            }
            sup.retire_timer_supervisor().await.unwrap();
        })
        .await;
    assert_eq!(
        lab.count("SELECT count(*) FROM dormant_timer_inputs").await,
        0
    );

    // The chat is busy: the run waits in line. The owner writes, and his message runs first. When
    // the run's turn comes, he has written since.
    let held = "SELECT count(*) FROM ordinary_input_holds";
    assert_eq!(pass(&lab, next).await.len(), 1);
    owner_writes(&lab).await;
    lab.case.finish_turn(&lab.c, "turn-1").await;
    lab.case.run_queued_turn(&lab.c, "owner").await;
    let claim = lab.case.claim(&lab.c).await.unwrap();
    lab.case.assert_fenced(&claim).await;
    assert_eq!(lab.count(held).await, 1);
    let last = "SELECT text='Go on.' FROM messages m JOIN production_runs r ON r.message_id=m.id
                ORDER BY r.rowid DESC LIMIT 1";
    assert_eq!(lab.count(last).await, 1);

    // The goal was changed meanwhile, or paused, after the run was already taken from the line.
    for (n, status) in [(2, "active"), (3, "paused")] {
        let (due, _) = planned(&lab).await;
        assert!(due > next + 20 * HOUR, "it comes again the next day");
        assert_eq!(pass(&lab, due).await.len(), 1);
        let claim = lab.case.claim(&lab.c).await.unwrap();
        let change = json!({"title": "Goal", "status": status, "progress": "Half done"});
        lab.agent(status, update(id, change)).await.unwrap();
        lab.case.assert_fenced(&claim).await;
        assert_eq!(lab.count(held).await, n);
        assert_eq!(lab.case.claim(&lab.c).await, None);
    }
    lab.finish().await;
}

#[tokio::test]
async fn only_a_chat_that_takes_part_has_sessions() {
    let lab = Lab::new().await;
    // Goals were never switched on or off here: the owner's goal does it.
    let target = GoalSetTarget::Create {
        conversation_id: lab.c.clone(),
    };
    let set = GoalSet {
        target,
        fields: GoalFields {
            title: "Goal".into(),
            objective: "Done when it is done".into(),
            status: GoalStatus::Active,
            progress: None,
            next_step: None,
        },
        position: None,
        tell_thread: false,
    };
    let create = LedgerCommand::GoalSet(set.clone());
    lab.owner("create", create).await.unwrap();
    assert!(page(&lab).await.goals_enabled);
    // A goal from before the switch existed: nobody ever set it, so the chat takes part.
    for sql in [
        "DELETE FROM ledger_goal_settings",
        "DROP TRIGGER ledger_goal_events_kept",
        "DELETE FROM ledger_goal_events WHERE event='goals.enabled'",
    ] {
        set_sql(&lab, sql).await;
    }
    let start = lab_now();
    pass(&lab, start).await;
    let (first, _) = planned(&lab).await;
    assert!(page(&lab).await.goals_enabled);

    let owner = "(SELECT owner_id FROM ledger_enrollments LIMIT 1),(SELECT conversation_id FROM ledger_enrollments LIMIT 1)";
    let opted_out =
        format!("INSERT INTO ledger_enrollment_policy VALUES({owner},1,'manual','off',0,0,1,'x')");
    let archived = "INSERT INTO sidebar_hidden_entries(owner_id,entry_key,reason,hidden_at_ms)
        SELECT owner_id,'v2:'||conversation_id,'Archived by the owner; timers stopped',1 FROM ledger_enrollments";
    let restricted = "INSERT INTO restricted_threads(conversation_id,owner_id,enabled,revision,policy_json,session_id,updated_at_ms)
        SELECT conversation_id,owner_id,1,1,'{}','synthetic',0 FROM ledger_enrollments";
    let mut due = first;
    for (off, on) in [
        (opted_out.as_str(), "DELETE FROM ledger_enrollment_policy"),
        (archived, "DELETE FROM sidebar_hidden_entries"),
        (restricted, "DELETE FROM restricted_threads"),
    ] {
        set_sql(&lab, off).await;
        assert!(pass(&lab, due).await.is_empty(), "{off}");
        let next = planned(&lab).await.0;
        assert!(next > due, "{off}");
        due = next;
        set_sql(&lab, on).await;
    }
    enabled(&lab, false).await.unwrap();
    assert!(pass(&lab, due).await.is_empty());
    // Off is off: another goal of the owner does not switch it on.
    lab.owner("second", LedgerCommand::GoalSet(set))
        .await
        .unwrap();
    assert!(!page(&lab).await.goals_enabled);
    enabled(&lab, true).await.unwrap();
    let (due, _) = planned(&lab).await;
    assert_eq!(pass(&lab, due).await.len(), 1);
    lab.finish().await;
}

#[tokio::test]
async fn an_outdated_session_never_touches_another_input() {
    let lab = Lab::new().await;
    goal(&lab, "Goal").await;
    pass(&lab, lab_now()).await;
    let (due, _) = planned(&lab).await;
    lab.case.finish_turn(&lab.c, "turn-1").await;

    // The owner's message is taken from the line, then a session comes behind it and gets outdated.
    owner_writes(&lab).await;
    let claim = lab.case.claim(&lab.c).await.unwrap();
    assert_eq!(pass(&lab, due).await.len(), 1);
    let paused = "UPDATE ledger_goals SET state=json_set(state,'$.status','paused')";
    set_sql(&lab, paused).await;
    assert!(!lab.case.retire(&claim).await, "not this input");
    let states = "SELECT count(*) FROM reasoning_inbox WHERE state='claimed'";
    assert_eq!(lab.count(states).await, 1);
    lab.case.admit(&claim, "owner").await.unwrap();
    lab.finish().await;
}

/// A session whose window is not open yet: the dispatcher drops the intent, and the input with it.
#[tokio::test]
async fn an_outdated_session_leaves_the_queue_with_its_input() {
    let lab = Lab::new().await;
    let id = goal(&lab, "Goal").await;
    pass(&lab, lab_now()).await;
    let (due, _) = planned(&lab).await;
    assert_eq!(pass(&lab, due).await.len(), 1);
    let key: String = sqlx::query_scalar(
        "SELECT request_key FROM execution_window_queue WHERE request_key GLOB 'timer-window:*'",
    )
    .fetch_one(&lab.store().pool)
    .await
    .unwrap();
    let withdraw = async || {
        let reason = orkestr_v2_contracts::QueuedWindowWithdrawal::InputUnavailable;
        let store = lab.store();
        store
            .withdraw_queued_execution_window_authenticated(
                lab.case.browser(),
                &lab.c,
                &key,
                reason,
            )
            .await
            .unwrap();
        lab.count("SELECT count(*) FROM owner_input_retirements")
            .await
    };
    assert_eq!(withdraw().await, 0, "still wanted");
    let change = json!({"title": "Goal", "status": "paused"});
    lab.agent("pause", update(id, change)).await.unwrap();
    assert_eq!(withdraw().await, 1);
    lab.finish().await;
}

async fn switch_off(lab: &Lab, key: &str) {
    let now = timer(lab).await;
    let request = TimerControlRequest {
        namespace: now.namespace.parse().unwrap(),
        expected_revision: now.revision,
        request_key: key.into(),
        action: TimerControl::Disable,
    };
    let (token, owner) = (lab.case.token(), lab.case.owner());
    let done = lab.store().control_dormant_timer(token, owner, &request);
    done.await.unwrap();
}

#[tokio::test]
async fn a_stop_switches_it_off_until_the_owner_writes_and_a_hand_keeps_it_off() {
    let lab = Lab::new().await;
    goal(&lab, "Goal").await;
    let start = lab_now();
    pass(&lab, start).await;
    let (due, before) = planned(&lab).await;
    lab.case.owner_stop(&lab.c).await;
    assert!(pass(&lab, start).await.is_empty());
    let off = timer(&lab).await;
    assert_eq!((off.state.as_str(), off.next_due_ms), ("disabled", None));
    assert!(pass(&lab, due).await.is_empty());
    assert_eq!(timer(&lab).await, off, "it rests");

    // Switched on by hand after a Stop it runs without a message.
    let request = DurableTimerEnable {
        timer: TimerEnableRequest {
            namespace: off.namespace.parse().unwrap(),
            expected_revision: off.revision,
            request_key: "on-by-hand".into(),
            conversation_id: lab.c.clone(),
        },
        instruction: "Work on the goals.".into(),
    };
    let (token, owner) = (lab.case.token(), lab.case.owner());
    let done = lab.store().enable_durable_timer(token, owner, &request);
    done.await.unwrap();
    pass(&lab, start).await;
    assert_eq!(timer(&lab).await.state, "enabled");
    switch_off(&lab, "goal-rest:again").await;

    owner_writes(&lab).await;
    pass(&lab, start).await;
    let on = timer(&lab).await;
    assert_eq!((on.state.as_str(), on.next_due_ms), ("enabled", Some(due)));
    assert_eq!(on.schedule_json, before.schedule_json);
    assert_eq!(pass(&lab, due).await.len(), 1);

    // Switched off by hand it stays off, whatever is written after it.
    let hand = async |key: &str| {
        switch_off(&lab, key).await;
        owner_writes(&lab).await;
        pass(&lab, start).await;
        assert_eq!(timer(&lab).await.state, "disabled", "{key}");
    };
    hand("by-hand").await;
    // The same for one that Core had switched off at a Stop.
    set_sql(
        &lab,
        "UPDATE dormant_timer_controls SET request_key='goal-rest:x' WHERE request_key='by-hand'",
    )
    .await;
    hand("by-hand-at-rest").await;
    lab.finish().await;
}

#[tokio::test]
async fn the_chat_changes_the_rhythm_like_that_of_any_timer() {
    let lab = Lab::new().await;
    goal(&lab, "Goal").await;
    let start = lab_now();
    pass(&lab, start).await;
    let (_, before) = planned(&lab).await;
    let change = AgentTimerCreate {
        request_key: "every-four-hours".into(),
        label: "work on goals".into(),
        // Around the clock and without clock changes: the next one is always four hours later.
        schedule: AgentTimerSchedule::Calendar {
            timezone: "UTC".into(),
            weekdays: vec![],
            start_minute: 5,
            end_minute: 20 * 60 + 5,
            every_hours: 4,
            minutes: vec![5],
        },
        text: "Look at the open offers first.".into(),
    };
    let upsert = async |change: &AgentTimerCreate| {
        let done = lab.store().upsert_agent_timer(&lab.grant, &lab.c, change);
        done.await.unwrap().timer.namespace.to_string()
    };
    assert_eq!(upsert(&change).await, before.namespace);
    let changed = timer(&lab).await;
    assert_ne!(changed.schedule_json, before.schedule_json);
    pass(&lab, start).await;
    assert_eq!(timer(&lab).await, changed, "Core leaves it");

    // The rhythm and the text also outlast a Stop.
    lab.case.owner_stop(&lab.c).await;
    pass(&lab, start).await;
    owner_writes(&lab).await;
    pass(&lab, start).await;
    let (due, after) = planned(&lab).await;
    assert_eq!(after.schedule_json, changed.schedule_json);
    let text = pass(&lab, due).await.remove(0);
    assert!(text.contains("\"Goal\"") && text.ends_with("Look at the open offers first."));
    assert_eq!(planned(&lab).await.0, due + 4 * HOUR);

    // One more session today with the same name is a timer of its own.
    lab.case.run_queued_turn(&lab.c, "owner").await;
    let once = AgentTimerCreate {
        request_key: "one-more".into(),
        schedule: AgentTimerSchedule::Once {
            due_ms: lab_now() + HOUR,
        },
        ..change.clone()
    };
    assert_ne!(upsert(&once).await, before.namespace);

    // A repeating one of this name is always the goals timer, by the clock, and never a second one.
    let again = |key: &str| AgentTimerCreate {
        request_key: key.into(),
        ..change.clone()
    };
    assert_eq!(upsert(&again("again")).await, before.namespace);
    let refused = async |request: AgentTimerCreate, create: bool| {
        let (store, grant) = (lab.store(), &lab.grant);
        let done = if create {
            store.create_agent_timer(grant, &lab.c, &request).await
        } else {
            store.upsert_agent_timer(grant, &lab.c, &request).await
        };
        done.unwrap_err()
    };
    let twice = refused(again("second"), true).await;
    assert_eq!(twice, ResourceError::Conflict("agent_timer_conflict"));
    let mail = AgentTimerCreate {
        schedule: AgentTimerSchedule::Mail {
            account: "synthetic".into(),
            from: Some("example.org".into()),
            subject: vec![],
        },
        ..again("mail")
    };
    let mail = refused(mail, false).await;
    assert_eq!(
        mail,
        ResourceError::Conflict("agent_timer_invalid_schedule")
    );
    switch_off(&lab, "by-hand").await;
    let off = refused(again("while-off"), false).await;
    assert_eq!(off, ResourceError::Conflict("agent_timer_ended"));
    let timers = "SELECT count(*) FROM dormant_timers";
    assert_eq!(lab.count(timers).await, 2);
    lab.finish().await;
}
