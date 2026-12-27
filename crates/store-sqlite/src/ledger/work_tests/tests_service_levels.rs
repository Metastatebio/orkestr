//! Service levels: what one answer and one event change, and the inbox entry
//! of a broken level.
use super::tests_fixture::*;
use orkestr_v2_contracts::task_center::ServiceLevels;

async fn read(lab: &Lab) -> ServiceLevels {
    lab.store().check_service_levels().await.unwrap().unwrap()
}

fn count(read: &ServiceLevels, what: &str, outcome: &str) -> i64 {
    read.counts
        .iter()
        .find(|count| count.what == what && count.outcome == outcome)
        .map_or(0, |count| count.value)
}

fn value(read: &ServiceLevels, name: &str) -> Option<f64> {
    read.levels
        .iter()
        .find(|level| level.name == name)
        .unwrap()
        .value
}

const OPEN_ENTRIES: &str =
    "SELECT count(*) FROM operator_alerts WHERE source='core:service-levels' AND state='firing'";

#[tokio::test]
async fn one_answer_changes_the_counts_by_one_and_a_late_one_breaks_the_level_until_it_is_old() {
    let lab = Lab::new().await;
    let first = lab.open("ask-1", ask("first", None)).await;
    let second = lab.open("ask-2", ask("second", None)).await;
    let before = read(&lab).await;
    assert_eq!(count(&before, "open_requests", "all"), 2);
    assert_eq!(value(&before, "answer_recorded"), None);
    lab.owner("answer-1", respond(first.id, first.revision, text("One")))
        .await
        .unwrap();
    let after = read(&lab).await;
    assert_eq!(count(&after, "open_requests", "all"), 1);
    assert_eq!(count(&after, "answers", "web"), 1);
    assert_eq!(value(&after, "answer_recorded"), Some(100.0));
    assert_eq!(value(&after, "answered_still_open"), Some(0.0));
    assert_eq!(lab.count(OPEN_ENTRIES).await, 0);

    // The owner's message came a minute before Core recorded it as the answer.
    let message = lab
        .message(
            "late",
            "Two",
            Some(orkestr_v2_contracts::InputAuthor::Owner),
        )
        .await;
    sqlx::query("UPDATE events SET occurred_at=strftime('%Y-%m-%dT%H:%M:%fZ','now','-60 seconds') WHERE message_id=?")
        .bind(message.to_string())
        .execute(&lab.store().pool)
        .await
        .unwrap();
    let answer = respond(second.id, second.revision, text("Two"));
    lab.whatsapp("answer-2", answer, message).await.unwrap();
    let late = read(&lab).await;
    assert_eq!(count(&late, "answers", "whatsapp"), 1);
    assert_eq!(value(&late, "answer_recorded"), Some(50.0));
    assert_eq!(lab.count(OPEN_ENTRIES).await, 1);
    read(&lab).await;
    let opened = "SELECT count FROM operator_alerts WHERE source='core:service-levels'";
    assert_eq!(lab.count(opened).await, 1, "one entry, not one per minute");

    // Met again: the message now counts as sent right before the answer.
    sqlx::query(
        "UPDATE events SET occurred_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE message_id=?",
    )
    .bind(message.to_string())
    .execute(&lab.store().pool)
    .await
    .unwrap();
    read(&lab).await;
    assert_eq!(lab.count(OPEN_ENTRIES).await, 0);

    // A recorded answer that never closed its request is a miss.
    sqlx::query("DROP TRIGGER ledger_responses_fixed")
        .execute(&lab.store().pool)
        .await
        .unwrap();
    let stuck = "UPDATE ledger_responses SET validation='pending',created_ms=created_ms-20000,source_message_id=NULL,request_revision=9 WHERE request_id=?";
    let id = second.id.to_string();
    sqlx::query(stuck)
        .bind(&id)
        .execute(&lab.store().pool)
        .await
        .unwrap();
    assert_eq!(value(&read(&lab).await, "answer_recorded"), Some(50.0));
    assert_eq!(lab.count(OPEN_ENTRIES).await, 1);

    // Nothing left to measure says nothing: the entry stays as it is.
    sqlx::query("UPDATE ledger_responses SET created_ms=1")
        .execute(&lab.store().pool)
        .await
        .unwrap();
    assert_eq!(value(&read(&lab).await, "answer_recorded"), None);
    assert_eq!(lab.count(OPEN_ENTRIES).await, 1);
    lab.finish().await;
}
