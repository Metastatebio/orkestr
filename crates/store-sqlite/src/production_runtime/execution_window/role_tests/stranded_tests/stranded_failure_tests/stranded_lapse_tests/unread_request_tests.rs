//! Closing the window of a lost turn starts that turn again when its process never got the request.
use super::*;

#[tokio::test]
async fn closing_the_window_starts_only_an_unread_turn_again() {
    for unread in [true, false] {
        let w = Window::open().await;
        w.activate().await;
        let store = &w.f.store;
        let deep = deep_dispatch(&w, "lost-request").await.provider().clone();
        w.bound
            .append_provider_event(
                &w.f.owner,
                &deep,
                &observation(&deep, 1, ProviderEvent::Lost),
            )
            .await
            .unwrap();
        if unread {
            store.changes().note_unread(&deep.run.run_id);
        }
        let window = w.status.window_id;
        store
            .reconcile_execution_window_authenticated(
                &w.browser_credential,
                &w.f.conversation,
                window,
                1,
            )
            .await
            .unwrap();
        expire(store, &deep).await;
        let settled = store
            .settle_lapsed_runs_authenticated(
                &w.browser_credential,
                &w.f.conversation,
                window,
                1,
                Actor::Server,
            )
            .await
            .unwrap();
        assert_eq!(settled, vec![deep.run.run_id.clone()]);
        let receipt = reconcile(store, &w, Decision::AbandonUnaccepted, Actor::Server)
            .await
            .unwrap();
        assert_eq!(receipt.outcome, Outcome::Failed);
        assert_eq!(window_state(store, window).await, "closed");
        let waiting: Vec<String> = sqlx::query_scalar(
            "SELECT m.text FROM execution_window_queue q JOIN messages m ON m.id=q.message_id
             JOIN source_admission_fences f ON f.message_id=m.id
             WHERE q.conversation_id=? AND q.state='queued' AND f.source_run_id=?",
        )
        .bind(w.f.conversation.to_string())
        .bind(deep.run.run_id.to_string())
        .fetch_all(&store.pool)
        .await
        .unwrap();
        assert_eq!(waiting.len(), usize::from(unread), "{waiting:?}");
        assert!(waiting
            .iter()
            .all(|text| text.contains("before you got the request")));
    }
}
