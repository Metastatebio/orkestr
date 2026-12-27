//! Goal sessions are runs of one ordinary timer of the chat.
use super::*;
use crate::timers::{
    authority::{DurableTimerEnable, TEST_TIMER_CLOCK_MS},
    TimerControl, TimerControlRequest, TimerEnableRequest,
};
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

async fn set(lab: &Lab, sql: &str) {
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
async fn a_late_run_is_left_out_and_a_waiting_one_gives_way() {
    let lab = Lab::new().await;
    let id = goal(&lab, "Goal").await;
    pass(&lab, lab_now()).await;
    let (due, _) = planned(&lab).await;
    assert!(pass(&lab, due + 2 * HOUR + 1).await.is_empty());
    let (next, _) = planned(&lab).await;
    assert!(next > due + 20 * HOUR);

    // The chat is busy: the run waits in line until the owner writes.
    let held = "SELECT count(*) FROM ordinary_input_holds";
    assert_eq!(pass(&lab, next).await.len(), 1);
    pass(&lab, next + 1).await;
    assert_eq!(lab.count(held).await, 0);
    owner_writes(&lab).await;
    assert!(pass(&lab, next + 2).await.is_empty());
    assert_eq!(lab.count(held).await, 1);
    let (due, _) = planned(&lab).await;
    assert!(due > next + 20 * HOUR, "it comes again the next day");

    // So does the run of a goal that was paused meanwhile.
    assert_eq!(pass(&lab, due).await.len(), 1);
    let paused = json!({"title": "Goal", "status": "paused"});
    lab.agent("pause", update(id, paused)).await.unwrap();
    pass(&lab, due + 1).await;
    assert_eq!(lab.count(held).await, 2);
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
    set(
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
        request_key: "three-times".into(),
        label: "work on goals".into(),
        schedule: AgentTimerSchedule::Calendar {
            timezone: "Europe/Berlin".into(),
            weekdays: vec![],
            start_minute: 9 * 60 + 5,
            end_minute: 17 * 60 + 5,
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
        ..change
    };
    assert_ne!(upsert(&once).await, before.namespace);
    lab.finish().await;
}
