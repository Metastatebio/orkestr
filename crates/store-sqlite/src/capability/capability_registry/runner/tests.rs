use super::*;
use crate::capability_registry::tests::{
    change, fixture as registry_fixture, health, install, proof, sample, Scratch, BROWSER,
};
use serde_json::{json, Value};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use std::{path::Path, process::Command, sync::Arc};

const EVENT: &str = "fixture.received";

const TARGET: Uuid = Uuid::from_u128(42);

fn qualify(store: Store, target: Uuid, capabilities: &[&str]) -> Store {
    store.with_live_capability_runners(
        capabilities
            .iter()
            .map(|name| {
                (
                    serde_json::from_value(json!(name)).unwrap(),
                    LiveRunner {
                        package_sha256: proof("package"),
                        target,
                    },
                )
            })
            .collect(),
    )
}

async fn fixture() -> (Scratch, Store, ConversationId, OwnerId) {
    let (scratch, store, chat, owner) = registry_fixture().await;
    (
        scratch,
        qualify(
            store,
            TARGET,
            &["example.hook", "example.watcher", "example.missing"],
        ),
        chat,
        owner,
    )
}

async fn activate(store: &Store, proposal: &CapabilityProposal) {
    let package = install(store, proposal).await;
    health(store, proposal, &package, ProbeResult::Healthy)
        .await
        .unwrap();
    change(store, proposal, LifecycleAction::Activate)
        .await
        .unwrap();
}

fn manifest_change(proposal: &mut CapabilityProposal, update: impl FnOnce(&mut Value)) {
    let mut manifest = serde_json::to_value(&proposal.manifest).unwrap();
    update(&mut manifest);
    proposal.manifest = serde_json::from_value(manifest).unwrap();
}

async fn publish(store: &Store, owner: &OwnerId, key: &str, now: i64) -> Result<()> {
    let mut tx = store.capability_runner_write().await?;
    append_event(&mut tx, owner, EVENT, key, "{}", now).await?;
    store.commit_capability_runner(tx).await
}

async fn hook(store: &Store, owner: &OwnerId, at: i64) -> Vec<HookDelivery> {
    let mut tx = store.capability_runner_write().await.unwrap();
    let claims = hooks::claim(
        store,
        &mut tx,
        &owner.to_string(),
        at,
        false,
        &store.live_runners_json().unwrap(),
    )
    .await
    .unwrap();
    store.commit_capability_runner(tx).await.unwrap();
    claims
}

async fn watch(store: &Store, owner: &OwnerId, at: i64) -> Vec<WatchClaim> {
    let mut tx = store.capability_runner_write().await.unwrap();
    let claims = watchers::claim(
        store,
        &mut tx,
        &owner.to_string(),
        at,
        false,
        &store.live_runners_json().unwrap(),
        None,
    )
    .await
    .unwrap();
    store.commit_capability_runner(tx).await.unwrap();
    claims
}

async fn finish(store: &Store, id: ClaimId, outcome: RunOutcome, at: i64) -> Result<Completion> {
    let mut tx = store.capability_runner_write().await?;
    let result = complete(store, &mut tx, id, outcome, at).await?;
    store.commit_capability_runner(tx).await?;
    Ok(result)
}

async fn durables(store: &Store) -> (i64, i64, i64, i64, i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM capability_events),
                (SELECT count(*) FROM capability_watch_timers),
                (SELECT count(*) FROM capability_hook_cursors),
                (SELECT count(*) FROM capability_effects),
                (SELECT count(*) FROM capability_thread_alerts),
                (SELECT count(*) FROM conversation_posts)",
    )
    .fetch_one(&store.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn switch_off_reopen_closes_all_runner_writes_with_active_and_pending_rows() {
    let (scratch, store, chat, owner) = fixture().await;
    let proposal = sample("hook", "1.0.0", &chat);
    activate(&store, &proposal).await;
    activate(&store, &sample("watcher", "1.0.0", &chat)).await;
    let now = now_ms();
    publish(&store, &owner, "pending", now).await.unwrap();
    let leased = hook(&store, &owner, now).await.remove(0);
    let watch = watch(&store, &owner, now + 16 * 60_000).await.remove(0);
    let target = Target::new(None).await;
    let prepared = store
        .prepare_capability_effect(leased.id, target.id())
        .await
        .unwrap()
        .unwrap();
    let before = durables(&store).await;
    store.close().await;

    let shadow = qualify(
        Store::open(&scratch.db()).await.unwrap(),
        TARGET,
        &["example.hook", "example.watcher"],
    );
    assert!(matches!(
        publish(&shadow, &owner, "blocked", now).await,
        Err(LOCK_OPERATIONS_DISABLED)
    ));
    assert!(matches!(
        shadow.claim_hook_deliveries(&owner).await,
        Err(LOCK_OPERATIONS_DISABLED)
    ));
    assert!(matches!(
        shadow.claim_watcher_runs(&owner).await,
        Err(LOCK_OPERATIONS_DISABLED)
    ));
    assert!(matches!(
        shadow
            .prepare_capability_effect(watch.id, target.id())
            .await,
        Err(LOCK_OPERATIONS_DISABLED)
    ));
    assert!(matches!(
        shadow.commit_capability_effect(&prepared, &target).await,
        Err(LOCK_OPERATIONS_DISABLED)
    ));
    for id in [leased.id, watch.id] {
        assert!(matches!(
            shadow
                .complete_capability_claim(id, RunOutcome::Succeeded)
                .await,
            Err(LOCK_OPERATIONS_DISABLED)
        ));
    }
    shadow.advance_capability_shadow().await.unwrap();
    shadow.advance_capability_live_maintenance().await.unwrap();
    assert_eq!(durables(&shadow).await, before);
    shadow
        .change_capability_lifecycle(
            BROWSER,
            &proposal.manifest.v1().id,
            &proposal.manifest.v1().version,
            &LifecycleAction::Disable,
        )
        .await
        .unwrap();
    let mut expected = before;
    expected.2 -= 2;
    assert_eq!(durables(&shadow).await, expected);
    let status: (bool, bool) = sqlx::query_as(
        "SELECT committed_at_ms IS NOT NULL,unconfirmed_at_ms IS NOT NULL
         FROM capability_effects WHERE effect_key=?",
    )
    .bind(prepared.key())
    .fetch_one(&shadow.pool)
    .await
    .unwrap();
    assert_eq!(status, (false, true));
    assert_eq!(target.mutations().await, 0);
}

#[tokio::test]
async fn lifecycle_registers_at_activation_and_fences_old_attempts_without_reconciliation() {
    let (_scratch, store, chat, owner) = fixture().await;
    let mut proposal = sample("hook", "1.0.0", &chat);
    manifest_change(&mut proposal, |m| {
        m["subscribes"] = json!(["capability.state_changed"])
    });
    let watcher = sample("watcher", "1.0.0", &chat);
    activate(&store, &proposal).await;
    activate(&store, &watcher).await;

    let now = now_ms();
    let first = hook(&store, &owner, now).await.remove(0);
    assert_eq!(first.event_name, "capability.state_changed");
    assert_eq!(
        serde_json::from_str::<Value>(&first.payload).unwrap(),
        json!({"capability_id":"example.hook","version":"1.0.0","transition":"activated"})
    );
    let timer = watch(&store, &owner, now + 16 * 60_000).await.remove(0);
    for proposal in [&proposal, &watcher] {
        change(&store, proposal, LifecycleAction::Disable)
            .await
            .unwrap();
    }
    assert!(hook(&store, &owner, now).await.is_empty());
    assert!(watch(&store, &owner, now + 16 * 60_000).await.is_empty());

    change(&store, &proposal, LifecycleAction::Activate)
        .await
        .unwrap();
    change(&store, &watcher, LifecycleAction::Activate)
        .await
        .unwrap();
    let current = hook(&store, &owner, now + 1_000).await.remove(0);
    assert_ne!(current.id.generation, first.id.generation);
    assert!(current.event_seq > first.event_seq);
    for old in [first.id, timer.id] {
        assert_eq!(
            finish(&store, old, RunOutcome::Succeeded, now)
                .await
                .unwrap(),
            Completion::Released
        );
    }

    change(&store, &proposal, LifecycleAction::Disable)
        .await
        .unwrap();
    let mut replacement = sample("hook", "2.0.0", &chat);
    manifest_change(&mut replacement, |m| {
        m["subscribes"] = json!(["capability.state_changed"])
    });
    activate(&store, &replacement).await;
    let newer = hook(&store, &owner, now + 1_000).await.remove(0);
    assert_ne!(current.id.capability_seq, newer.id.capability_seq);
    assert_eq!(
        finish(&store, current.id, RunOutcome::Succeeded, now)
            .await
            .unwrap(),
        Completion::Released
    );
}

#[tokio::test]
async fn hook_leases_fence_unclaimed_duplicate_expired_and_superseded_reports() {
    let (_scratch, store, chat, owner) = fixture().await;
    activate(&store, &sample("hook", "1.0.0", &chat)).await;
    let mut now = now_ms();
    publish(&store, &owner, "poison", now).await.unwrap();
    publish(&store, &owner, "next", now).await.unwrap();
    let mut first = None;
    for attempt in 1..=5 {
        let claim = hook(&store, &owner, now).await.remove(0);
        let earlier = *first.get_or_insert(claim.id);
        assert_eq!(claim.attempt, attempt);
        assert_eq!(claim.event_seq, 3);
        let forged = ClaimId {
            attempt_id: Uuid::new_v4(),
            ..claim.id
        };
        for stale in [forged, earlier].into_iter().filter(|id| *id != claim.id) {
            assert_eq!(
                finish(
                    &store,
                    stale,
                    RunOutcome::Failed(FailureCode::WorkerFailed),
                    now
                )
                .await
                .unwrap(),
                Completion::Released
            );
        }
        now = claim.deadline_at_ms;
        if attempt == 1 {
            assert_eq!(
                finish(&store, claim.id, RunOutcome::Succeeded, now)
                    .await
                    .unwrap(),
                Completion::Released
            );
            assert_eq!(
                finish(
                    &store,
                    claim.id,
                    RunOutcome::Failed(FailureCode::WorkerFailed),
                    now
                )
                .await
                .unwrap(),
                Completion::Released
            );
        }
        assert!(hook(&store, &owner, now).await.is_empty());
        now += 100_000;
    }
    let next = hook(&store, &owner, now).await.remove(0);
    assert_eq!(next.attempt, 1);
    assert_eq!(next.event_seq, 4);
    let dead: (i64, String) =
        sqlx::query_as("SELECT attempts,failure_code FROM capability_hook_failures")
            .fetch_one(&store.pool)
            .await
            .unwrap();
    assert_eq!(dead, (5, "deadline_exceeded".into()));
}

struct Target {
    pool: sqlx::SqlitePool,
    crash_after_commit: bool,
    rejected_body: Option<String>,
}

impl Target {
    async fn new(path: Option<&Path>) -> Self {
        let options = path.map_or_else(
            || "sqlite::memory:".parse().unwrap(),
            |path| {
                SqliteConnectOptions::new()
                    .filename(path)
                    .create_if_missing(true)
            },
        );
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE receipts(key TEXT PRIMARY KEY)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE effects(count INTEGER NOT NULL)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO effects VALUES(0)")
            .execute(&pool)
            .await
            .unwrap();
        Self {
            pool,
            crash_after_commit: false,
            rejected_body: None,
        }
    }

    async fn open_for_crash(path: &Path) -> Self {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(SqliteConnectOptions::new().filename(path))
            .await
            .unwrap();
        Self {
            pool,
            crash_after_commit: true,
            rejected_body: None,
        }
    }

    async fn mutations(&self) -> i64 {
        sqlx::query_scalar("SELECT count FROM effects")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}

impl EffectTarget for Target {
    fn id(&self) -> Uuid {
        TARGET
    }

    async fn apply_once(
        &self,
        effect: &PreparedEffect,
    ) -> std::result::Result<(), EffectTargetError> {
        if self.rejected_body.is_some() {
            return Err(EffectTargetError);
        }
        let mut tx = self.pool.begin().await.map_err(|_| EffectTargetError)?;
        let first = sqlx::query("INSERT INTO receipts VALUES(?) ON CONFLICT DO NOTHING")
            .bind(effect.key())
            .execute(&mut *tx)
            .await
            .map_err(|_| EffectTargetError)?;
        if first.rows_affected() != 0 {
            if now_ms() >= effect.deadline_at_ms() {
                return Err(EffectTargetError);
            }
            sqlx::query("UPDATE effects SET count=count+1")
                .execute(&mut *tx)
                .await
                .map_err(|_| EffectTargetError)?;
        }
        tx.commit().await.map_err(|_| EffectTargetError)?;
        if self.crash_after_commit {
            std::process::exit(73);
        }
        Ok(())
    }
}

impl EffectReceiptLookup for Target {
    fn committed<'a>(
        &'a self,
        target: Uuid,
        key: &'a str,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = std::result::Result<bool, EffectTargetError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            assert_eq!(target, self.id());
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM receipts WHERE key=?)")
                .bind(key)
                .fetch_one(&self.pool)
                .await
                .map_err(|_| EffectTargetError)
        })
    }
}

#[tokio::test]
async fn crash_after_target_commit() {
    let Some(core) = std::env::var_os("CAPABILITY_EFFECT_CRASH_DB").map(std::path::PathBuf::from)
    else {
        return;
    };
    let store = Store::open(&core)
        .await
        .unwrap()
        .with_capability_lock_operations(true);
    let store = qualify(store, TARGET, &["example.hook"]);
    let (owner, _) = store.credentials("synthetic-owner").await.unwrap().unwrap();
    let claim = store.claim_hook_deliveries(&owner).await.unwrap().remove(0);
    let target = Target::open_for_crash(&core.with_file_name("effect-target.sqlite3")).await;
    let effect = store
        .prepare_capability_effect(claim.id, target.id())
        .await
        .unwrap()
        .unwrap();
    store
        .commit_capability_effect(&effect, &target)
        .await
        .unwrap();
    panic!("worker must terminate after the target commit");
}

#[tokio::test]
async fn target_applies_once_across_process_crash_and_reclaimed_attempt() {
    let (scratch, store, chat, owner) = fixture().await;
    activate(&store, &sample("hook", "1.0.0", &chat)).await;
    publish(&store, &owner, "effect", now_ms()).await.unwrap();
    let core = scratch.db();
    let target = Target::new(Some(&core.with_file_name("effect-target.sqlite3"))).await;
    store.close().await;

    let test = format!(
        "{}::crash_after_target_commit",
        module_path!().split_once("::").unwrap().1
    );
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &test])
        .env_clear()
        .env("CAPABILITY_EFFECT_CRASH_DB", &core)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(73));
    assert_eq!(target.mutations().await, 1);
    let store = Store::open(&core)
        .await
        .unwrap()
        .with_capability_lock_operations(true);
    let store = qualify(store, TARGET, &["example.hook"]);
    let deadline: i64 =
        sqlx::query_scalar("SELECT lease_until_ms FROM capability_hook_cursors WHERE shadow=0")
            .fetch_one(&store.pool)
            .await
            .unwrap();
    let earlier_key: String = sqlx::query_scalar(
        "SELECT effect_key FROM capability_effects WHERE committed_at_ms IS NULL",
    )
    .fetch_one(&store.pool)
    .await
    .unwrap();
    assert!(hook(&store, &owner, deadline).await.is_empty());
    let retry = hook(&store, &owner, deadline + 5_000).await.remove(0);
    assert!(matches!(
        finish(&store, retry.id, RunOutcome::Succeeded, deadline + 5_000).await,
        Err(ResourceError::Conflict("capability_effect_not_committed"))
    ));
    let permit = store
        .prepare_capability_effect(retry.id, target.id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(permit.key(), earlier_key);
    assert!(store
        .commit_capability_effect(&permit, &target)
        .await
        .unwrap());
    assert!(store
        .commit_capability_effect(&permit, &target)
        .await
        .unwrap());
    assert_eq!(
        store
            .complete_capability_claim(retry.id, RunOutcome::Succeeded)
            .await
            .unwrap(),
        Completion::Applied
    );
    assert_eq!(target.mutations().await, 1);
}

#[tokio::test]
async fn watcher_report_at_deadline_cannot_record_a_success_before_timeout_poll() {
    let (_scratch, store, chat, owner) = fixture().await;
    activate(&store, &sample("watcher", "1.0.0", &chat)).await;
    let claim = watch(&store, &owner, now_ms() + 16 * 60_000)
        .await
        .remove(0);
    assert_eq!(
        finish(
            &store,
            claim.id,
            RunOutcome::Succeeded,
            claim.deadline_at_ms
        )
        .await
        .unwrap(),
        Completion::Released
    );
    assert_eq!(durables(&store).await.3, 0);
}

#[tokio::test]
async fn overlap_preserves_first_calendar_slot_during_execution_and_backoff() {
    for mode in ["skip", "queue"] {
        let (_scratch, store, chat, owner) = fixture().await;
        let mut watcher = sample("watcher", "1.0.0", &chat);
        manifest_change(&mut watcher, |m| {
            m["trigger"] = json!({
                "schedule":"*:0/15","deadline":"1h","overlap":mode,
                "retry":{"max_attempts":2,"backoff":"1h"}
            })
        });
        activate(&store, &watcher).await;
        let first = watch(&store, &owner, now_ms() + 15 * 60_000)
            .await
            .remove(0);
        let slot = first.scheduled_at_ms + 15 * 60_000;
        let failure = finish(
            &store,
            first.id,
            RunOutcome::Failed(FailureCode::WorkerFailed),
            slot - 1,
        )
        .await
        .unwrap();
        let Completion::RetryAt(retry_at) = failure else {
            panic!("{failure:?}");
        };
        assert!(watch(&store, &owner, slot + 1).await.is_empty());
        let next = watch(&store, &owner, retry_at).await.remove(0);
        assert_eq!(
            (next.scheduled_at_ms, next.attempt),
            (first.scheduled_at_ms, 2)
        );
        let target = Target::new(None).await;
        let effect = store
            .prepare_capability_effect(next.id, target.id())
            .await
            .unwrap()
            .unwrap();
        assert!(store
            .commit_capability_effect(&effect, &target)
            .await
            .unwrap());
        assert_eq!(
            finish(&store, next.id, RunOutcome::Succeeded, retry_at)
                .await
                .unwrap(),
            Completion::Applied
        );
        let queued = watch(&store, &owner, retry_at).await;
        if mode == "queue" {
            assert_eq!(queued[0].scheduled_at_ms, slot);
        } else {
            assert!(queued.is_empty());
        }
    }
}

#[tokio::test]
async fn an_urgent_alert_of_an_archived_thread_reaches_the_operator() {
    let (_scratch, store, chat, owner) = fixture().await;
    let mut proposal = sample("watcher", "1.0.0", &chat);
    manifest_change(&mut proposal, |m| {
        m["owner"]["thread"] = json!("thread:sample-maintainer");
        m["alert_route"]["default"] = json!("warn");
    });
    sqlx::query(
        "INSERT INTO conversation_lineage(owner_id,conversation_id,source_instance,source_thread_id,recorded_at_ms)
         VALUES(?,?,'fixture','sample-maintainer',?)",
    )
    .bind(owner.to_string()).bind(chat.to_string()).bind(now_ms())
    .execute(&store.pool).await.unwrap();
    let package = install(&store, &proposal).await;
    health(&store, &proposal, &package, ProbeResult::Healthy)
        .await
        .unwrap();
    change(&store, &proposal, LifecycleAction::Activate)
        .await
        .unwrap();
    health(&store, &proposal, &package, ProbeResult::Failed)
        .await
        .unwrap();
    let at = now_ms() + 16 * 60_000;
    let run = watch(&store, &owner, at).await.remove(0);
    finish(
        &store,
        run.id,
        RunOutcome::Failed(FailureCode::WorkerFailed),
        at,
    )
    .await
    .unwrap();
    store
        .archive_conversation(BROWSER, &owner, &chat)
        .await
        .unwrap();
    let mut tx = store.capability_runner_write().await.unwrap();
    supervise_live_alerts(&store, &mut tx, &owner, now_ms())
        .await
        .unwrap();
    store.commit_capability_runner(tx).await.unwrap();
    let (posts, messages): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM conversation_posts),(SELECT count(*) FROM messages)",
    )
    .fetch_one(&store.pool)
    .await
    .unwrap();
    assert_eq!((posts, messages), (0, 0));
    let snapshot = store.operator_alerts(BROWSER).await.unwrap();
    assert!(
        snapshot
            .alerts
            .iter()
            .any(|alert| format!("{alert:?}").contains("Watcher attempts exhausted")),
        "{:?}",
        snapshot.alerts
    );
}

#[tokio::test]
async fn urgent_alert_reaches_named_thread_and_routine_warning_reaches_digest() {
    let (_scratch, store, chat, owner) = fixture().await;
    let mut proposal = sample("watcher", "1.0.0", &chat);
    manifest_change(&mut proposal, |m| {
        m["owner"]["thread"] = json!("thread:sample-maintainer");
        m["alert_route"]["default"] = json!("warn");
    });
    sqlx::query(
        "INSERT INTO conversation_lineage(owner_id,conversation_id,source_instance,source_thread_id,recorded_at_ms)
         VALUES(?,?,'fixture','sample-maintainer',?)",
    )
    .bind(owner.to_string()).bind(chat.to_string()).bind(now_ms())
    .execute(&store.pool).await.unwrap();
    let package = install(&store, &proposal).await;
    health(&store, &proposal, &package, ProbeResult::Healthy)
        .await
        .unwrap();
    change(&store, &proposal, LifecycleAction::Activate)
        .await
        .unwrap();
    health(&store, &proposal, &package, ProbeResult::Failed)
        .await
        .unwrap();
    let at = now_ms() + 16 * 60_000;
    let run = watch(&store, &owner, at).await.remove(0);
    finish(
        &store,
        run.id,
        RunOutcome::Failed(FailureCode::WorkerFailed),
        at,
    )
    .await
    .unwrap();
    let mut tx = store.capability_runner_write().await.unwrap();
    supervise_live_alerts(&store, &mut tx, &owner, now_ms())
        .await
        .unwrap();
    supervise_live_alerts(&store, &mut tx, &owner, now_ms())
        .await
        .unwrap();
    store.commit_capability_runner(tx).await.unwrap();
    let posts: Vec<(String, String)> =
        sqlx::query_as("SELECT conversation_id,text FROM conversation_posts")
            .fetch_all(&store.pool)
            .await
            .unwrap();
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].0, chat.to_string());
    assert!(posts[0].1.contains("Watcher attempts exhausted"));
    let digest: (String, bool, i64) = sqlx::query_as(
        "SELECT severity,action_item,count FROM operator_alerts WHERE name='health_failed'",
    )
    .fetch_one(&store.pool)
    .await
    .unwrap();
    assert_eq!(digest, ("warn".into(), false, 1));
    let snapshot = store.operator_alerts(BROWSER).await.unwrap();
    let routine: Vec<_> = snapshot
        .alerts
        .iter()
        .filter(|alert| alert.in_capability_digest())
        .collect();
    assert_eq!(routine.len(), 1);
    assert_eq!(routine[0].name, "health_failed");

    health(&store, &proposal, &package, ProbeResult::Healthy)
        .await
        .unwrap();
    let state: String =
        sqlx::query_scalar("SELECT state FROM operator_alerts WHERE name='health_failed'")
            .fetch_one(&store.pool)
            .await
            .unwrap();
    assert_eq!(state, "resolved");
}

#[tokio::test]
async fn failure_reports_are_bounded_and_the_dead_letter_advances_the_cursor() {
    let (_scratch, store, chat, owner) = fixture().await;
    let mut proposal = sample("hook", "1.0.0", &chat);
    manifest_change(&mut proposal, |m| {
        m["owner"]["thread"] = json!(format!("thread:{chat}"))
    });
    activate(&store, &proposal).await;
    let mut now = now_ms();
    publish(&store, &owner, "poison", now).await.unwrap();
    publish(&store, &owner, "next", now).await.unwrap();

    let raw = format!("synthetic credential marker\n{}", "💥".repeat(200));
    let mut target = Target::new(None).await;
    target.rejected_body = Some(raw.clone());
    let target = Arc::new(target);
    let store = store.with_capability_effect_receipts(target.clone());
    for attempt in 1..=5 {
        let claim = hook(&store, &owner, now).await.remove(0);
        let permit = store
            .prepare_capability_effect(claim.id, target.id())
            .await
            .unwrap()
            .unwrap();
        assert!(store
            .commit_capability_effect(&permit, target.as_ref())
            .await
            .is_err());
        let result = finish(
            &store,
            claim.id,
            RunOutcome::Failed(FailureCode::WorkerFailed),
            now,
        )
        .await
        .unwrap();
        if attempt == 5 {
            assert_eq!(result, Completion::DeadLettered);
        } else if let Completion::RetryAt(at) = result {
            now = at;
        }
    }
    assert_eq!(hook(&store, &owner, now).await[0].event_seq, 4);
    let (code, what): (String, String) = sqlx::query_as(
        "SELECT failure_code,what FROM capability_hook_failures CROSS JOIN operator_alerts WHERE name='hook_dead_letter'",
    ).fetch_one(&store.pool).await.unwrap();
    let mut tx = store.capability_runner_write().await.unwrap();
    supervise_live_alerts(&store, &mut tx, &owner, now)
        .await
        .unwrap();
    store.commit_capability_runner(tx).await.unwrap();
    let text: String =
        sqlx::query_scalar("SELECT text FROM conversation_posts WHERE conversation_id=?")
            .bind(chat.to_string())
            .fetch_one(&store.pool)
            .await
            .unwrap();
    assert!(!text.contains("synthetic credential marker") && text.len() <= 512);
    assert_eq!(target.mutations().await, 0);
    assert_eq!(
        (code.as_str(), what.as_str()),
        ("worker_failed", "worker_failed")
    );
}

#[tokio::test]
async fn maintenance_fence_refuses_enabled_runner_writes() {
    let (_scratch, store, _, owner) = fixture().await;
    let store = store.with_capability_write_fence(|| true);
    assert!(matches!(
        store.claim_hook_deliveries(&owner).await,
        Err(ResourceError::Conflict("capability_maintenance"))
    ));
}

mod regressions;

#[tokio::test]
async fn watcher_dispatch_read_token_requires_current_activation_attempt_and_grant() {
    use crate::capability_registry::{
        dispatch::{DispatchAuthorization, DispatchBroker, DispatchStart, WatcherBinding},
        read::{ReadRequest, Route},
        tests::grant,
    };
    let (_scratch, store, chat, owner) = fixture().await;
    let mut proposal = sample("watcher", "1.0.0", &chat);
    manifest_change(&mut proposal, |manifest| {
        manifest["permissions"] = json!(["core:read:conversation"])
    });
    activate(&store, &proposal).await;
    grant(&store, &proposal, &chat, true).await.unwrap();
    let owner_token = &"54".repeat(32);
    store.save_session(owner_token, &owner).await.unwrap();
    let issued = store
        .issue_agent_timer_grant(owner_token, &owner, &chat)
        .await
        .unwrap();
    let broker = DispatchBroker {
        deployment: Uuid::new_v4(),
        id: Uuid::new_v4(),
        owner: owner.clone(),
    };
    let manifest = proposal.manifest.v1();
    let binding = WatcherBinding {
        owner,
        conversation: chat.clone(),
        id: manifest.id.clone(),
        version: manifest.version.clone(),
        target: TARGET,
        operation: serde_json::from_value(json!("check")).unwrap(),
    };
    // The watcher runs every quarter hour, so one could fall into this test.
    sqlx::query("UPDATE capability_watch_timers SET next_run_at_ms=? WHERE shadow=0")
        .bind(now_ms() + 60 * 60_000)
        .execute(&store.pool)
        .await
        .unwrap();
    let held = store.registry_write().await.unwrap();
    let idle = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        store.claim_dispatch_watcher(&broker, &issued.grant, &binding),
    )
    .await
    .expect("an idle poll must not wait for the writer")
    .unwrap();
    assert!(idle.is_none());
    held.rollback().await.unwrap();
    sqlx::query("UPDATE capability_watch_timers SET next_run_at_ms=0 WHERE shadow=0")
        .execute(&store.pool)
        .await
        .unwrap();
    let claim = store
        .claim_dispatch_watcher(&broker, &issued.grant, &binding)
        .await
        .unwrap()
        .unwrap();
    let mut call = DispatchStart {
        invocation: claim.scope.run,
        scope: claim.scope,
        id: manifest.id.clone(),
        version: manifest.version.clone(),
        operation: binding.operation.clone(),
        schema: None,
        schema_sha256: None,
        argument_sha256: proof("{}"),
        snapshot_sha256: proof("watcher-snapshot"),
        package: store.capability_registry(BROWSER, 0).await.unwrap().entries[0]
            .capability
            .package
            .clone()
            .unwrap(),
        deadline_at_ms: now_ms() + 10_000,
        watcher_target: Some(TARGET),
        replay_only: false,
        recovery_sha256: Some(proof("synthetic-watcher-recovery")),
    };
    call.scope.fence += 1;
    let bearer = "ca".repeat(32);
    let boot = Uuid::new_v4();
    assert!(store
        .start_capability_dispatch(&broker, &bearer, &issued.grant, &call, boot)
        .await
        .is_err());
    call.scope.fence -= 1;
    let DispatchAuthorization::Start {
        core_read: Some(token),
        ..
    } = store
        .start_capability_dispatch(&broker, &bearer, &issued.grant, &call, boot)
        .await
        .unwrap()
    else {
        panic!("watcher token")
    };
    let request = ReadRequest {
        route: Route::Conversation,
        query: Default::default(),
        chat: Some(chat.clone()),
        selector: None,
        grant: None,
    };
    assert!(store
        .capability_read(token.expose_to_trusted_gateway(), &request)
        .await
        .is_ok());
    sqlx::query("UPDATE capability_watch_timers SET attempt=attempt+1 WHERE shadow=0")
        .execute(&store.pool)
        .await
        .unwrap();
    assert!(store
        .capability_read(token.expose_to_trusted_gateway(), &request)
        .await
        .is_err());
    sqlx::query("UPDATE capability_watch_timers SET attempt=attempt-1 WHERE shadow=0")
        .execute(&store.pool)
        .await
        .unwrap();
    grant(&store, &proposal, &chat, false).await.unwrap();
    grant(&store, &proposal, &chat, true).await.unwrap();
    assert!(store
        .capability_read(token.expose_to_trusted_gateway(), &request)
        .await
        .is_err());

    let expired = now_ms() - 61_000;
    sqlx::query("UPDATE capability_watch_timers SET deadline_at_ms=? WHERE shadow=0")
        .bind(expired)
        .execute(&store.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE capability_audit SET deadline_at_ms=? WHERE invocation_id=?")
        .bind(expired)
        .bind(call.invocation.to_string())
        .execute(&store.pool)
        .await
        .unwrap();
    let result = store
        .claim_dispatch_watcher(&broker, &issued.grant, &binding)
        .await
        .unwrap();
    assert!(result.is_none());
    let active: Option<String> =
        sqlx::query_scalar("SELECT run_id FROM capability_watch_timers WHERE shadow=0")
            .fetch_one(&store.pool)
            .await
            .unwrap();
    assert_eq!(active, Some(call.invocation.to_string()));

    use crate::capability_registry::dispatch::{AbandonEvidence, DispatchAbandon};
    let current_boot = Uuid::new_v4();
    let result = store
        .abandon_capability_dispatch(
            &DispatchAbandon {
                invocation: call.invocation,
                deployment: broker.deployment,
                expires_at_ms: now_ms() + 30_000,
                evidence: AbandonEvidence::ChangedBoot {
                    boot_id: current_boot,
                },
            },
            current_boot,
            &json!({"abandon":"synthetic verified request"}),
        )
        .await
        .unwrap();
    assert_eq!(result.outcome, "timed_out");
    let active: Option<String> =
        sqlx::query_scalar("SELECT run_id FROM capability_watch_timers WHERE shadow=0")
            .fetch_one(&store.pool)
            .await
            .unwrap();
    assert!(
        active.is_none(),
        "operator abandonment releases the watcher attempt"
    );
}

#[tokio::test]
async fn watcher_dispatch_settles_operator_alert_with_attempt() {
    use crate::capability_registry::{dispatch::*, tests::grant};

    let (_scratch, store, chat, owner) = fixture().await;
    let mut proposal = sample("watcher", "1.0.0", &chat);
    manifest_change(&mut proposal, |manifest| {
        manifest["owner"]["thread"] = json!(format!("thread:{chat}"));
        manifest["permissions"] = json!(["core:deliver:operator-alert", "fs:read:evidence"]);
    });
    activate(&store, &proposal).await;
    let package = store.capability_registry(BROWSER, 0).await.unwrap().entries[0]
        .capability
        .package
        .clone()
        .unwrap();
    grant(&store, &proposal, &chat, true).await.unwrap();
    let owner_token = &"54".repeat(32);
    store.save_session(owner_token, &owner).await.unwrap();
    let issued = store
        .issue_agent_timer_grant(owner_token, &owner, &chat)
        .await
        .unwrap();
    let broker = DispatchBroker {
        deployment: Uuid::new_v4(),
        id: Uuid::new_v4(),
        owner: owner.clone(),
    };
    let manifest = proposal.manifest.v1();
    let binding = WatcherBinding {
        owner,
        conversation: chat.clone(),
        id: manifest.id.clone(),
        version: manifest.version.clone(),
        target: TARGET,
        operation: serde_json::from_value(json!("check")).unwrap(),
    };
    sqlx::query("UPDATE capability_watch_timers SET next_run_at_ms=0 WHERE shadow=0")
        .execute(&store.pool)
        .await
        .unwrap();
    let claim = store
        .claim_dispatch_watcher(&broker, &issued.grant, &binding)
        .await
        .unwrap()
        .unwrap();
    let boot = Uuid::new_v4();
    let call = DispatchStart {
        invocation: claim.scope.run,
        scope: claim.scope,
        id: binding.id,
        version: binding.version,
        operation: binding.operation,
        schema: None,
        schema_sha256: None,
        argument_sha256: proof("{}"),
        snapshot_sha256: proof("watcher-snapshot"),
        package,
        deadline_at_ms: now_ms() + 10_000,
        watcher_target: Some(TARGET),
        replay_only: false,
        recovery_sha256: Some(proof("watcher-recovery")),
    };
    let DispatchAuthorization::Start {
        settle_token,
        core_read: None,
        operator_alerts: true,
        ..
    } = store
        .start_capability_dispatch(&broker, &"ca".repeat(32), &issued.grant, &call, boot)
        .await
        .unwrap()
    else {
        panic!("reviewed watcher can request operator alerts")
    };
    let text = "🔔 2 alerts\n\n#C-0001 First case\n\n#C-0002 Second case";
    let settlement = DispatchSettle {
        scope: call.scope,
        invocation: call.invocation,
        outcome: InvocationOutcome::Succeeded,
        stop: StopEvidence {
            unit: format!("orkestr-cap-{}.service", call.invocation),
            boot_id: boot,
            admission_closed: true,
            cgroup_empty: true,
            observed_at_ms: now_ms(),
        },
        operator_alerts: vec![serde_json::from_value(json!({
            "event_id": "fixture:watcher:open", "text": text
        }))
        .unwrap()],
    };
    for _ in 0..2 {
        assert!(
            matches!(store.settle_capability_dispatch(&settle_token, &settlement).await.unwrap(),
            DispatchSettlement::Receipt(receipt) if receipt.alert_status.as_deref() == Some("committed"))
        );
    }
    let state: (i64, Option<String>) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM conversation_posts WHERE request_key LIKE 'cap-notify:%'), run_id
         FROM capability_watch_timers WHERE shadow=0",
    ).fetch_one(&store.pool).await.unwrap();
    assert_eq!(state, (1, None));
    let persisted: String = sqlx::query_scalar(
        "SELECT text FROM conversation_posts WHERE request_key LIKE 'cap-notify:%'",
    )
    .fetch_one(&store.pool)
    .await
    .unwrap();
    assert_eq!(persisted.as_bytes(), text.as_bytes());
}
