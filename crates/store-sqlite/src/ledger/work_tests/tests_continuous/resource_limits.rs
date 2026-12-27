use super::{
    outcomes::{finish, follow_up, set_limits, status, submit},
    *,
};

#[tokio::test]
async fn continuous_respects_owner_hourly_and_daily_caps_across_ordinary_and_goal_wakes() {
    for (limits, expected) in [
        (
            LedgerSystemLimits {
                per_hour: 1,
                per_day: 4,
                max_hops: 3,
            },
            "hourly_limit",
        ),
        (
            LedgerSystemLimits {
                per_hour: 4,
                per_day: 1,
                max_hops: 3,
            },
            "daily_limit",
        ),
    ] {
        let lab = Lab::new().await;
        let (goal, task) = setup(&lab, 3).await;
        set_limits(&lab, limits).await;
        let other = lab.task("ordinary").await;
        lab.agent("ordinary-wait", wait(other, now_ms() + 60_000))
            .await
            .unwrap();
        sqlx::query("UPDATE ledger_system_continuations SET due_ms=1")
            .execute(&lab.store().pool)
            .await
            .unwrap();
        follow_up(&lab, "ordinary-wake").await;
        let result = submit(&lab, "result", evidence(&lab, goal, task, "fresh").await).await;
        lab.agent("next", next(&result)).await.unwrap();
        finish(&lab, "await-goal-wake").await;
        let sup = lab
            .store()
            .authorize_timer_supervisor(lab.case.token())
            .await
            .unwrap();
        let tick = day_pass(&sup, true).await.unwrap();
        assert_eq!((tick.admitted, tick.deferred), (0, 1));
        let current = status(&lab).await;
        assert_eq!(current.hold, None);
        assert!(current.next_ms.unwrap() > now_ms());
        let why: String = sqlx::query_scalar(
            "SELECT deferral FROM ledger_system_continuations WHERE state='scheduled'",
        )
        .fetch_one(&lab.store().pool)
        .await
        .unwrap();
        assert_eq!(why, expected);
        assert!(lab.detail(task).await.requests.is_empty());
        sqlx::query("UPDATE ledger_system_continuations SET admitted_ms=1 WHERE state='admitted'")
            .execute(&lab.store().pool)
            .await
            .unwrap();
        sqlx::query("UPDATE ledger_system_continuations SET retry_ms=NULL WHERE state='scheduled'")
            .execute(&lab.store().pool)
            .await
            .unwrap();
        assert_eq!(day_pass(&sup, true).await.unwrap().admitted, 1);
        sup.retire_timer_supervisor().await.unwrap();
        lab.finish().await;
    }
}
