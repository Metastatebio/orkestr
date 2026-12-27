use super::{
    outcomes::{finish, follow_up, status, submit},
    *,
};

async fn allowance(lab: &Lab) -> (u8, u32) {
    let current = status(lab).await;
    (current.max_wakes, current.wakes_used)
}

#[tokio::test]
async fn the_daily_number_is_the_owners_and_todays_count_survives_a_change() {
    let lab = Lab::new().await;
    let (id, task) = setup(&lab, 3).await;
    assert_eq!(allowance(&lab).await, (3, 0));
    let mut omitted = serde_json::to_value(policy(id, task, 1, 1)).unwrap();
    omitted.as_object_mut().unwrap().remove("max_wakes");
    assert!(serde_json::from_value::<LedgerCommand>(omitted).is_err());
    assert!(lab
        .owner("more-than-a-day-has", policy(id, task, 1, 4))
        .await
        .is_err());
    lab.owner("one-a-day", policy(id, task, 1, 1))
        .await
        .unwrap();

    let mut first = evidence(&lab, id, task, "first").await;
    first.expected_policy_revision = 2;
    let first = submit(&lab, "first-result", first).await;
    lab.agent("first-next", next(&first)).await.unwrap();
    follow_up(&lab, "first-session").await;
    assert_eq!(allowance(&lab).await, (1, 1));
    assert_eq!(
        lab.agent("agent-extension", policy(id, task, 2, 2)).await,
        Err(ResourceError::Unauthorized)
    );
    lab.owner("off", policy(id, task, 2, 0)).await.unwrap();
    assert_eq!(allowance(&lab).await, (0, 1));
    lab.owner("on", policy(id, task, 3, 1)).await.unwrap();
    assert_eq!(allowance(&lab).await, (1, 1));
    next_day(&lab).await;
    assert_eq!(allowance(&lab).await, (1, 0));
    finish(&lab, "first-session-ended").await;
    lab.finish().await;
}
