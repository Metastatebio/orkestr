use super::*;
use orkestr_v2_contracts::capability::registry::{CapabilityProposal, LifecycleAction};
use orkestr_v2_store_sqlite::capability_registry::runner::LiveRunners;
use serde_json::json;
use sqlx::{sqlite::SqliteConnectOptions, SqlitePool};
use std::{
    io::Read,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};
use uuid::Uuid;

const SESSION: &str = "browser:synthetic-capability-restart";
const PACKAGE_DIGEST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

struct Home(PathBuf);
impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn private_file(path: &Path, text: &str) {
    use std::io::Write;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
}

async fn wait_for(mut condition: impl AsyncFnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(60), async {
        while !condition().await {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("isolated Core lifecycle timed out");
}

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

async fn child(root: &Path, enabled: bool) -> Process {
    let ready = root.join("ready");
    if ready.exists() {
        std::fs::remove_file(&ready).unwrap();
    }
    let test = format!(
        "{}::serve_capability_child",
        module_path!().split_once("::").unwrap().1
    );
    let child = Process(
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &test, "--nocapture"])
            .env_clear()
            .env("CAPABILITY_RESTART_HOME", root)
            .env(
                "CAPABILITY_RESTART_ENABLED",
                if enabled { "1" } else { "0" },
            )
            .stdin(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_for(async || ready.exists()).await;
    let address = std::fs::read_to_string(ready).unwrap();
    assert!(reqwest::get(format!("http://{address}/api/v2/health"))
        .await
        .unwrap()
        .status()
        .is_success());
    child
}

async fn stop(mut child: Process) {
    drop(child.0.stdin.take());
    wait_for(async || {
        child.0.try_wait().unwrap().is_some_and(|status| {
            assert!(status.success());
            true
        })
    })
    .await;
}

async fn effects(db: &SqlitePool) -> Vec<(String, bool)> {
    sqlx::query_as(
        "SELECT effect_key,shadow FROM capability_effects WHERE committed_at_ms IS NOT NULL ORDER BY effect_key",
    )
    .fetch_all(db)
    .await
    .unwrap()
}

#[tokio::test]
async fn restarted_core_recovers_a_due_watcher_and_a_leased_typed_hook() {
    let root = Home(std::env::temp_dir().join(format!("capability-core-{}", Uuid::new_v4())));
    std::fs::create_dir(&root.0).unwrap();
    std::fs::set_permissions(&root.0, std::fs::Permissions::from_mode(0o700)).unwrap();
    let database = root.0.join("core.sqlite3");
    let store = Store::open(&database)
        .await
        .unwrap()
        .with_capability_lock_operations(true);
    let convo = store
        .setup("synthetic-owner", "synthetic-hash")
        .await
        .unwrap();
    let (owner, _) = store.credentials("synthetic-owner").await.unwrap().unwrap();
    store.save_session(SESSION, &owner).await.unwrap();
    let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    store.save_session(&token, &owner).await.unwrap();
    let token_path = root.0.join("machine");
    private_file(&token_path, &token);
    private_file(
        &root.0.join("timers.json"),
        &json!({
            "schema_version": 1, "machine_token_file": token_path,
        })
        .to_string(),
    );

    let db = SqlitePool::connect_with(SqliteConnectOptions::new().filename(database))
        .await
        .unwrap();
    // The next calendar run stays half an hour away. A run during the test would
    // add a third effect.
    let minute = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        / 60;
    let schedule = format!("*:{}", (minute + 30) % 60);
    let mut producer = None;
    for kind in ["watcher", "hook", "skill"] {
        let mut body = json!({
            "schema_version":1, "kind":kind, "id":format!("restart.{kind}"), "version":"1.0.0",
            "owner":{"thread":format!("thread:{convo}")}, "grants":{"default":"deny","chats":[]},
            "permissions":[], "alert_route":{"default":"info","to":"owner_thread","escalate":"owner_digest"}
        });
        if kind != "skill" {
            body["permissions"] = json!(["core:read:fixture"]);
            body["health"] = json!({"probe":"fixture/probe","interval":"10s","stale_after":"1h"});
            if kind == "watcher" {
                body["trigger"] = json!({"schedule":schedule,"deadline":"1m","overlap":"skip"});
            } else {
                body["subscribes"] = json!(["capability.state_changed"]);
            }
        }
        let proposal = CapabilityProposal {
            manifest: serde_json::from_value(body).unwrap(),
            proposing_chat: None,
        };
        store.propose_capability(SESSION, &proposal).await.unwrap();
        // Runtime fixture only. Governance and atomic activation are tested in Store.
        sqlx::query(
            "UPDATE capability_versions SET lifecycle='active',current_install=1,
               package=json_object('version',version,'manifest_sha256',manifest_sha256,
                   'source_commit',?,'package_sha256',?,'release_lock_sha256',?)
             WHERE capability_id=?",
        )
        .bind("b".repeat(40))
        .bind(PACKAGE_DIGEST)
        .bind("c".repeat(64))
        .bind(proposal.manifest.v1().id.as_str())
        .execute(&db)
        .await
        .unwrap();
        if kind == "skill" {
            producer = Some(proposal);
        }
    }

    let first = child(&root.0, true).await;
    wait_for(async || {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM capability_hook_cursors WHERE shadow=1")
            .fetch_one(&db)
            .await
            .unwrap()
            == 1
    })
    .await;
    stop(first).await;
    sqlx::query(
        "INSERT INTO capability_watch_timers(capability_seq,shadow,generation,next_run_at_ms)
         SELECT capability_seq,0,?,1 FROM capability_watch_timers WHERE shadow=1",
    )
    .bind(Uuid::new_v4().to_string())
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO capability_hook_cursors(capability_seq,shadow,generation,last_seq)
         SELECT capability_seq,0,?,0 FROM capability_hook_cursors WHERE shadow=1",
    )
    .bind(Uuid::new_v4().to_string())
    .execute(&db)
    .await
    .unwrap();

    let producer = producer.unwrap();
    let m = producer.manifest.v1();
    store
        .change_capability_lifecycle(SESSION, &m.id, &m.version, &LifecycleAction::Disable)
        .await
        .unwrap();
    let (event, name, payload): (i64, String, String) =
        sqlx::query_as("SELECT seq,event_name,payload FROM capability_events")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(name, "capability.state_changed");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&payload).unwrap(),
        json!({"capability_id":"restart.skill","version":"1.0.0","transition":"disabled"})
    );
    sqlx::query("UPDATE capability_watch_timers SET next_run_at_ms=1")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE capability_hook_cursors SET event_seq=?,claim_id=?,lease_until_ms=1,attempt=1 WHERE shadow=1",
    )
    .bind(event)
    .bind(Uuid::new_v4().to_string())
    .execute(&db)
    .await
    .unwrap();

    // Queue an urgent owner-thread dispatch on the live lane. The off
    // process is configured with a matching package and target below.
    sqlx::query(
        "INSERT INTO capability_thread_alerts(delivery_key,owner_id,capability_seq,conversation_id,event_name,severity,text,at_ms)
         SELECT 'cap-alert:fixture',owner_id,seq,?,'watcher_failed','warn','Fixture alert',1
         FROM capability_versions WHERE capability_id='restart.watcher'",
    )
    .bind(convo.to_string())
    .execute(&db)
    .await
    .unwrap();
    let off = child(&root.0, false).await;
    let lease = sqlx::query_scalar::<_, i64>("SELECT lease_deadline_ms FROM production_supervisors WHERE namespace='orkestr:durable-timers'")
        .fetch_one(&db).await.unwrap();
    wait_for(async || {
        sqlx::query_scalar::<_, i64>("SELECT lease_deadline_ms FROM production_supervisors WHERE namespace='orkestr:durable-timers'")
            .fetch_one(&db).await.unwrap() > lease
    }).await;
    assert!(effects(&db).await.is_empty());
    let pending: (i64, i64) = sqlx::query_as(
        "SELECT next_run_at_ms,lease_until_ms FROM capability_watch_timers t CROSS JOIN capability_hook_cursors c WHERE t.shadow=1 AND c.shadow=1"
    ).fetch_one(&db).await.unwrap();
    assert_eq!(pending, (1, 1));
    let delivery: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM capability_thread_alerts),
                (SELECT count(*) FROM conversation_posts),
                (SELECT count(*) FROM execution_window_queue)",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(delivery, (1, 0, 0));
    stop(off).await;

    let enabled = child(&root.0, true).await;
    // The watcher runs at once; the hook's expired claim is retried after five seconds.
    let mut consumed = 0_i64;
    wait_for(async || {
        consumed =
            sqlx::query_scalar("SELECT last_seq FROM capability_hook_cursors WHERE shadow=1")
                .fetch_one(&db)
                .await
                .unwrap();
        consumed != 0 && effects(&db).await.len() == 2
    })
    .await;
    assert_eq!(consumed, event);
    let committed = effects(&db).await;
    assert!(committed.iter().all(|(_, shadow)| *shadow));
    let live: (i64, i64, Option<i64>) = sqlx::query_as(
        "SELECT t.next_run_at_ms,c.last_seq,c.event_seq
         FROM capability_watch_timers t CROSS JOIN capability_hook_cursors c
         WHERE t.shadow=0 AND c.shadow=0",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(live, (1, 0, None));
    stop(enabled).await;
    let replay = child(&root.0, true).await;
    stop(replay).await;
    assert_eq!(effects(&db).await, committed);
}

#[tokio::test]
async fn serve_capability_child() {
    let Some(root) = std::env::var_os("CAPABILITY_RESTART_HOME").map(PathBuf::from) else {
        return;
    };
    let enabled = std::env::var("CAPABILITY_RESTART_ENABLED").as_deref() == Ok("1");
    let mut store = Store::open(&root.join("core.sqlite3"))
        .await
        .unwrap()
        .with_capability_lock_operations(enabled);
    if !enabled {
        let target = Uuid::new_v4();
        let qualification: LiveRunners = serde_json::from_value(json!({
            "restart.watcher": {"package_sha256": PACKAGE_DIGEST, "target": target},
            "restart.hook": {"package_sha256": PACKAGE_DIGEST, "target": target},
        }))
        .unwrap();
        store = store.with_live_capability_runners(qualification);
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let state = crate::AppState::new(
        store,
        Uuid::new_v4().simple().to_string(),
        format!("http://{address}"),
    )
    .unwrap();
    let bootstrap =
        TimerSupervisorBootstrap::new(state.store.clone(), root.clone(), root.join("timers.json"));
    let timers = state.start_timers(bootstrap.acquire().await.unwrap(), bootstrap);
    let serving = tokio::spawn(async move {
        axum::serve(
            listener,
            crate::router(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let temporary = root.join("ready.tmp");
    std::fs::write(&temporary, address.to_string()).unwrap();
    std::fs::rename(temporary, root.join("ready")).unwrap();
    tokio::task::spawn_blocking(|| {
        let mut buffer = String::new();
        std::io::stdin().read_to_string(&mut buffer).unwrap();
    })
    .await
    .unwrap();
    timers.shutdown().await.unwrap();
    serving.abort();
    let _ = serving.await;
}
