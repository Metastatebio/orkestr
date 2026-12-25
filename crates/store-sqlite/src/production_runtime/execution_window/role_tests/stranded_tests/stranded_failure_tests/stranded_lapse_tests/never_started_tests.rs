//! Core ended after it created the run of an input and before it handed the
//! turn to the provider. Nothing of the turn can have happened, yet its input
//! stayed consumed and nobody ever answered it (2026-11-13 and 2026-11-24).
//! It runs once again. A run the provider may have got is never repeated.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Reached {
    Candidate,
    Reserved,
    HandedOver,
}

/// The input's Deep run came as far as `reached`; then Core ended.
async fn crashed(reached: Reached) -> (Window, RunId) {
    let w = Window::open().await;
    w.activate().await;
    if reached == Reached::HandedOver {
        let run = deep_dispatch(&w, "crash")
            .await
            .provider()
            .run
            .run_id
            .clone();
        return (w, run);
    }
    let binding = w
        .bound
        .ensure_role_bindings(&w.f.owner, &w.f.conversation)
        .await
        .unwrap()
        .deep;
    let claim = w
        .bound
        .claim_next(
            &w.f.owner,
            &w.f.conversation,
            &binding.session_id,
            Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    let run = w
        .bound
        .admit_run(&claim, &binding.session_id, binding.generation, "crash")
        .await
        .unwrap();
    if reached == Reached::Reserved {
        assert!(matches!(
            w.bound
                .claim_provider_dispatch(&run, "crash-reserve")
                .await
                .unwrap(),
            DispatchClaimResult::Reserved(_)
        ));
    }
    (w, run.provider.run.run_id)
}

/// The next start of Core settles the run and closes its window. Returns the
/// inputs in line afterwards: key and text.
async fn after_restart(w: &Window, run: &RunId) -> Vec<(String, String)> {
    let window = w.status.window_id;
    let fresh = restart_window(w, window, 1).await;
    sqlx::query("UPDATE production_runs SET lease_deadline_ms=lease_deadline_ms-120000 WHERE id=?")
        .bind(run.to_string())
        .execute(&fresh.pool)
        .await
        .unwrap();
    assert_eq!(settle(&fresh, w, window, 1).await, vec![run.clone()]);
    assert!(settle(&fresh, w, window, 1).await.is_empty());
    reconcile(&fresh, w, Decision::AbandonUnaccepted, Actor::Startup)
        .await
        .unwrap();
    assert_eq!(window_state(&fresh, window).await, "closed");
    sqlx::query_as("SELECT m.request_key,m.text FROM execution_window_queue q JOIN messages m ON m.id=q.message_id JOIN reasoning_inbox i ON i.message_id=m.id AND i.state='queued' WHERE q.state='queued'")
        .fetch_all(&fresh.pool)
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_input_whose_run_was_never_handed_over_runs_once_again() {
    for reached in [Reached::Candidate, Reached::Reserved, Reached::HandedOver] {
        let (w, run) = crashed(reached).await;
        let message = &w.source.input_message_id;
        let text: String = sqlx::query_scalar("SELECT text FROM messages WHERE id=?")
            .bind(message.to_string())
            .fetch_one(&w.f.store.pool)
            .await
            .unwrap();
        let line = after_restart(&w, &run).await;
        if reached == Reached::HandedOver {
            assert_eq!(line, [], "it may have run");
            continue;
        }
        let [(key, repeated)] = line.as_slice() else {
            panic!("{reached:?}: {line:?}");
        };
        assert_eq!(key, &format!("timer:release-continue:{message}:{run}"));
        assert!(repeated.ends_with(&text), "{repeated}");
    }
}

/// Old inputs stay where they are, and WhatsApp's recovery tells the person.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_old_input_or_a_whatsapp_message_is_not_repeated_here() {
    for change in [
        "UPDATE events SET occurred_at=strftime('%Y-%m-%dT%H:%M:%fZ','now','-25 hours') WHERE message_id=?",
        "UPDATE messages SET request_key='whatsapp-ingress:synthetic' WHERE id=?",
        "UPDATE messages SET request_key='timer:release-continue:'||id||':earlier' WHERE id=?",
    ] {
        let (w, run) = crashed(Reached::Reserved).await;
        sqlx::query(change)
            .bind(w.source.input_message_id.to_string())
            .execute(&w.f.store.pool)
            .await
            .unwrap();
        assert_eq!(after_restart(&w, &run).await, [], "{change}");
    }
}
