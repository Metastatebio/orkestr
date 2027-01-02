use super::{super::weekly::draft_weekly_overview, *};
use crate::ledger::tests_fixture::*;
use orkestr_v2_contracts::{InputAuthor, SidebarKey};
use serde_json::json;

const LINK: &str = "https://core.example.test/#ledger";

fn at(text: &str) -> i64 {
    text.parse::<jiff::Timestamp>().unwrap().as_millisecond()
}

fn setting(conversation: ConversationId) -> WeeklyOverview {
    WeeklyOverview {
        conversation,
        timezone: "Europe/Berlin".into(),
        weekday: 1,
        minute_of_day: 480,
    }
}

#[test]
fn the_list_is_due_at_six_in_the_evening_in_berlin() {
    let setting = setting(ConversationId(Uuid::new_v4()));
    let key = |day: &str, end| Some(format!("weekly-overview:needs-you:{day}:{}", at(end)));
    // 18:00 in Berlin is 17:00Z in winter and 16:00Z in summer.
    for (now, expected) in [
        ("2026-12-30T16:59:59Z", None),
        (
            "2026-12-30T17:00:00Z",
            key("2026-12-30", "2026-12-30T21:00:00Z"),
        ),
        (
            "2026-12-30T17:29:59Z",
            key("2026-12-30", "2026-12-30T21:00:00Z"),
        ),
        ("2026-12-30T17:30:00Z", None),
        (
            "2027-07-05T16:00:00Z",
            key("2027-07-05", "2027-07-05T20:00:00Z"),
        ),
    ] {
        assert_eq!(due(&setting, at(now)).unwrap(), expected, "{now}");
    }
}

#[test]
fn a_long_list_is_cut_and_an_empty_one_says_nothing() {
    assert_eq!(compose(&[], LINK), Ok(None));
    let items: Vec<_> = (1..=14)
        .map(|n| Item {
            question: true,
            number: Some(n),
            chat: "Synthetic\nchat".to_owned(),
            text: format!("Question {n}? ä"),
            choices: String::new(),
        })
        .collect();
    let text = compose(&items, LINK).unwrap().unwrap();
    assert_eq!(text.lines().count(), 1 + 2 * 14 + 1);
    assert!(text.starts_with("*Waiting for you*\n\n1 · Synthetic chat: Question 1? ä\n\n2 · "));
    assert!(text.ends_with(&format!(
        "ä\n\n+2 more\n\nPut the number in front of your answer. Several at once is fine.\nList: {LINK}"
    )));
    let mut items = items;
    // A long text is whole, and shorter only in a list that is too long for a post.
    let long = "ä".repeat(1_900);
    items[0].text = long.clone();
    assert!(compose(&items, LINK).unwrap().unwrap().contains(&long));
    for item in &mut items[1..8] {
        item.text = long.clone();
        item.choices = "a) Yes / b) No".to_owned();
    }
    let text = compose(&items, LINK).unwrap().unwrap();
    assert!(text.contains(&format!(
        "2 · Synthetic chat: {}… a) Yes / b) No",
        "ä".repeat(600)
    )));
    // No number is shown: the line about numbers goes too.
    items[0].number = None;
    let text = compose(&items, LINK).unwrap().unwrap();
    assert!(
        text.contains(" Several at once is fine.\nAnswer a line without a number in its chat.\n")
    );
    for item in &mut items[..12] {
        item.number = None;
    }
    let text = compose(&items, LINK).unwrap().unwrap();
    assert!(text.contains("\n\nAnswer a line without a number in its chat.\n"));
}

#[test]
fn only_the_prefix_of_the_replies_is_left_out_of_a_name() {
    for (name, short) in [
        ("Helper-garden", "garden"),
        ("helper-two words", "two words"),
        ("Helper", "Helper"),
        ("Helper-", "Helper-"),
        ("Helpers-garden", "Helpers-garden"),
        ("Garden helper-x", "Garden helper-x"),
        ("Hälp-garden", "Hälp-garden"),
    ] {
        assert_eq!(short_name(name, "helper"), short, "{name}");
    }
}

#[tokio::test]
async fn a_chat_has_its_short_name_only_where_it_stays_unique() {
    let lab = Lab::new().await;
    let owner = lab.case.owner().to_string();
    for name in ["Helper-Garden", "Helper-Books", "books"] {
        lab.case.conversation(name).await;
    }
    let mut c = lab.store().pool.acquire().await.unwrap();
    let item = |chat: &str| Item {
        question: true,
        number: Some(1),
        chat: chat.to_owned(),
        text: String::new(),
        choices: String::new(),
    };
    let setting = setting(lab.c.clone());
    let chats = async |c: &mut Conn| {
        let mut items = vec![item("Helper-Garden"), item("Helper-Books")];
        shorten(c, &owner, &setting, &mut items).await.unwrap();
        items.into_iter().map(|item| item.chat).collect::<Vec<_>>()
    };
    assert_eq!(chats(&mut c).await, ["Helper-Garden", "Helper-Books"]);
    for sql in [
        "PRAGMA foreign_keys=OFF".to_owned(),
        format!(
            "INSERT INTO whatsapp_egress_policies(binding_id,owner_id,conversation_id,binding_generation,revision,reply_prefix,reviewed_selector_digest)
             VALUES('egress','{owner}','{}',1,1,'helper:','{}')",
            lab.c,
            "0".repeat(64)
        ),
    ] {
        sqlx::query(&sql).execute(&mut *c).await.unwrap();
    }
    assert_eq!(chats(&mut c).await, ["Garden", "Helper-Books"]);
    drop(c);
    lab.finish().await;
}

#[tokio::test]
async fn only_what_still_waits_is_listed_and_only_when_something_is_new() {
    let lab = Lab::new().await;
    let setting = setting(lab.c.clone());
    let tomorrow = read::owner_date(now_ms() + 24 * 60 * 60 * 1000);
    let evening = |day: i64| {
        let zone = "Europe/Berlin";
        zoned::next(
            zone,
            None,
            MINUTE_OF_DAY,
            now_ms() + day * 24 * 60 * 60 * 1000,
        )
        .unwrap()
    };
    let draft = async |now| {
        let mut c = lab.store().pool.acquire().await.unwrap();
        let draft = draft_needs_you(&mut c, lab.case.owner(), &setting, LINK, now).await;
        draft.unwrap()
    };
    let write = async |now| {
        let draft = draft(now).await.unwrap();
        let mut tx = lab.store().pool.begin().await.unwrap();
        let (owner, chat) = (lab.case.owner().to_string(), lab.c.to_string());
        crate::conversation_posts::insert_core_alert_post(
            &mut tx, &owner, &chat, &draft.0, &draft.1, now,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        draft.1
    };
    assert_eq!(draft(evening(0)).await, None, "nothing is open");

    // A blocker on the owner is listed; one on somebody else is not.
    let id = LedgerGoalId(Uuid::new_v4());
    let goal = |fields: serde_json::Value| {
        let mut fields = fields;
        fields["kind"] = json!("goal.update");
        fields["goal_id"] = json!(id);
        serde_json::from_value::<LedgerCommand>(fields).unwrap()
    };
    let blockers = json!([{"text": "Sign the form", "owner": "owner"},
        {"text": "Send the file", "owner": "person:Somebody"}]);
    let fields = json!({"title": "Goal", "status": "active", "blockers": blockers});
    lab.agent("goal", goal(fields)).await.unwrap();
    let text = write(evening(0)).await;
    assert!(text.contains(": Sign the form\n") && !text.contains("Send the file"));
    assert_eq!(draft(evening(0) + 60_000).await, None, "once a day");
    assert_eq!(draft(evening(1)).await, None, "nothing new");

    assert_eq!(draft(evening(4)).await, None, "no question is open");

    // A question does not hide the other waits of its chat. A blocker that names it is said once.
    let open = lab.open("ask", ask("form", None)).await;
    let text = draft(evening(1)).await.unwrap().1;
    let number = open.short_ref.trim_start_matches("R-");
    assert!(text.contains(&format!("\n{number} · ")));
    assert!(text.contains(": Which value for form?\n") && text.contains(": Sign the form\n"));
    let named = |n: &str| {
        let blockers = json!([{"text": format!("Sign the form ({n})"), "owner": "owner"}]);
        goal(json!({"blockers": blockers}))
    };
    lab.agent("other", named(&format!("{}0", open.short_ref)))
        .await
        .unwrap();
    assert!(draft(evening(1)).await.unwrap().1.contains("Sign the form"));
    lab.agent("named", named(&open.short_ref)).await.unwrap();

    // The earliest deadline is first. What Core asked about a stopped continuation is not listed.
    let end = evening(3) + 24 * 60 * 60 * 1000;
    for (key, expires_ms) in [
        ("late", Some(end)),
        ("soon", Some(end - 1)),
        ("system-hop:x", None),
    ] {
        let ask = RequestOpen {
            expires_ms,
            ..ask(key, None)
        };
        lab.open(key, ask).await;
    }
    let text = write(evening(1)).await;
    let line = |key: &str| text.find(&format!(": Which value for {key}?\n"));
    assert!(line("soon").unwrap() < line("late").unwrap());
    assert!(line("late").unwrap() < line("form").unwrap());
    assert_eq!(line("system-hop:x"), None);
    assert!(!text.contains("Sign the form"));
    // Nothing is new: the open questions are listed again on the third day.
    assert_eq!(draft(evening(2)).await, None);
    assert_eq!(draft(evening(3)).await, None);
    let again = draft(evening(4)).await.unwrap().1;
    assert!(again.contains(": Which value for form?\n"));
    assert!(again.lines().all(|line| text.contains(line)), "{again}");

    // Only the blocker beside a question is gone: nothing new.
    lab.agent("beside", named("another day")).await.unwrap();
    assert!(write(evening(4)).await.contains("\nAnswer a line without"));
    lab.agent("gone", named(&open.short_ref)).await.unwrap();
    assert_eq!(draft(evening(5)).await, None);

    // The blocker is back when its question is answered.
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
    assert!(draft(evening(2)).await.unwrap().1.contains("Sign the form"));

    // Postponed: out until its date.
    let revision: i64 = lab.count("SELECT revision FROM ledger_goals").await;
    let wait = json!({"kind": "work.fields.update", "subject": {"kind": "goal", "id": id},
        "expected_revision": revision,
        "next_check": {"kind": "date", "date": tomorrow, "timezone": "Europe/Berlin"}});
    lab.owner("wait", serde_json::from_value(wait).unwrap())
        .await
        .unwrap();
    let mut c = lab.store().pool.acquire().await.unwrap();
    let owner = lab.case.owner().to_string();
    assert_eq!(open_items(&mut c, &owner, 0).await, 2);
    assert_eq!(open_items(&mut c, &owner, 1).await, 3);
    drop(c);

    // A hidden chat is in neither list: no question, no blocker, no goal.
    hide(&lab, true).await;
    let monday = zoned::next("Europe/Berlin", Some(1), 480, now_ms()).unwrap();
    let mut c = lab.store().pool.acquire().await.unwrap();
    assert_eq!(open_items(&mut c, &owner, 1).await, 0);
    let week = draft_weekly_overview(&mut c, lab.case.owner(), &setting, LINK, monday);
    let (_, text) = week.await.unwrap().unwrap();
    assert!(text.contains("No active goals.\nNothing needs you.\n"));
    drop(c);
    lab.finish().await;
}

/// At its limit a chat has one plain line, until the owner writes there. Then its checks run again.
#[tokio::test]
async fn a_chat_stopped_by_its_limit_is_listed_until_the_owner_writes() {
    use crate::ledger::tests_system_rules::*;
    let mut lab = Lab::new().await;
    let owner = lab.case.owner().to_string();
    let texts = async |lab: &Lab| -> Vec<String> {
        let mut c = lab.store().pool.acquire().await.unwrap();
        let items = open(&mut c, &owner, now_ms()).await.unwrap();
        items.into_iter().map(|item| item.text).collect()
    };
    let (sup, tasks, _) = at_the_limit(&mut lab).await;
    let last = lab.count("SELECT max(admitted_ms) FROM ledger_system_continuations");
    let line = stopped_line(last.await);
    // Two checks were stopped and Core asked its question: one line, not the question.
    assert_eq!(texts(&lab).await, [line.as_str()]);
    hide(&lab, true).await;
    assert_eq!(texts(&lab).await, [""; 0]);
    hide(&lab, false).await;

    // Limits of 0 that nobody chose still start a few tasks and stop. Those of the owner are off.
    for (chosen, listed) in [(0, 1), (now_ms() * 2, 0)] {
        let sql = "INSERT OR REPLACE INTO ledger_system_limits
            SELECT owner_id,conversation_id,0,0,0,? FROM ledger_enrollments";
        let zeros = sqlx::query(sql).bind(chosen);
        zeros.execute(&lab.store().pool).await.unwrap();
        assert_eq!(texts(&lab).await.len(), listed);
    }
    let default = sqlx::query("DELETE FROM ledger_system_limits");
    default.execute(&lab.store().pool).await.unwrap();

    // The chat withdraws the question: still stopped, still listed.
    let cancel = json!({"kind": "request.cancel", "request_id": direction(&lab).await.id});
    lab.agent("withdraw", serde_json::from_value(cancel).unwrap())
        .await
        .unwrap();
    assert_eq!(texts(&lab).await, [line.as_str()]);

    lab.message("go", "continue", Some(InputAuthor::Owner))
        .await;
    assert_eq!(texts(&lab).await, [""; 0]);
    scheduled_wait(&lab, "again", tasks[3]).await;
    due_now(lab.store()).await;
    let tick = sup.advance_ledger_system(false, &[]).await.unwrap();
    assert_eq!((tick.admitted, tick.closed), (1, 0));
    assert_eq!(texts(&lab).await, [""; 0]);
    lab.finish().await;
}

async fn hide(lab: &Lab, hidden: bool) {
    let (browser, owner) = (lab.case.browser(), lab.case.owner());
    let key = SidebarKey::V2(lab.c.clone());
    let set = lab
        .store()
        .set_sidebar_hidden(browser, owner, &key, hidden, None);
    assert!(set.await.unwrap());
}

async fn open_items(c: &mut Conn, owner: &str, days: i64) -> usize {
    let now = now_ms() + days * 24 * 60 * 60 * 1000;
    open(c, owner, now).await.unwrap().len()
}
