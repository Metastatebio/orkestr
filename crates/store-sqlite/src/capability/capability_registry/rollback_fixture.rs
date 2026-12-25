use super::*;
use orkestr_v2_application::IntakeStore;
use orkestr_v2_contracts::MessageInput;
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
        forward: include_bytes!("../../../migrations/0137_capability_runner.sql"),
        inverse: include_str!("../../../migrations-down/0137_capability_runner.down.sql"),
        pin: include_str!("../../../migrations-down/0137_capability_runner.sha384"),
        guards: include_str!("../../../migrations-down/0137_capability_runner.guards.json"),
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
        forward: include_bytes!("../../../migrations/0136_capability_registry.sql"),
        inverse: include_str!("../../../migrations-down/0136_capability_registry.down.sql"),
        pin: include_str!("../../../migrations-down/0136_capability_registry.sha384"),
        guards: include_str!("../../../migrations-down/0136_capability_registry.guards.json"),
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

/// Mirrors the release reader's empty-table and checksum guards in the
/// historical SQLx fixtures. Call only inside their isolated transaction.
async fn down_if_unused(conn: &mut SqliteConnection) -> bool {
    // Check every step's guards before applying any inverse.
    for step in &STEPS {
        let guards: Guards = serde_json::from_str(step.guards).unwrap();
        assert_eq!(guards.must_be_empty, step.tables);
        for table in guards.must_be_empty {
            let used: bool = sqlx::query_scalar(&format!("SELECT EXISTS(SELECT 1 FROM {table})"))
                .fetch_one(&mut *conn)
                .await
                .unwrap();
            if used {
                return false;
            }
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
    true
}

async fn downgrade_read_unused(conn: &mut SqliteConnection) {
    crate::whatsapp_ingress::tests::downgrade_empty_ingress(conn).await;
    let used: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM postfix_mail_acceptance)")
        .fetch_one(&mut *conn)
        .await
        .unwrap();
    assert!(!used, "historical fixture has Postfix custody");
    sqlx::raw_sql(include_str!(
        "../../../migrations-down/0141_postfix_mail_acceptance.down.sql"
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
        include_bytes!("../../../migrations/0140_capability_read_payload_scope.sql");
    const PAYLOAD_SCOPE_PIN: &str =
        include_str!("../../../migrations-down/0140_capability_read_payload_scope.sha384");
    const PAYLOAD_SCOPE_DOWN: &str =
        include_str!("../../../migrations-down/0140_capability_read_payload_scope.down.sql");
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

    const DISPATCH: &[u8] = include_bytes!("../../../migrations/0139_capability_dispatch.sql");
    const DISPATCH_PIN: &str =
        include_str!("../../../migrations-down/0139_capability_dispatch.sha384");
    const DISPATCH_DOWN: &str =
        include_str!("../../../migrations-down/0139_capability_dispatch.down.sql");
    const DISPATCH_GUARDS: &str =
        include_str!("../../../migrations-down/0139_capability_dispatch.guards.json");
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

    const INVERSE: &str = include_str!("../../../migrations-down/0138_capability_read.down.sql");
    const FORWARD: &[u8] = include_bytes!("../../../migrations/0138_capability_read.sql");
    const PIN: &str = include_str!("../../../migrations-down/0138_capability_read.sha384");
    const GUARDS: &str = include_str!("../../../migrations-down/0138_capability_read.guards.json");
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

pub(crate) async fn downgrade_unused(conn: &mut SqliteConnection) {
    downgrade_read_unused(conn).await;
    assert!(
        down_if_unused(conn).await,
        "registry history must be preserved"
    );
}

#[tokio::test]
async fn capability_registry_checkpoint_upgrade_and_guarded_inverse_preserve_seeded_core() {
    let dir = tests::Scratch::new();
    let path = dir.db();
    let fresh = Store::open(&path).await.unwrap();
    let chat = fresh
        .setup("synthetic-owner", "synthetic-hash")
        .await
        .unwrap();
    let (owner, _) = fresh.credentials("synthetic-owner").await.unwrap().unwrap();
    fresh.save_session(tests::BROWSER, &owner).await.unwrap();
    fresh
        .admit(
            &owner,
            &chat,
            &MessageInput {
                client_message_id: "seed-checkpoint".into(),
                text: "Synthetic checkpoint payload".into(),
            },
        )
        .await
        .unwrap();

    let mut tx = fresh.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    downgrade_unused(&mut tx).await;
    tx.commit().await.unwrap();
    type Seed = (String, String, i64, String, String, String);
    async fn seed(store: &Store) -> Seed {
        sqlx::query_as(
            "SELECT c.id,c.owner_id,m.sequence,m.text,o.state,i.state FROM conversations c
             JOIN messages m ON m.conversation_id=c.id JOIN events e ON e.message_id=m.id
             JOIN outbox o ON o.event_id=e.id JOIN reasoning_inbox i ON i.event_id=e.id",
        )
        .fetch_one(&store.pool)
        .await
        .unwrap()
    }
    let baseline = seed(&fresh).await;
    fresh.close().await;

    let upgraded = Store::open(&path).await.unwrap();
    assert_eq!(seed(&upgraded).await, baseline);
    assert!(upgraded
        .capability_registry(tests::BROWSER, 0)
        .await
        .unwrap()
        .entries
        .is_empty());
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    let held = Arc::new(AtomicBool::new(false));
    let reached_fence = Arc::new(tokio::sync::Notify::new());
    let candidate = upgraded.clone().with_capability_write_fence({
        let held = held.clone();
        let reached_fence = reached_fence.clone();
        move || {
            reached_fence.notify_one();
            held.load(Ordering::Acquire)
        }
    });
    let writer = upgraded.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let pending = tests::sample("skill", "1.0.0", &chat);
    let request =
        tokio::spawn(async move { candidate.propose_capability(tests::BROWSER, &pending).await });
    reached_fence.notified().await;
    held.store(true, Ordering::Release);
    writer.commit().await.unwrap();
    assert!(matches!(
        request.await.unwrap(),
        Err(ResourceError::Conflict("capability_maintenance"))
    ));

    let mut tx = upgraded.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    downgrade_unused(&mut tx).await;
    tx.commit().await.unwrap();
    assert_eq!(seed(&upgraded).await, baseline);
    let version: i64 = sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations")
        .fetch_one(&upgraded.pool)
        .await
        .unwrap();
    assert_eq!(version, 135);
    upgraded.close().await;

    let used = Store::open(&path).await.unwrap();
    let proposal = tests::sample("skill", "1.0.0", &chat);
    used.propose_capability(tests::BROWSER, &proposal)
        .await
        .unwrap();
    let mut tx = used.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    downgrade_read_unused(&mut tx).await;
    assert!(!down_if_unused(&mut tx).await);
    tx.commit().await.unwrap();
    assert_eq!(
        used.capability_registry(tests::BROWSER, 0)
            .await
            .unwrap()
            .entries
            .len(),
        1
    );
    assert_eq!(seed(&used).await, baseline);
    used.close().await;
}
