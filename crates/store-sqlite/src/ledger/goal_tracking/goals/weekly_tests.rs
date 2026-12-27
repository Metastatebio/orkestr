use super::*;
use crate::ledger::tests_fixture::*;
use jiff::{tz::TimeZone, Timestamp};
use orkestr_v2_application::runtime::RuntimeStoreError;

const LINK: &str = "https://core.example.test/#ledger";

fn at(text: &str) -> i64 {
    text.parse::<Timestamp>().unwrap().as_millisecond()
}

fn setting(conversation: ConversationId) -> WeeklyOverview {
    WeeklyOverview {
        conversation,
        timezone: "Europe/Berlin".into(),
        weekday: 1,
        minute_of_day: 480,
    }
}

fn row(
    title: &str,
    status: GoalStatus,
    due: Option<&str>,
    changed: bool,
) -> (String, String, bool) {
    let state = GoalState {
        title: title.into(),
        status,
        due: due.map(str::to_owned),
        ..GoalState::default()
    };
    let chat = "Synthetic chat".into();
    (serde_json::to_string(&state).unwrap(), chat, changed)
}

#[test]
fn the_overview_is_due_from_monday_morning_to_tuesday_noon_in_berlin() {
    let setting = setting(ConversationId(Uuid::new_v4()));
    let key = |week: &str, end| Some(format!("weekly-overview:{week}:{}", at(end)));
    let week = key("2026-W53", "2026-12-29T11:00:00Z");
    // 08:00 in Berlin is 07:00Z in winter and 06:00Z in summer.
    for (now, due) in [
        ("2026-12-28T06:59:59Z", None),
        ("2026-12-28T07:00:00Z", week.clone()),
        ("2026-12-29T10:59:59Z", week),
        ("2026-12-29T11:00:00Z", None),
        ("2027-01-03T12:00:00Z", None),
        ("2027-07-05T05:59:59Z", None),
        (
            "2027-07-05T06:00:00Z",
            key("2027-W27", "2027-07-06T10:00:00Z"),
        ),
    ] {
        assert_eq!(setting.due(at(now)).unwrap(), due, "{now}");
    }
    for (weekday, minute_of_day, timezone) in [
        (0, 480, "Europe/Berlin"),
        (1, 1440, "Europe/Berlin"),
        (1, 480, "Nowhere"),
    ] {
        let wrong = WeeklyOverview {
            weekday,
            minute_of_day,
            timezone: timezone.into(),
            ..setting.clone()
        };
        assert_eq!(wrong.due(0), Err(ResourceError::Invalid));
    }
}

#[test]
fn late_and_changed_goals_are_named_and_the_rest_is_counted() {
    let active = GoalStatus::Active;
    let goals = [
        row("Ship the\nreport\u{7}", active, Some("2026-12-20"), true),
        row("Ten samples", active, Some("2027-01-31"), true),
        row("Quiet", active, None, false),
        row("Reached", GoalStatus::Done, None, true),
    ];
    assert_eq!(
        compose(&goals, "2026-12-28", 2, LINK).unwrap(),
        format!(
            "*Goals this week*\n\
             1 reached this week · 1 late · 1 on time · 1 without a date\n\
             Late: Ship the report (Synthetic chat), by 20.12.2026\n\
             New or changed: Ten samples (Synthetic chat), by 31.01.2027\n\
             2 questions need you.\n\
             List: {LINK}"
        )
    );
    assert_eq!(
        compose(&[], "2026-12-28", 0, LINK).unwrap(),
        format!("*Goals this week*\nNo active goals.\nNothing needs you.\nList: {LINK}")
    );
    let long = row(&"ä".repeat(200), active, Some("2026-12-20"), false);
    let text = compose(&vec![long; 40], "2026-12-28", 1, LINK).unwrap();
    assert_eq!(text.lines().count(), 12);
    assert!(text.contains("\n+33 more\n1 question needs you.\n"));
}

#[tokio::test]
async fn only_a_goal_that_became_done_this_week_counts_as_reached() {
    let lab = Lab::new().await;
    let id = LedgerGoalId(Uuid::new_v4());
    for (key, fields) in [
        (
            "open",
            serde_json::json!({"title": "Synthetic goal", "status": "active"}),
        ),
        ("done", serde_json::json!({"status": "done"})),
    ] {
        let mut command = fields;
        command["kind"] = "goal.update".into();
        command["goal_id"] = serde_json::json!(id);
        let command = serde_json::from_value(command).unwrap();
        lab.agent(key, command).await.unwrap();
    }
    let now = now_ms();
    let today = Timestamp::from_millisecond(now)
        .unwrap()
        .to_zoned(TimeZone::UTC);
    let due = WeeklyOverview {
        weekday: today.date().weekday().to_monday_one_offset() as u8,
        minute_of_day: 0,
        timezone: "UTC".into(),
        ..setting(lab.c.clone())
    };
    let text = |now| {
        let (lab, due) = (&lab, &due);
        async move {
            let mut c = lab.store().pool.acquire().await.unwrap();
            let owner = lab.case.owner();
            let draft = draft_weekly_overview(&mut c, owner, due, LINK, now).await;
            draft.unwrap().unwrap().1
        }
    };
    assert!(text(now).await.contains("1 reached this week"));
    // Edited a week later: not reached again.
    let note = serde_json::json!({"kind": "goal.update", "goal_id": id, "progress": "Late note"});
    lab.agent("note", serde_json::from_value(note).unwrap())
        .await
        .unwrap();
    sqlx::query("UPDATE ledger_goals SET state=json_set(state,'$.done_ms',?)")
        .bind(now - 8 * DAY_MS)
        .execute(&lab.store().pool)
        .await
        .unwrap();
    assert!(text(now).await.contains("No active goals."));
    lab.finish().await;
}

#[tokio::test]
async fn a_paused_task_hides_no_late_goal_and_a_goal_created_as_done_is_reached() {
    let lab = Lab::new().await;
    let fields = |title: &str, status| GoalFields {
        title: title.into(),
        objective: "Synthetic outcome".into(),
        status,
        progress: None,
        next_step: None,
    };
    let create = |fields| {
        LedgerCommand::GoalSet(GoalSet {
            target: GoalSetTarget::Create {
                conversation_id: lab.c.clone(),
            },
            position: None,
            tell_thread: false,
            fields,
        })
    };
    let done = create(fields("Owner done", GoalStatus::Done));
    lab.owner("owner-done", done).await.unwrap();
    for (key, more) in [
        ("agent-done", serde_json::json!({"status": "done"})),
        (
            "late",
            serde_json::json!({"status": "active", "due": "2020-01-31"}),
        ),
    ] {
        let mut command = more;
        command["kind"] = "goal.update".into();
        command["goal_id"] = serde_json::json!(Uuid::new_v4());
        command["title"] = key.into();
        lab.agent(key, serde_json::from_value(command).unwrap())
            .await
            .unwrap();
    }
    let task = lab.task("step").await;
    let late: String = sqlx::query_scalar(
        "SELECT id FROM ledger_goals WHERE json_extract(state,'$.title')='late'",
    )
    .fetch_one(&lab.store().pool)
    .await
    .unwrap();
    let link = LedgerCommand::TaskSetGoal(TaskSetGoal {
        task_id: task,
        expected_revision: lab.detail(task).await.task.revision,
        goal_id: Some(LedgerGoalId(Uuid::parse_str(&late).unwrap())),
    });
    lab.owner("link", link).await.unwrap();
    lab.owner("pause", control(task, TaskControlOp::Pause, None))
        .await
        .unwrap();
    let now = now_ms();
    let today = Timestamp::from_millisecond(now)
        .unwrap()
        .to_zoned(TimeZone::UTC);
    let due = WeeklyOverview {
        weekday: today.date().weekday().to_monday_one_offset() as u8,
        minute_of_day: 0,
        timezone: "UTC".into(),
        ..setting(lab.c.clone())
    };
    let mut c = lab.store().pool.acquire().await.unwrap();
    let draft = draft_weekly_overview(&mut c, lab.case.owner(), &due, LINK, now).await;
    let text = draft.unwrap().unwrap().1;
    drop(c);
    assert!(text.contains("2 reached this week · 1 late"), "{text}");
    lab.finish().await;
}

#[tokio::test]
async fn two_triggers_and_a_restart_write_one_post() {
    let lab = Lab::new().await;
    let store = lab
        .store()
        .authorize_timer_supervisor(lab.case.token())
        .await
        .unwrap();
    let now = now_ms();
    let today = Timestamp::from_millisecond(now)
        .unwrap()
        .to_zoned(TimeZone::UTC);
    let mut due = WeeklyOverview {
        conversation: lab.c.clone(),
        weekday: today.date().weekday().to_monday_one_offset() as u8,
        minute_of_day: 0,
        timezone: "UTC".into(),
    };
    let unknown = WeeklyOverview {
        conversation: ConversationId(Uuid::new_v4()),
        ..due.clone()
    };
    assert_eq!(
        store.post_weekly_overview(&unknown, LINK).await,
        Err(RuntimeStoreError::Conflict)
    );
    assert!(store.post_weekly_overview(&due, LINK).await.unwrap());
    assert!(!store.post_weekly_overview(&due, LINK).await.unwrap());
    store.retire_timer_supervisor().await.unwrap();
    let restarted = lab
        .store()
        .authorize_timer_supervisor(lab.case.token())
        .await
        .unwrap();
    assert!(!restarted.post_weekly_overview(&due, LINK).await.unwrap());
    assert_eq!(
        lab.count("SELECT count(*) FROM conversation_posts WHERE delivered_ms IS NULL")
            .await,
        1
    );
    // An ordinary session cannot write it.
    assert_eq!(
        lab.store().post_weekly_overview(&due, LINK).await,
        Err(RuntimeStoreError::Unavailable)
    );
    // One a week, whatever the chat: a changed setting waits for the next week.
    due.conversation = ConversationId(Uuid::new_v4());
    assert!(!restarted.post_weekly_overview(&due, LINK).await.unwrap());
    lab.finish().await;
}
