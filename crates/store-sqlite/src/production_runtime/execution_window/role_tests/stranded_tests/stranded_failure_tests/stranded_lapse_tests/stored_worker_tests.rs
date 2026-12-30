//! Every kind of Worker row an earlier release can have left behind, together
//! in one window whose process is gone.
use super::*;

async fn state(store: &Store, sql: &str, id: &str) -> String {
    scalar(store, sql, id).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_closes_the_open_run_and_leaves_every_other_stored_worker_row() {
    let p = pending_parent().await;
    let w = &p.w;
    let deep = &p.deep.run.run_id;
    let run = async |key: &str| {
        let session = stored_workers::confirmed(&w.bound, deep, key)
            .await
            .unwrap();
        let admission = stored_workers::admitted(&w.bound, deep, &session, key)
            .await
            .unwrap();
        w.consume(&admission).await.provider().clone()
    };
    let finished = run("finished").await;
    let done = propose(w, &finished).await;
    accept(&w.f.store, w, &finished, &done).await;
    let open = run("open").await;
    w.bound
        .append_provider_event(
            &w.f.owner,
            &open,
            &observation(&open, 1, ProviderEvent::Started),
        )
        .await
        .unwrap();
    let starting = stored_workers::starting(&w.bound, deep, "starting")
        .await
        .unwrap();
    let task = stored_workers::queued_task(&w.bound, deep, "waiting")
        .await
        .unwrap();
    // Time passes: a child's copy of its parent's deadline moves with it.
    for sql in [
        "UPDATE worker_provider_delegations SET parent_deadline_ms=parent_deadline_ms-3600000,expires_at_ms=expires_at_ms-3600000 WHERE owner_id=?",
        "UPDATE production_runs SET lease_deadline_ms=lease_deadline_ms-3600000 WHERE owner_id=?",
    ] {
        sqlx::query(sql)
            .bind(w.f.owner.to_string())
            .execute(&w.f.store.pool)
            .await
            .unwrap();
    }
    let fresh = restart(w, true).await;
    let settled = settle(&fresh, w, w.status.window_id, 1).await;
    assert_eq!(settled[0], open.run.run_id);
    assert!(!settled.contains(&finished.run.run_id));
    reconcile(&fresh, w, Decision::AbandonUnaccepted, Actor::Startup)
        .await
        .unwrap();
    assert_eq!(window_state(&fresh, w.status.window_id).await, "closed");

    let run_state = "SELECT state FROM production_runs WHERE id=?";
    let session_state = "SELECT state FROM session_bindings WHERE id=?";
    for (sql, id, expected) in [
        (run_state, finished.run.run_id.to_string(), "succeeded"),
        (run_state, open.run.run_id.to_string(), "cancelled"),
        (session_state, open.run.session_id.to_string(), "lost"),
        (session_state, starting.session_id.to_string(), "starting"),
        ("SELECT state FROM worker_tasks WHERE id=?", task, "held"),
    ] {
        assert_eq!(state(&fresh, sql, &id).await, expected, "{sql}");
    }
    // The conversation goes on from its own Deep turn.
    let retired = fresh
        .recover_retired_execution_window_authenticated(
            &w.browser_credential,
            &w.f.conversation,
            fixtures::config(ProductionTakeover::First),
        )
        .await
        .unwrap();
    assert_eq!(retired.prior_run_id(), deep);
}
