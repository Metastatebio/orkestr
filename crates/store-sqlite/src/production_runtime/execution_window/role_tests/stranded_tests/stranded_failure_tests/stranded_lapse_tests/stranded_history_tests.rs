//! A consumed, never-observed Deep may lapse and restart; other chats' history
//! does not make that restart slower.
use super::*;

async fn unrelated_history(f: &fixtures::Case, template: &RunId) {
    let conversation = Uuid::new_v4().to_string();
    let context = Uuid::new_v4().to_string();
    let incarnation = Uuid::new_v4().to_string();
    let session = Uuid::new_v4().to_string();
    let mut tx = f.store.pool.begin().await.unwrap();
    sqlx::query("INSERT INTO conversations(id,owner_id,standalone) VALUES(?,?,1)")
        .bind(&conversation)
        .bind(f.owner.to_string())
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO production_supervisors(context_id,owner_id,provider_kind,namespace,supervisor_key,incarnation_id,generation,lease_deadline_ms) VALUES(?,?,'codex','synthetic-history','synthetic-history',?,1,0)")
        .bind(&context).bind(f.owner.to_string()).bind(&incarnation).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO session_bindings(id,owner_id,conversation_id,role,provider_kind,provider_namespace,native_session_id,generation,state) VALUES(?,?,?,'deep','codex','synthetic-history','synthetic-history-native',2,'ready')")
        .bind(&session).bind(f.owner.to_string()).bind(&conversation).execute(&mut *tx).await.unwrap();
    let columns: Vec<String> = sqlx::query("PRAGMA table_info(production_runs)")
        .fetch_all(&mut *tx)
        .await
        .unwrap()
        .iter()
        .map(|r| r.get("name"))
        .collect();
    let expressions = columns
        .iter()
        .map(|column| match column.as_str() {
            "id" => "printf('00000000-0000-4000-8000-%012x',n)".to_owned(),
            "context_id" => "?1".to_owned(),
            "incarnation_id" => "?2".to_owned(),
            "conversation_id" => "?3".to_owned(),
            "session_id" => "?4".to_owned(),
            "native_session_id" => "'synthetic-history-native'".to_owned(),
            "scope_sequence" => "n".to_owned(),
            "request_key" => "printf('synthetic-history:%d',n)".to_owned(),
            "binding_generation" => "1".to_owned(),
            "state" => "'cancelled'".to_owned(),
            _ => format!("r.{column}"),
        })
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!("WITH RECURSIVE history(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM history WHERE n<16384) INSERT INTO production_runs({}) SELECT {expressions} FROM production_runs r CROSS JOIN history WHERE r.id=?5", columns.join(","));
    sqlx::query(&sql)
        .bind(context)
        .bind(incarnation)
        .bind(conversation)
        .bind(session)
        .bind(template.to_string())
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lapsed_unobserved_deep_restarts_without_reading_unrelated_history() {
    let w = Window::open().await;
    w.activate().await;
    let deep = deep_dispatch(&w, "unobserved-lapsed-deep")
        .await
        .provider()
        .clone();
    // A real consumed dispatch, with no Started/progress/proposal observation.
    assert_eq!(
        count(&w.f.store, "SELECT count(*) FROM production_observations").await,
        0
    );
    expire(&w.f.store, &deep).await;
    let fresh = restart_window(&w, w.status.window_id, 1).await;
    assert_eq!(
        settle(&fresh, &w, w.status.window_id, 1).await,
        vec![deep.run.run_id.clone()]
    );
    let closed = reconcile(&fresh, &w, Decision::AbandonUnaccepted, Actor::Startup)
        .await
        .unwrap();
    assert_eq!(closed.outcome, Outcome::Failed);
    assert_eq!(closed.prior_run_id, Some(deep.run.run_id.clone()));
    assert_eq!(
        scalar(
            &fresh,
            "SELECT prior_state FROM production_run_lapses WHERE run_id=?",
            &deep.run.run_id.to_string()
        )
        .await,
        "starting"
    );
    unrelated_history(&w.f, &deep.run.run_id).await;
    let retired = fresh
        .recover_retired_execution_window_authenticated(
            &w.browser_credential,
            &w.f.conversation,
            fixtures::config(ProductionTakeover::First),
        )
        .await
        .unwrap();
    let mut request = input(&w.f, "new-source-after-lapse").await;
    request.expected_generation = 1;
    request.predecessor_window_id = Some(w.status.window_id);
    let admission = fresh
        .admit_execution_window_authenticated(&w.browser_credential, &w.f.conversation, &request)
        .await
        .unwrap();
    let credential = retired
        .store()
        .issue_idle_execution_window_credential_authenticated(
            &w.browser_credential,
            admission.status.window_id,
            2,
            "synthetic-successor-boot",
            admission.status.expires_at_ms,
            &"e".repeat(64),
        )
        .await
        .unwrap();
    let (reopened, operations) = counting_store(&w.f).await;
    let (_, metadata) = reopened
        .reattach_terminal_supervisor(
            credential.credential(),
            fixtures::config(ProductionTakeover::ExpiredPredecessor {
                incarnation_id: retired.predecessor_incarnation().into(),
            }),
            &deep.run.run_id,
        )
        .await
        .unwrap();
    assert_eq!(metadata.binding().session_id, deep.run.session_id);
    let work = operations.load(std::sync::atomic::Ordering::SeqCst);
    assert!(
        work < 64,
        "restart work grew with unrelated history: {work}"
    );
    assert_eq!(
        scalar(
            &reopened,
            "SELECT state FROM reasoning_inbox WHERE message_id=?",
            &request.input_message_id.to_string()
        )
        .await,
        "queued"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retained_run_indexes_upgrade_schema94_without_history_changes() {
    let f = fixtures::setup().await;
    let (prior, decision) = crate::production_runtime::acceptance_tests::proposal(&f).await;
    f.store
        .accept_execution_authenticated(&f.token, &f.conversation, &decision)
        .await
        .unwrap();
    f.handle
        .retire_terminal_supervisor(&f.token, &prior.run.run_id)
        .await
        .unwrap();
    unrelated_history(&f, &prior.run.run_id).await;
    let before = fixtures::snapshot(&f.store).await;
    // An exact schema-94 fixture: version 95 adds only these two indexes.
    crate::downgrade_fixture::downgrade_payload_bound(&f.store).await;
    sqlx::raw_sql("DROP TABLE agent_timer_instruction_updates; DELETE FROM _sqlx_migrations WHERE version=101; DROP TABLE desktop_sharing; DELETE FROM _sqlx_migrations WHERE version=100; DROP TABLE vault_audit; DROP TABLE vault_import_sources; DROP TABLE vault_thread_grants; DROP TABLE vault_items; DELETE FROM _sqlx_migrations WHERE version=99; DROP TABLE local_file_requests; DROP TABLE local_file_connections; DROP TABLE local_file_grants; DELETE FROM _sqlx_migrations WHERE version=98; DROP TABLE message_retries; DELETE FROM _sqlx_migrations WHERE version=97; DROP TABLE message_revisions; DELETE FROM _sqlx_migrations WHERE version=96; DROP INDEX production_runs_context_lookup; DROP INDEX production_runs_session_generation; DELETE FROM _sqlx_migrations WHERE version=95;")
        .execute(&f.store.pool).await.unwrap();
    let upgraded = Store::open(&f.root.join("core.sqlite3")).await.unwrap();
    assert_eq!(fixtures::snapshot(&upgraded).await, before);
    let version: i64 =
        sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations WHERE success=1")
            .fetch_one(&upgraded.pool)
            .await
            .unwrap();
    assert_eq!(
        version,
        sqlx::migrate!("./migrations")
            .iter()
            .last()
            .unwrap()
            .version
    );
}
