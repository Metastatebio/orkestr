//! Undoes the migrations of the unused capability tables, so that fixtures of
//! older migrations can go back further.

use serde::Deserialize;
use sha2::{Digest, Sha384};
use sqlx::SqliteConnection;

struct Step {
    version: i64,
    forward: &'static [u8],
    inverse: &'static str,
    pin: &'static str,
    guards: &'static str,
    tables: &'static [&'static str],
}

/// Newest first: the release reader undoes later migrations first.
const STEPS: [Step; 2] = [
    Step {
        version: 137,
        forward: include_bytes!("../../migrations/0137_capability_runner.sql"),
        inverse: include_str!("../../migrations-down/0137_capability_runner.down.sql"),
        pin: include_str!("../../migrations-down/0137_capability_runner.sha384"),
        guards: include_str!("../../migrations-down/0137_capability_runner.guards.json"),
        tables: &[
            "capability_thread_alerts",
            "capability_shadow_alerts",
            "capability_alert_routes",
            "capability_effects",
            "capability_hook_failures",
            "capability_hook_cursors",
            "capability_watch_timers",
            "capability_events",
        ],
    },
    Step {
        version: 136,
        forward: include_bytes!("../../migrations/0136_capability_registry.sql"),
        inverse: include_str!("../../migrations-down/0136_capability_registry.down.sql"),
        pin: include_str!("../../migrations-down/0136_capability_registry.sha384"),
        guards: include_str!("../../migrations-down/0136_capability_registry.guards.json"),
        tables: &[
            "capability_audit",
            "capability_chat_grants",
            "capability_versions",
        ],
    },
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Guards {
    must_be_empty: Vec<String>,
}

/// Mirrors the release reader's empty-table and checksum guards.
async fn downgrade_registry(conn: &mut SqliteConnection) {
    // Check every step's guards before applying any inverse.
    for step in &STEPS {
        let guards: Guards = serde_json::from_str(step.guards).unwrap();
        assert_eq!(guards.must_be_empty, step.tables);
        for table in guards.must_be_empty {
            let used: bool = sqlx::query_scalar(&format!("SELECT EXISTS(SELECT 1 FROM {table})"))
                .fetch_one(&mut *conn)
                .await
                .unwrap();
            assert!(!used, "registry history must be preserved");
        }
    }
    for step in &STEPS {
        let (version, checksum): (i64, Vec<u8>) = sqlx::query_as(
            "SELECT version,checksum FROM _sqlx_migrations WHERE success=1 ORDER BY version DESC LIMIT 1",
        )
        .fetch_one(&mut *conn).await.unwrap();
        let expected = Sha384::digest(step.forward);
        assert_eq!(version, step.version);
        assert_eq!(format!("{expected:x}\n"), step.pin);
        assert_eq!(checksum.as_slice(), expected.as_slice());
        sqlx::raw_sql(step.inverse)
            .execute(&mut *conn)
            .await
            .unwrap();
        sqlx::query("DELETE FROM _sqlx_migrations WHERE version=?")
            .bind(step.version)
            .execute(&mut *conn)
            .await
            .unwrap();
    }
}

async fn downgrade_read_unused(conn: &mut SqliteConnection) {
    crate::whatsapp_ingress::tests::downgrade_empty_ingress(conn).await;
    let used: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM postfix_mail_acceptance)")
        .fetch_one(&mut *conn)
        .await
        .unwrap();
    assert!(!used, "historical fixture has Postfix custody");
    sqlx::raw_sql(include_str!(
        "../../migrations-down/0141_postfix_mail_acceptance.down.sql"
    ))
    .execute(&mut *conn)
    .await
    .unwrap();
    let removed = sqlx::query("DELETE FROM _sqlx_migrations WHERE version=141")
        .execute(&mut *conn)
        .await
        .unwrap();
    assert_eq!(removed.rows_affected(), 1);
    const PAYLOAD_SCOPE: &[u8] =
        include_bytes!("../../migrations/0140_capability_read_payload_scope.sql");
    const PAYLOAD_SCOPE_PIN: &str =
        include_str!("../../migrations-down/0140_capability_read_payload_scope.sha384");
    const PAYLOAD_SCOPE_DOWN: &str =
        include_str!("../../migrations-down/0140_capability_read_payload_scope.down.sql");
    let (version, checksum): (i64, Vec<u8>) = sqlx::query_as(
        "SELECT version,checksum FROM _sqlx_migrations ORDER BY version DESC LIMIT 1",
    )
    .fetch_one(&mut *conn)
    .await
    .unwrap();
    let expected = Sha384::digest(PAYLOAD_SCOPE);
    assert_eq!(version, 140);
    assert_eq!(checksum.as_slice(), expected.as_slice());
    assert_eq!(format!("{expected:x}\n"), PAYLOAD_SCOPE_PIN);
    sqlx::raw_sql(PAYLOAD_SCOPE_DOWN)
        .execute(&mut *conn)
        .await
        .unwrap();
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version=140")
        .execute(&mut *conn)
        .await
        .unwrap();

    const DISPATCH: &[u8] = include_bytes!("../../migrations/0139_capability_dispatch.sql");
    const DISPATCH_PIN: &str =
        include_str!("../../migrations-down/0139_capability_dispatch.sha384");
    const DISPATCH_DOWN: &str =
        include_str!("../../migrations-down/0139_capability_dispatch.down.sql");
    const DISPATCH_GUARDS: &str =
        include_str!("../../migrations-down/0139_capability_dispatch.guards.json");
    let (version, checksum): (i64, Vec<u8>) = sqlx::query_as(
        "SELECT version,checksum FROM _sqlx_migrations ORDER BY version DESC LIMIT 1",
    )
    .fetch_one(&mut *conn)
    .await
    .unwrap();
    assert_eq!(version, 139);
    assert_eq!(checksum, Sha384::digest(DISPATCH).to_vec());
    assert_eq!(format!("{:x}\n", Sha384::digest(DISPATCH)), DISPATCH_PIN);
    let guards: Guards = serde_json::from_str(DISPATCH_GUARDS).unwrap();
    assert_eq!(
        guards.must_be_empty,
        [
            "capability_watcher_read_tokens",
            "capability_dispatch_bindings",
            "capability_dispatch_no_receipt",
        ]
    );
    for table in guards.must_be_empty {
        let used: bool = sqlx::query_scalar(&format!("SELECT EXISTS(SELECT 1 FROM {table})"))
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        assert!(!used, "dispatch authorization history must be preserved");
    }
    sqlx::raw_sql(DISPATCH_DOWN)
        .execute(&mut *conn)
        .await
        .unwrap();
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version=139")
        .execute(&mut *conn)
        .await
        .unwrap();

    const INVERSE: &str = include_str!("../../migrations-down/0138_capability_read.down.sql");
    const FORWARD: &[u8] = include_bytes!("../../migrations/0138_capability_read.sql");
    const PIN: &str = include_str!("../../migrations-down/0138_capability_read.sha384");
    const GUARDS: &str = include_str!("../../migrations-down/0138_capability_read.guards.json");
    let (version, checksum): (i64, Vec<u8>) = sqlx::query_as(
        "SELECT version,checksum FROM _sqlx_migrations WHERE success=1 ORDER BY version DESC LIMIT 1",
    )
    .fetch_one(&mut *conn).await.unwrap();
    assert_eq!(version, 138);
    assert_eq!(checksum, Sha384::digest(FORWARD).to_vec());
    assert_eq!(format!("{:x}\n", Sha384::digest(FORWARD)), PIN);
    let guards: Guards = serde_json::from_str(GUARDS).unwrap();
    assert_eq!(guards.must_be_empty, ["capability_read_tokens"]);
    for table in guards.must_be_empty {
        let used: bool = sqlx::query_scalar(&format!("SELECT EXISTS(SELECT 1 FROM {table})"))
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        assert!(!used, "read authorization history must be preserved");
    }
    sqlx::raw_sql(INVERSE).execute(&mut *conn).await.unwrap();
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version=138")
        .execute(conn)
        .await
        .unwrap();
}

/// Call only inside a fixture's isolated transaction.
pub(crate) async fn downgrade_unused(conn: &mut SqliteConnection) {
    downgrade_read_unused(conn).await;
    downgrade_registry(conn).await;
}
