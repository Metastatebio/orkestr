//! Historical fixtures may remove only empty scan-action data.
use crate::Store;

#[path = "ledger_migration_fixture.rs"]
mod ledger;
pub(crate) use ledger::{downgrade_browser_devices, downgrade_task_ledger};

/// One complete statement of a migration, from `start` to its `;`.
fn statement<'a>(sql: &'a str, start: &str) -> &'a str {
    let from = sql.find(start).unwrap();
    &sql[from..from + sql[from..].find(";\n").unwrap() + 1]
}

/// Restore the schema-103 indexes, view and tables. The historical fixture
/// must have neither attributed post effort nor desktop reservations.
/// Migration 107 is undone first.
pub(crate) async fn downgrade_desk_reservations(store: &Store) {
    downgrade_browser_devices(store).await;
    let attributed_posts: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM conversation_posts WHERE reasoning_effort IS NOT NULL)
              + (SELECT count(*) FROM production_run_models WHERE reasoning_effort IS NOT NULL)",
    )
    .fetch_one(&store.pool)
    .await
    .unwrap();
    assert_eq!(
        attributed_posts, 0,
        "historical fixture must not erase recorded reasoning effort"
    );
    let reservations: i64 = sqlx::query_scalar("SELECT count(*) FROM desktop_reservations")
        .fetch_one(&store.pool)
        .await
        .unwrap();
    assert_eq!(
        reservations, 0,
        "historical fixture must not erase desk reservations"
    );
    let retirement = include_str!("../../../migrations/0070_owner_input_retirement.sql");
    let mut tx = store.pool.begin().await.unwrap();
    sqlx::raw_sql(&format!(
        "DROP VIEW ordinary_input_holds;
         {}
         DROP INDEX production_runs_pending_acceptance;
         DROP INDEX execution_window_inputs_window_message;
         DROP INDEX reasoning_inbox_active_sequence;
         ALTER TABLE conversation_posts DROP COLUMN reasoning_effort;
         ALTER TABLE production_run_models DROP COLUMN reasoning_effort;
         DROP TABLE desktop_reservations;
         DELETE FROM _sqlx_migrations WHERE version IN (104,105,106);",
        statement(retirement, "CREATE VIEW ordinary_input_holds AS"),
    ))
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

/// Migration 103 down (after 104): the same copy-out, recreate and copy-back as 0103,
/// with the schema-102 definitions (0054, 0052 and 0055 as stored after their
/// rebuilds), keeping every row and rowid. Only while no decision names the
/// server, which the older actor CHECKs refuse.
pub(crate) async fn downgrade_server_actor(store: &Store) {
    downgrade_desk_reservations(store).await;
    let server: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM execution_window_reconciliations WHERE actor='server')
          +(SELECT count(*) FROM execution_window_open_failures WHERE actor='server')
          +(SELECT count(*) FROM production_run_lapses WHERE actor='server')",
    )
    .fetch_one(&store.pool)
    .await
    .unwrap();
    assert_eq!(
        server, 0,
        "historical fixture must not rewrite a server decision"
    );
    let v103 = include_str!("../../../migrations/0103_server_reconciliation_actor.sql");
    let v52 = include_str!("../../../migrations/0052_stranded_window_failures.sql");
    let v54 = include_str!("../../../migrations/0054_lapsed_runs.sql");
    let v55 = include_str!("../../../migrations/0055_generalized_settlement.sql");
    let down = v103
        .replace(
            statement(v103, "CREATE TABLE execution_window_reconciliations ("),
            &statement(v54, "CREATE TABLE execution_window_reconciliations_new (").replace(
                "execution_window_reconciliations_new",
                "\"execution_window_reconciliations\"",
            ),
        )
        .replace(
            statement(v103, "CREATE TABLE execution_window_open_failures ("),
            statement(v52, "CREATE TABLE execution_window_open_failures ("),
        )
        .replace(
            statement(v103, "CREATE TABLE production_run_lapses ("),
            &statement(v55, "CREATE TABLE production_run_lapses_new (")
                .replace("production_run_lapses_new", "\"production_run_lapses\""),
        );
    assert_ne!(down, v103);
    let mut tx = store.pool.begin().await.unwrap();
    sqlx::raw_sql(&down).execute(&mut *tx).await.unwrap();
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version=103")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

/// Migration 102 down: rebuild `production_payloads` with its 0014 definition
/// (8 KiB bound) and its 0059 index, keeping every row and rowid. Only while
/// every stored text fits the old bound, so no reply is cut. Migrations 104
/// and 103 are undone first.
pub(crate) async fn downgrade_payload_bound(store: &Store) {
    downgrade_server_actor(store).await;
    let long: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM production_payloads WHERE length(CAST(text AS BLOB))>8192",
    )
    .fetch_one(&store.pool)
    .await
    .unwrap();
    assert_eq!(long, 0, "historical fixture must not cut a stored reply");
    let original = include_str!("../../../migrations/0014_production_payloads.sql");
    let start = original.find("CREATE TABLE production_payloads (").unwrap();
    let end = start + original[start..].find(";\n").unwrap() + 1;
    sqlx::raw_sql(&format!(
        "ALTER TABLE production_payloads RENAME TO production_payloads_32k;
         {}
         INSERT INTO production_payloads(rowid,id,event_id,owner_id,conversation_id,run_id,text)
          SELECT rowid,id,event_id,owner_id,conversation_id,run_id,text FROM production_payloads_32k;
         DROP TABLE production_payloads_32k;
         CREATE INDEX production_payloads_run ON production_payloads(run_id,owner_id);
         DELETE FROM _sqlx_migrations WHERE version=102;",
        &original[start..end]
    ))
    .execute(&store.pool)
    .await
    .unwrap();
}
