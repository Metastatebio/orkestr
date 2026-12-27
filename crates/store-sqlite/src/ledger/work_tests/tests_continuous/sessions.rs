use super::{
    outcomes::{finish, owner_text, set_limits, status, submit},
    *,
};
use crate::production_runtime::LedgerSystemTick;

const HOUR: i64 = 60 * 60 * 1000;
const ROOM: GoalSessions = GoalSessions {
    codex: true,
    claude: true,
};

/// `hour`:00 in Berlin, the given number of days from tomorrow, so nothing in a test was that day.
fn at(days: i64, hour: i8) -> i64 {
    let day = jiff::Timestamp::from_millisecond(now_ms())
        .unwrap()
        .in_tz("Europe/Berlin")
        .unwrap()
        .date()
        .checked_add(jiff::Span::new().days(days + 1))
        .unwrap();
    day.at(hour, 0, 0, 0)
        .in_tz("Europe/Berlin")
        .unwrap()
        .timestamp()
        .as_millisecond()
}

/// The first start of the chat's goals is planned before the day opens, whatever its place in it.
async fn planned(lab: &Lab) {
    let waits = waiting(lab).await;
    assert_eq!(pass(lab, at(0, 6), ROOM).await.admitted, 0);
    assert!(waiting(lab).await > waits);
    sqlx::query("UPDATE ledger_system_continuations SET retry_ms=NULL")
        .execute(&lab.store().pool)
        .await
        .unwrap();
}

/// One pass of the supervisor at `now`, with the starts it gives to goals.
async fn pass(lab: &Lab, now: i64, spare: GoalSessions) -> LedgerSystemTick {
    let supervisor = lab
        .store()
        .authorize_timer_supervisor(lab.case.token())
        .await
        .unwrap();
    supervisor.schedule_goal_sessions(now).await.unwrap();
    let tick = supervisor
        .advance_ledger(true, &[], spare, now)
        .await
        .unwrap();
    supervisor.retire_timer_supervisor().await.unwrap();
    tick
}

async fn goal(lab: &Lab, key: &str) -> LedgerGoalId {
    lab.store()
        .set_task_center_goals(lab.case.browser(), lab.case.owner(), &lab.c, true)
        .await
        .unwrap();
    lab.owner(
        key,
        LedgerCommand::GoalSet(GoalSet {
            target: GoalSetTarget::Create {
                conversation_id: lab.c.clone(),
            },
            position: None,
            tell_thread: false,
            fields: fields(),
        }),
    )
    .await
    .unwrap()
    .goal
    .unwrap()
    .id
}

fn fields() -> GoalFields {
    GoalFields {
        title: "Synthetic comparison".into(),
        objective: "Verify which synthetic dataset is suitable.".into(),
        status: GoalStatus::Active,
        progress: None,
        next_step: None,
    }
}

async fn waiting(lab: &Lab) -> i64 {
    lab.count("SELECT count(*) FROM ledger_system_continuations WHERE state='scheduled'")
        .await
}

async fn standing(lab: &Lab) -> LedgerTaskId {
    let id: String = sqlx::query_scalar("SELECT task_id FROM ledger_continuous_goals")
        .fetch_one(&lab.store().pool)
        .await
        .unwrap();
    LedgerTaskId(id.parse().unwrap())
}

/// The admitted session runs and ends.
async fn run(lab: &Lab, key: &str) {
    lab.case.run_queued_turn(&lab.c, key).await;
    finish(lab, key).await;
}

/// The admitted session runs, records `progress` and names the next step.
async fn work(lab: &Lab, goal: LedgerGoalId, key: &str) {
    lab.case.run_queued_turn(&lab.c, key).await;
    let result = verified_evidence(lab, goal, standing(lab).await, key).await;
    let result = submit(lab, key, result).await;
    assert!(lab
        .agent(&format!("{key}-next"), next(&result))
        .await
        .unwrap()
        .system_continuation
        .is_some());
    finish(lab, key).await;
}

async fn text(lab: &Lab) -> String {
    sqlx::query_scalar(
        "SELECT m.text FROM ledger_system_continuations s JOIN messages m ON m.id=s.message_id
         WHERE s.state='admitted' ORDER BY s.admitted_ms DESC LIMIT 1",
    )
    .fetch_one(&lab.store().pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn an_open_goal_is_worked_on_once_a_day_from_the_morning_on() {
    let lab = Lab::new().await;
    goal(&lab, "goal").await;
    finish(&lab, "owner-turn").await;
    // The chat joined with limits of 0 that nobody chose.
    set_limits(&lab, LedgerSystemLimits::DEFAULT).await;
    sqlx::query("UPDATE ledger_system_limits SET per_hour=0,per_day=0,max_hops=0,updated_ms=0")
        .execute(&lab.store().pool)
        .await
        .unwrap();
    // Nobody set it up: Core makes the standing task and the start, once.
    for _ in 0..2 {
        let tick = pass(&lab, at(0, 6), ROOM).await;
        assert_eq!(tick.admitted, 0);
        assert_eq!(waiting(&lab).await, 1);
    }
    assert_eq!(
        lab.count("SELECT count(*) FROM ledger_system_limits WHERE per_hour=0")
            .await,
        1
    );
    assert_eq!(
        lab.count("SELECT count(*) FROM ledger_tasks WHERE created_by='system'")
            .await,
        1
    );
    let next = status(&lab).await.next_ms.unwrap();
    assert!((at(0, 7)..at(0, 9)).contains(&next), "{next}");
    assert_eq!(pass(&lab, at(0, 23), ROOM).await.admitted, 0);
    assert!(status(&lab).await.next_ms.unwrap() >= at(1, 7));

    assert_eq!(pass(&lab, at(1, 10), ROOM).await.admitted, 1);
    assert!(text(&lab).await.contains("work session for goal"));
    assert!(!text(&lab).await.contains("wrote the goal itself"));
    run(&lab, "first").await;
    // It recorded nothing, so the day is over however much allowance is left.
    assert_eq!(pass(&lab, at(1, 20), ROOM).await.admitted, 0);
    assert!(status(&lab).await.next_ms.unwrap() >= at(2, 7));
    assert_eq!(pass(&lab, at(2, 10), ROOM).await.admitted, 1);
    run(&lab, "second").await;
    // Two sessions without a result: the goal rests until the owner writes, or for a week.
    pass(&lab, at(3, 10), ROOM).await;
    assert_eq!(waiting(&lab).await, 0);
    assert_eq!(status(&lab).await.next_ms, None);
    owner_text(&lab, "The second dataset is ready.", true).await;
    sqlx::query("UPDATE events SET occurred_at=? WHERE kind='message_accepted'")
        .bind(
            jiff::Timestamp::from_millisecond(at(3, 9))
                .unwrap()
                .to_string(),
        )
        .execute(&lab.store().pool)
        .await
        .unwrap();
    run(&lab, "owner-wrote").await;
    assert_eq!(pass(&lab, at(3, 11), ROOM).await.admitted, 1);
    lab.finish().await;
}

#[tokio::test]
async fn a_second_and_third_session_need_progress_a_gap_and_room() {
    let lab = Lab::new().await;
    let goal = goal(&lab, "goal").await;
    finish(&lab, "owner-turn").await;
    let now = at(0, 15);
    let clock = |hours: i64| now + hours * HOUR;
    // Results are recorded at the real time, long before the day of this test.
    let recorded = async |at: i64| {
        sqlx::query("UPDATE ledger_goal_iterations SET recorded_ms=?")
            .bind(at)
            .execute(&lab.store().pool)
            .await
            .unwrap();
    };
    planned(&lab).await;
    assert_eq!(pass(&lab, now, ROOM).await.admitted, 1);
    work(&lab, goal, "first").await;
    recorded(now + 1).await;
    assert_eq!(status(&lab).await.wakes_used, 1);
    // The step is known, but the next session is four hours after the last.
    assert_eq!(pass(&lab, clock(1), ROOM).await.admitted, 0);
    assert_eq!(status(&lab).await.next_ms, Some(clock(4)));
    // Without room there is one a day.
    sqlx::query("UPDATE ledger_system_continuations SET retry_ms=NULL WHERE state='scheduled'")
        .execute(&lab.store().pool)
        .await
        .unwrap();
    assert_eq!(
        pass(&lab, clock(1), GoalSessions::default()).await.admitted,
        0
    );
    assert!(status(&lab).await.next_ms.unwrap() > clock(8));
    // Earlier sessions of the day, moved back so that a fourth would fit.
    let morning = continuous::session::midnight(now).unwrap() + HOUR;
    for (key, admitted) in [("second", 1), ("third", 1), ("fourth", 0)] {
        sqlx::query(
            "UPDATE ledger_system_continuations SET retry_ms=NULL,
               admitted_ms=CASE WHEN admitted_ms IS NULL THEN NULL ELSE ? END",
        )
        .bind(morning)
        .execute(&lab.store().pool)
        .await
        .unwrap();
        recorded(morning + 1).await;
        assert_eq!(pass(&lab, now, ROOM).await.admitted, admitted, "{key}");
        if admitted == 1 {
            recorded(1).await;
            work(&lab, goal, key).await;
        }
    }
    assert_eq!(status(&lab).await.wakes_used, 3);
    lab.finish().await;
}

#[tokio::test]
async fn two_goals_of_a_chat_never_work_at_the_same_time() {
    let lab = Lab::new().await;
    goal(&lab, "one").await;
    goal(&lab, "two").await;
    finish(&lab, "owner-turn").await;
    planned(&lab).await;
    let tick = pass(&lab, at(0, 10), ROOM).await;
    assert_eq!((tick.admitted, tick.deferred), (1, 1));
    let running = "SELECT count(*) FROM ledger_system_continuations WHERE state='admitted'";
    // Queued, then running: the other goal waits both times.
    assert_eq!(pass(&lab, at(0, 11), ROOM).await.admitted, 0);
    lab.case.run_queued_turn(&lab.c, "first").await;
    assert_eq!(pass(&lab, at(0, 15), ROOM).await.admitted, 0);
    assert_eq!(lab.count(running).await, 1);
    finish(&lab, "first").await;
    assert_eq!(pass(&lab, at(0, 16), ROOM).await.admitted, 0);
    // The next day is the other goal's.
    assert_eq!(pass(&lab, at(1, 10), ROOM).await.admitted, 1);
    assert_eq!(
        lab.count("SELECT count(DISTINCT task_id) FROM ledger_system_continuations WHERE state='admitted'")
            .await,
        2
    );
    lab.finish().await;
}

#[tokio::test]
async fn a_session_is_never_the_owners_word() {
    let lab = Lab::new().await;
    lab.open("open", ask("question", None)).await;
    goal(&lab, "goal").await;
    let owners = "SELECT count(*) FROM message_authors WHERE author='owner'";
    finish(&lab, "owner-turn").await;
    let before = lab.count(owners).await;
    planned(&lab).await;
    assert_eq!(pass(&lab, at(0, 10), ROOM).await.admitted, 1);
    assert_eq!(lab.count(owners).await, before);
    assert_eq!(
        lab.count("SELECT count(*) FROM ledger_requests WHERE state='open'")
            .await,
        1
    );
    let message: String = sqlx::query_scalar(
        "SELECT message_id FROM ledger_system_continuations WHERE state='admitted'",
    )
    .fetch_one(&lab.store().pool)
    .await
    .unwrap();
    lab.case.run_queued_turn(&lab.c, "session").await;
    // No task, approval or mandate can cite it as something the owner said.
    let sql = "SELECT count(*) FROM ledger_work_authority_sources";
    let sources = lab.count(sql).await;
    let work = lab
        .store()
        .ledger_agent_work(&lab.grant, &lab.c, None)
        .await
        .unwrap();
    let goal = work.goals[0].id;
    let mandate = LedgerCommand::WorkCommit(Box::new(WorkCommit {
        source_run_id: work.run_id,
        expected_work_revision: work.work_revision.unwrap(),
        changes: vec![WorkChange::FollowOn(WorkFollowOn {
            task: create("from-session"),
            goal_id: goal,
            source_message_id: message.parse().unwrap(),
            next_step: "Publish the synthetic report.".into(),
        })],
        next: None,
    }));
    assert_eq!(lab.agent("mandate", mandate).await, Err(source::NOT_OWNER));
    assert_eq!(lab.count(sql).await, sources);
    lab.finish().await;
}

#[tokio::test]
async fn a_goal_the_chat_wrote_is_first_checked_for_sense() {
    let lab = Lab::new().await;
    lab.store()
        .set_task_center_goals(lab.case.browser(), lab.case.owner(), &lab.c, true)
        .await
        .unwrap();
    lab.agent(
        "chat-goal",
        LedgerCommand::GoalUpdate(
            serde_json::from_value(serde_json::json!({
                "goal_id": Uuid::new_v4(),
                "title": "Check the alternate report",
                "status": "active"
            }))
            .unwrap(),
        ),
    )
    .await
    .unwrap();
    finish(&lab, "owner-turn").await;
    planned(&lab).await;
    assert_eq!(pass(&lab, at(0, 10), ROOM).await.admitted, 1);
    assert!(text(&lab).await.contains("wrote the goal itself"));
    lab.finish().await;
}

#[tokio::test]
async fn a_stop_the_owners_pause_and_his_zero_keep_a_goal_at_rest() {
    let lab = Lab::new().await;
    let id = goal(&lab, "goal").await;
    finish(&lab, "owner-turn").await;
    assert_eq!(pass(&lab, at(0, 6), ROOM).await.admitted, 0);
    assert_eq!(waiting(&lab).await, 1);
    owner_text(&lab, "Which dataset is it?", true).await;
    lab.case.run_queued_turn(&lab.c, "question").await;
    lab.case.owner_stop(&lab.c).await;
    pass(&lab, at(0, 10), ROOM).await;
    pass(&lab, at(9, 10), ROOM).await;
    assert_eq!(waiting(&lab).await, 0);
    assert_eq!(
        lab.count("SELECT count(*) FROM ledger_system_continuations WHERE state='admitted'")
            .await,
        0
    );
    // He writes again: the goal goes on.
    owner_text(&lab, "Go on with the comparison.", true).await;
    run(&lab, "owner-wrote").await;
    pass(&lab, at(9, 6), ROOM).await;
    assert_eq!(waiting(&lab).await, 1);
    // Off is off, and stays so.
    let revision = status(&lab).await.policy_revision;
    let task = standing(&lab).await;
    lab.owner("off", policy(id, task, revision, 0))
        .await
        .unwrap();
    pass(&lab, at(9, 10), ROOM).await;
    pass(&lab, at(10, 10), ROOM).await;
    assert_eq!(waiting(&lab).await, 0);
    lab.owner("on", policy(id, task, revision + 1, 3))
        .await
        .unwrap();
    pass(&lab, at(11, 6), ROOM).await;
    assert_eq!(waiting(&lab).await, 1);
    // Limits the owner sets to 0 do the same.
    joined_long_ago(&lab).await;
    let none = LedgerSystemLimits {
        per_hour: 0,
        ..LedgerSystemLimits::DEFAULT
    };
    set_limits(&lab, none).await;
    assert_eq!(pass(&lab, at(11, 10), ROOM).await.admitted, 0);
    set_limits(&lab, LedgerSystemLimits::DEFAULT).await;
    // A paused goal is not worked on either.
    lab.owner(
        "pause-goal",
        LedgerCommand::GoalSet(GoalSet {
            target: GoalSetTarget::Edit {
                goal_id: id,
                expected_revision: 1,
            },
            position: None,
            tell_thread: false,
            fields: GoalFields {
                status: GoalStatus::Paused,
                ..fields()
            },
        }),
    )
    .await
    .unwrap();
    assert_eq!(pass(&lab, at(11, 10), ROOM).await.admitted, 0);
    assert_eq!(pass(&lab, at(12, 10), ROOM).await.admitted, 0);
    lab.finish().await;
}

/// The message of the session in line.
async fn in_line(lab: &Lab) -> Uuid {
    let id: String = sqlx::query_scalar(
        "SELECT message_id FROM ledger_continuations WHERE state='queued' AND message_id IS NOT NULL",
    )
    .fetch_one(&lab.store().pool)
    .await
    .unwrap();
    id.parse().unwrap()
}

#[tokio::test]
async fn the_owner_goes_first() {
    let lab = Lab::new().await;
    goal(&lab, "goal").await;
    planned(&lab).await;
    // His turn still runs: the session is not put in line.
    assert_eq!(pass(&lab, at(0, 10), ROOM).await.admitted, 0);
    finish(&lab, "owner-turn").await;
    assert_eq!(pass(&lab, at(0, 11), ROOM).await.admitted, 1);
    // He writes before it starts: it steps back, and his message is next.
    let session = in_line(&lab).await;
    owner_text(&lab, "Which dataset is it?", true).await;
    lab.case.assert_queued_turn_fenced(&lab.c, session).await;
    assert_eq!(status(&lab).await.wakes_used, 0);
    lab.case.run_queued_turn(&lab.c, "question").await;
    assert_ne!(lab.case.running_run(&lab.c).await.1, session);
    assert_eq!(pass(&lab, at(0, 12), ROOM).await.admitted, 0);
    finish(&lab, "question").await;
    // It was no session of the day, so the goal gets another start.
    assert_eq!(pass(&lab, at(0, 13), ROOM).await.admitted, 1);
    run(&lab, "session").await;
    lab.finish().await;
}

#[tokio::test]
async fn a_pause_or_switch_off_takes_a_session_out_of_the_line() {
    for switch in ["pause", "off"] {
        let lab = Lab::new().await;
        let id = goal(&lab, "goal").await;
        finish(&lab, "owner-turn").await;
        planned(&lab).await;
        assert_eq!(pass(&lab, at(0, 10), ROOM).await.admitted, 1);
        let command = if switch == "off" {
            policy(id, standing(&lab).await, 1, 0)
        } else {
            LedgerCommand::GoalSet(GoalSet {
                target: GoalSetTarget::Edit {
                    goal_id: id,
                    expected_revision: 1,
                },
                position: None,
                tell_thread: false,
                fields: GoalFields {
                    status: GoalStatus::Paused,
                    ..fields()
                },
            })
        };
        lab.owner(switch, command).await.unwrap();
        let queue = lab
            .store()
            .execution_window_queue_authenticated(lab.case.browser(), Some(&lab.c))
            .await
            .unwrap();
        lab.store()
            .withdraw_queued_execution_window_authenticated(
                lab.case.browser(),
                &lab.c,
                &queue[0].request_key,
                orkestr_v2_contracts::QueuedWindowWithdrawal::InputUnavailable,
            )
            .await
            .unwrap();
        for left in [
            "SELECT count(*) FROM ledger_continuations WHERE state<>'cancelled'",
            "SELECT count(*) FROM reasoning_inbox WHERE state='queued'",
            "SELECT count(*) FROM execution_window_queue WHERE state='queued'",
        ] {
            assert_eq!(lab.count(left).await, 0, "{switch}: {left}");
        }
        lab.finish().await;
    }
}

#[tokio::test]
async fn a_session_that_waited_too_long_is_planned_again() {
    let lab = Lab::new().await;
    goal(&lab, "goal").await;
    finish(&lab, "owner-turn").await;
    planned(&lab).await;
    let late = at(0, 22) - 5 * 60_000;
    assert_eq!(pass(&lab, late, ROOM).await.admitted, 1);
    let id: String =
        sqlx::query_scalar("SELECT id FROM ledger_system_continuations WHERE state='admitted'")
            .fetch_one(&lab.store().pool)
            .await
            .unwrap();
    let mut db = lab.store().pool.acquire().await.unwrap();
    for (now, may) in [(late + 60_000, true), (at(0, 22), false)] {
        let found = continuous::session::may_start(&mut db, &id, now).await;
        assert_eq!(found, Ok(may));
    }
    drop(db);
    // Core was busy for a while at noon: the run is refused, and the next pass plans it anew.
    let noon = now_ms() - 16 * 60_000;
    sqlx::query("UPDATE ledger_system_continuations SET admitted_ms=?")
        .bind(noon)
        .execute(&lab.store().pool)
        .await
        .unwrap();
    let session = in_line(&lab).await;
    lab.case.assert_queued_turn_fenced(&lab.c, session).await;
    assert_eq!(pass(&lab, at(1, 10), ROOM).await.admitted, 1);
    lab.finish().await;
}

#[tokio::test]
async fn chats_start_one_after_another() {
    let lab = Lab::new().await;
    goal(&lab, "goal").await;
    finish(&lab, "owner-turn").await;
    let other = lab.case.conversation("Other").await;
    let (browser, owner) = (lab.case.browser(), lab.case.owner());
    lab.store()
        .ledger_enroll(browser, owner, &other, true)
        .await
        .unwrap();
    lab.store()
        .set_task_center_goals(browser, owner, &other, true)
        .await
        .unwrap();
    lab.case.grant(&other).await;
    lab.owner(
        "other-goal",
        LedgerCommand::GoalSet(GoalSet {
            target: GoalSetTarget::Create {
                conversation_id: other,
            },
            position: None,
            tell_thread: false,
            fields: fields(),
        }),
    )
    .await
    .unwrap();
    planned(&lab).await;
    // Both are overdue, as after a restart.
    let now = at(0, 12);
    assert_eq!(pass(&lab, now, ROOM).await.admitted, 1);
    assert_eq!(pass(&lab, now + 4 * 60_000, ROOM).await.admitted, 0);
    assert_eq!(pass(&lab, now + 5 * 60_000, ROOM).await.admitted, 1);
    lab.finish().await;
}

#[tokio::test]
async fn only_checked_progress_of_the_session_itself_gives_a_second_one() {
    let lab = Lab::new().await;
    let goal = goal(&lab, "goal").await;
    finish(&lab, "owner-turn").await;
    planned(&lab).await;
    assert_eq!(pass(&lab, at(0, 10), ROOM).await.admitted, 1);
    run(&lab, "session").await;
    // Another turn of the chat has a checked result. It is not the session's.
    owner_text(&lab, "Compare the two datasets.", true).await;
    lab.case.run_queued_turn(&lab.c, "owner-asked").await;
    let result = verified_evidence(&lab, goal, standing(&lab).await, "asked").await;
    submit(&lab, "asked", result.clone()).await;
    finish(&lab, "owner-asked").await;
    assert_eq!(pass(&lab, at(0, 18), ROOM).await.admitted, 0);
    assert_eq!(status(&lab).await.wakes_used, 1);
    lab.finish().await;
}

#[tokio::test]
async fn two_failed_sessions_let_the_goal_rest_and_show_the_chat_as_stuck() {
    let lab = Lab::new().await;
    goal(&lab, "goal").await;
    finish(&lab, "owner-turn").await;
    planned(&lab).await;
    for day in 0..2 {
        assert_eq!(pass(&lab, at(day, 10), ROOM).await.admitted, 1, "{day}");
        let key = format!("session-{day}");
        lab.case.run_queued_turn(&lab.c, &key).await;
        lab.case.fail_turn(&lab.c).await;
        lab.store().ledger_observe(5).await.unwrap();
    }
    assert_eq!(pass(&lab, at(2, 10), ROOM).await.admitted, 0);
    assert_eq!(waiting(&lab).await, 0);
    assert_eq!(lab.count("SELECT count(*) FROM ledger_requests").await, 0);
    let today = lab
        .store()
        .today(lab.case.browser(), lab.case.owner(), &[])
        .await
        .unwrap();
    assert_eq!(today.stuck.unwrap().len(), 1);
    lab.finish().await;
}

#[tokio::test]
async fn a_question_that_passed_is_not_asked_again_and_a_dated_wait_ends() {
    let lab = Lab::new().await;
    goal(&lab, "goal").await;
    finish(&lab, "owner-turn").await;
    planned(&lab).await;
    let task = standing(&lab).await;
    assert_eq!(pass(&lab, at(0, 10), ROOM).await.admitted, 1);
    lab.case.run_queued_turn(&lab.c, "session").await;
    lab.open("ask", ask("dataset", Some(task))).await;
    finish(&lab, "session").await;
    sqlx::query("UPDATE ledger_requests SET expires_ms=?,created_ms=?")
        .bind(at(1, 8))
        .bind(at(0, 10))
        .execute(&lab.store().pool)
        .await
        .unwrap();
    for day in [1, 2, 9] {
        assert_eq!(pass(&lab, at(day, 10), ROOM).await.admitted, 0, "{day}");
    }
    sqlx::query("DELETE FROM ledger_requests")
        .execute(&lab.store().pool)
        .await
        .unwrap();
    let day = |days| {
        jiff::Timestamp::from_millisecond(at(days, 10))
            .unwrap()
            .strftime("%Y-%m-%d")
            .to_string()
    };
    sqlx::query(
        "INSERT INTO ledger_work_fields(owner_id,conversation_id,task_id,fields)
         SELECT owner_id,conversation_id,id,json_object('next_check',json_object('kind','date',
           'date',?2,'timezone','Europe/Berlin'),'wait',json('{\"kind\":\"conditions\",\"conditions\":[{}]}'))
         FROM ledger_tasks WHERE id=?1",
    )
    .bind(task.to_string())
    .bind(day(3))
    .execute(&lab.store().pool)
    .await
    .unwrap();
    assert_eq!(pass(&lab, at(2, 10), ROOM).await.admitted, 0);
    assert_eq!(pass(&lab, at(3, 10), ROOM).await.admitted, 1);
    lab.finish().await;
}

#[tokio::test]
async fn going_back_takes_every_waiting_start_out() {
    let lab = Lab::new().await;
    goal(&lab, "one").await;
    goal(&lab, "two").await;
    finish(&lab, "owner-turn").await;
    planned(&lab).await;
    assert_eq!(pass(&lab, at(0, 10), ROOM).await.admitted, 1);
    assert_eq!(waiting(&lab).await, 1);
    let docs = include_str!("../../../../../../docs/v2/task-ledger-architecture.md");
    let sql = docs.split("```sql").nth(1).unwrap().split("```").next();
    let mut db = lab.store().pool.acquire().await.unwrap();
    sqlx::raw_sql(sql.unwrap()).execute(&mut *db).await.unwrap();
    drop(db);
    for left in [
        "SELECT count(*) FROM ledger_system_continuations WHERE state='scheduled'",
        "SELECT count(*) FROM ledger_continuations WHERE state<>'cancelled'",
        "SELECT count(*) FROM execution_window_queue WHERE state='queued'",
    ] {
        assert_eq!(lab.count(left).await, 0, "{left}");
    }
    lab.finish().await;
}
