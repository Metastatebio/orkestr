use super::*;
use crate::production_runtime::ledger_fixture::LedgerCase;

const TOKEN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

pub(super) fn event(id: &str, severity: Severity) -> AlertEvent {
    AlertEvent {
        source: "synthetic:dev".into(),
        name: "capacity".into(),
        event_id: id.into(),
        severity,
        action_item: true,
        title: "<b>Capacity</b>".into(),
        case_id: Some("#C-123".into()),
        what: None,
        impact: None,
        action: None,
        link: Some("https://example.invalid/alerts".into()),
        occurred_at: None,
        first_seen: None,
        chat: None,
        name_only: false,
    }
}

pub(super) async fn issue(case: &LedgerCase) -> String {
    case.store()
        .create_alerts_service_credential(case.browser(), "synthetic-hash", "alerts", TOKEN)
        .await
        .unwrap()
        .unwrap()
}

pub(super) async fn write(case: &LedgerCase, events: &[AlertEvent]) -> usize {
    case.store()
        .write_operator_alerts(TOKEN, events)
        .await
        .unwrap()
}

pub(super) async fn read(case: &LedgerCase) -> AlertSnapshot {
    case.store().operator_alerts(case.browser()).await.unwrap()
}

#[tokio::test]
async fn operator_alerts_upsert_deduplicates_and_follows_incident_state() {
    let case = LedgerCase::new().await;
    issue(&case).await;
    let now = crate::conversation_resources::now_ms();
    let first = AlertEvent {
        occurred_at: Some(now - 1000),
        ..event("1", Severity::Warn)
    };
    assert_eq!(write(&case, std::slice::from_ref(&first)).await, 1);
    let id = read(&case).await.alerts[0].id.clone();
    assert_eq!(write(&case, &[first]).await, 0);
    write(
        &case,
        &[event("2", Severity::Crit), event("3", Severity::Warn)],
    )
    .await;
    let alert = &read(&case).await.alerts[0];
    assert_eq!((alert.count, alert.severity), (3, Severity::Crit));
    assert_eq!(alert.title, "<b>Capacity</b>");
    assert_eq!(alert.first_seen, now - 1000);
    assert!(alert.last_seen >= now);
    write(&case, &[event("4", Severity::Ok)]).await;
    let snapshot = read(&case).await;
    assert_eq!(snapshot.totals.firing_action, 0);
    assert!(snapshot.alerts[0].resolved_at.is_some());
    assert!(
        !snapshot.alerts[0].action_item,
        "Core clears the action flag on ok"
    );
    let old = AlertEvent {
        occurred_at: Some(now - 2000),
        ..event("5", Severity::Crit)
    };
    write(&case, &[old]).await;
    assert_eq!(read(&case).await.alerts[0].state, AlertState::Resolved);
    write(&case, &[event("6", Severity::Warn)]).await;
    let snapshot = read(&case).await;
    let alert = &snapshot.alerts[0];
    assert_eq!(alert.id, id);
    assert_eq!(alert.first_seen, now - 2000);
    assert_eq!(
        (alert.count, alert.severity, alert.state, alert.resolved_at),
        (6, Severity::Warn, AlertState::Firing, None)
    );
    assert_eq!(snapshot.totals.firing_action, 1);
    case.finish().await;
}

async fn new_names(case: &LedgerCase) -> Vec<String> {
    let snapshot = read(case).await;
    let mut rows = snapshot.alerts;
    rows.retain(|alert| alert.is_new(snapshot.seen));
    rows.sort_by_key(|alert| std::cmp::Reverse(alert.opened));
    rows.into_iter().map(|alert| alert.name).collect()
}

async fn opened(case: &LedgerCase, name: &str) -> i64 {
    let alerts = read(case).await.alerts;
    alerts.iter().find(|a| a.name == name).unwrap().opened
}

fn named(name: &str, id: &str, severity: Severity, at: i64) -> AlertEvent {
    AlertEvent {
        name: name.into(),
        occurred_at: Some(at),
        ..event(id, severity)
    }
}

async fn see(case: &LedgerCase, seen: i64) -> i64 {
    case.store()
        .mark_operator_alerts_seen(case.browser(), seen)
        .await
        .unwrap()
}

#[tokio::test]
async fn whatever_reaches_core_after_the_mark_is_new_whatever_its_own_time() {
    let case = LedgerCase::new().await;
    issue(&case).await;
    let now = crate::conversation_resources::now_ms();
    // Two in one batch, at the same time, still have an order.
    write(
        &case,
        &[
            named("a", "1", Severity::Warn, now),
            named("b", "1", Severity::Warn, now),
        ],
    )
    .await;
    assert_eq!(new_names(&case).await, ["b", "a"]);
    see(&case, opened(&case, "a").await).await;
    assert_eq!(new_names(&case).await, ["b"]);
    see(&case, opened(&case, "b").await).await;
    // Delivered late, stamped long before the mark, or at the same time.
    write(&case, &[named("late", "1", Severity::Warn, now - HOUR_MS)]).await;
    write(&case, &[named("equal", "1", Severity::Warn, now)]).await;
    assert_eq!(new_names(&case).await, ["equal", "late"]);
    see(&case, opened(&case, "equal").await).await;
    assert!(new_names(&case).await.is_empty());
    // A repeat is not news; coming back after recovery is, also with an
    // imported first sighting, and an older retry does not undo it.
    write(&case, &[named("a", "2", Severity::Warn, now + 1)]).await;
    assert!(new_names(&case).await.is_empty());
    write(&case, &[named("a", "3", Severity::Ok, now + 2)]).await;
    let again = AlertEvent {
        first_seen: Some(now - RETENTION_MS),
        ..named("a", "4", Severity::Warn, now + 3)
    };
    write(&case, &[again]).await;
    assert_eq!(new_names(&case).await, ["a"]);
    write(&case, &[named("a", "5", Severity::Warn, now - 5000)]).await;
    assert_eq!(new_names(&case).await, ["a"]);
    // Becoming critical is news too, once.
    see(&case, opened(&case, "a").await).await;
    write(&case, &[named("a", "6", Severity::Crit, now + 4)]).await;
    assert_eq!(new_names(&case).await, ["a"]);
    see(&case, opened(&case, "a").await).await;
    write(&case, &[named("a", "7", Severity::Crit, now + 5)]).await;
    assert!(new_names(&case).await.is_empty());
    case.finish().await;
}

#[tokio::test]
async fn the_mark_never_goes_back_nor_past_what_core_has_opened() {
    let case = LedgerCase::new().await;
    issue(&case).await;
    assert_eq!(see(&case, i64::MAX).await, 0, "nothing opened yet");
    write(&case, &[event("1", Severity::Warn)]).await;
    let first = opened(&case, "capacity").await;
    assert_eq!(see(&case, i64::MAX).await, first);
    assert_eq!(see(&case, 5).await, first);
    let now = crate::conversation_resources::now_ms();
    write(&case, &[named("next", "1", Severity::Warn, now)]).await;
    assert_eq!(new_names(&case).await, ["next"]);
    assert!(matches!(
        case.store()
            .mark_operator_alerts_seen(case.browser(), -1)
            .await,
        Err(WriteError::Store(StoreError::Invalid))
    ));
    assert!(matches!(
        case.store().mark_operator_alerts_seen("unknown", 1).await,
        Err(WriteError::Unauthorized)
    ));
    // Pruned alerts leave no number behind.
    sqlx::query("UPDATE operator_alerts SET state='resolved',severity='ok',resolved_at=1")
        .execute(&case.store().pool)
        .await
        .unwrap();
    write(&case, &[named("last", "1", Severity::Warn, now)]).await;
    let kept: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sidebar_read_marks WHERE entry_key LIKE 'inbox:open:%'",
    )
    .fetch_one(&case.store().pool)
    .await
    .unwrap();
    assert_eq!(kept, 1);
    assert_eq!(new_names(&case).await, ["last"]);
    case.finish().await;
}

/// A warning that asks the owner for nothing.
fn quiet(name: &str, at: i64) -> AlertEvent {
    AlertEvent {
        action_item: false,
        ..named(name, "1", Severity::Warn, at)
    }
}

async fn fill(case: &LedgerCase, prefix: &str, count: usize, at: i64) {
    let rows: Vec<_> = (0..count)
        .map(|i| quiet(&format!("{prefix}{i}"), at))
        .collect();
    for batch in rows.chunks(BATCH_MAX) {
        write(case, batch).await;
    }
}

#[tokio::test]
async fn a_full_list_never_hides_an_unseen_opening_or_lets_a_mark_cover_it() {
    let case = LedgerCase::new().await;
    issue(&case).await;
    let now = crate::conversation_resources::now_ms();
    fill(&case, "old", LIST_MAX, now).await;
    see(&case, i64::MAX).await;
    // Late, with an older time than everything in the full list.
    let late = quiet("late", now - HOUR_MS);
    write(&case, &[late]).await;
    assert_eq!(new_names(&case).await, ["late"]);
    // More new ones than fit: marking all that is shown leaves the rest new.
    fill(&case, "new", LIST_MAX, now + 1).await;
    let shown = new_names(&case).await;
    assert_eq!(shown.len(), LIST_MAX);
    assert_eq!(shown.last().unwrap(), "late", "the oldest are shown first");
    see(&case, opened(&case, &shown[0]).await).await;
    assert_eq!(new_names(&case).await, [format!("new{}", LIST_MAX - 1)]);
    // A capability notice that opens again is new as well.
    let mut notice = named("notice", "1", Severity::Warn, now);
    notice.source = "capability:synthetic".into();
    notice.action_item = false;
    see(&case, i64::MAX).await;
    write(&case, &[notice]).await;
    assert_eq!(new_names(&case).await, ["notice"]);
    // What is critical is never cut off, even when it is old and everything else is new.
    // Nor is one that asks the owner for something. His mark never covers what was left out.
    fill(&case, "more", LIST_MAX + 1, now + 2).await;
    write(&case, &[named("crit", "1", Severity::Crit, now - HOUR_MS)]).await;
    write(&case, &[named("ask", "1", Severity::Warn, now - HOUR_MS)]).await;
    let shown = read(&case).await.alerts;
    for name in ["crit", "ask"] {
        assert!(shown.iter().any(|alert| alert.name == name), "{name}");
    }

    let opened: Vec<(String, i64)> = sqlx::query_as(
        "SELECT a.name,marker FROM sidebar_read_marks JOIN operator_alerts a ON entry_key='inbox:open:'||a.id
         WHERE a.name GLOB 'more*' ORDER BY marker",
    )
    .fetch_all(&case.store().pool)
    .await
    .unwrap();
    let left_out = |name: &str| shown.iter().all(|alert| alert.name != name);
    let first = opened.iter().find(|(name, _)| left_out(name)).unwrap().1;
    see(&case, i64::MAX).await;
    assert_eq!(read(&case).await.seen, first - 1);
    case.finish().await;
}

fn mail(name: &str, at: i64) -> AlertEvent {
    AlertEvent {
        source: "inbox:Mail".into(),
        action_item: false,
        ..named(name, "1", Severity::Info, at)
    }
}

#[tokio::test]
async fn copied_items_are_not_listed_and_never_displace_an_alert() {
    let case = LedgerCase::new().await;
    issue(&case).await;
    let now = crate::conversation_resources::now_ms();
    write(&case, &[named("alert", "1", Severity::Warn, now)]).await;
    write(
        &case,
        &[named("closed", "1", Severity::Ok, now - RETENTION_MS / 2)],
    )
    .await;
    let mails: Vec<_> = (0..=LIST_MAX as i64)
        .map(|i| mail(&format!("mail{i}"), now - 1000 + i))
        .collect();
    for batch in mails.chunks(BATCH_MAX) {
        write(&case, batch).await;
    }
    let snapshot = read(&case).await;
    assert_eq!(
        snapshot.alerts.iter().map(|a| &a.name).collect::<Vec<_>>(),
        ["alert", "closed"]
    );
    assert!(!snapshot.truncated);
    assert_eq!((snapshot.totals.firing, snapshot.totals.resolved), (1, 1));
    // Beyond the stored maximum the oldest mails go, not a closed alert.
    sqlx::query(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<2000)
         INSERT INTO operator_alerts (id,owner_id,source,name,severity,state,action_item,title,
                                      first_seen,last_seen,count,resolved_at,updated_ms)
         SELECT 'id' || i, ?, 'inbox:Mail', cast(i as text), 'info', 'firing',0,'test',1,i,1,NULL,?
         FROM n",
    )
    .bind(case.owner().to_string())
    .bind(now)
    .execute(&case.store().pool)
    .await
    .unwrap();
    write(&case, &[mail("last", now)]).await;
    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM operator_alerts")
        .fetch_one(&case.store().pool)
        .await
        .unwrap();
    assert_eq!(kept, RETAIN_MAX);
    assert_eq!(read(&case).await.totals.resolved, 1);
    case.finish().await;
}

#[tokio::test]
async fn a_copied_item_is_deleted_within_thirty_days() {
    const DAY: i64 = 24 * HOUR_MS;
    let case = LedgerCase::new().await;
    issue(&case).await;
    let now = crate::conversation_resources::now_ms();
    write(&case, &[mail("old", now)]).await;
    let age = |days: i64| {
        let pool = case.store().pool.clone();
        async move {
            sqlx::query(
                "UPDATE operator_alerts SET updated_ms=updated_ms-?1,resolved_at=resolved_at-?1",
            )
            .bind(days * DAY + 1000)
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    age(7).await;
    write(&case, &[mail("day 7", now)]).await;
    age(14).await;
    write(&case, &[mail("day 21", now)]).await;
    let rows: Vec<String> = sqlx::query_scalar("SELECT name FROM operator_alerts ORDER BY name")
        .fetch_all(&case.store().pool)
        .await
        .unwrap();
    assert_eq!(rows, ["day 21", "day 7"], "the row itself is gone");
    case.finish().await;
}

#[tokio::test]
async fn a_quiet_warning_closes_but_never_a_crit_or_a_question() {
    let case = LedgerCase::new().await;
    issue(&case).await;
    let plain = |name: &str, severity| AlertEvent {
        name: name.into(),
        action_item: false,
        ..event("1", severity)
    };
    let mut core = plain("core", Severity::Warn);
    core.source = "capability:synthetic".into();
    let mut question = plain("question", Severity::Warn);
    question.action_item = true;
    let crit = plain("crit", Severity::Crit);
    write(
        &case,
        &[plain("quiet", Severity::Warn), crit, question, core],
    )
    .await;
    sqlx::query("UPDATE operator_alerts SET updated_ms=updated_ms-?")
        .bind(QUIET_MS + 1000)
        .execute(&case.store().pool)
        .await
        .unwrap();
    write(&case, &[plain("fresh", Severity::Warn)]).await;
    let alerts = read(&case).await.alerts;
    let closed: Vec<_> = alerts
        .into_iter()
        .filter(|a| a.state == AlertState::Resolved)
        .map(|a| a.name)
        .collect();
    assert_eq!(closed, ["quiet"]);
    see(&case, i64::MAX).await;
    let again = AlertEvent {
        event_id: "2".into(),
        ..plain("quiet", Severity::Warn)
    };
    write(&case, &[again]).await;
    assert_eq!(new_names(&case).await, ["quiet"], "coming back is news");
    case.finish().await;
}

#[tokio::test]
async fn every_incident_of_one_batch_counts_in_order() {
    let case = LedgerCase::new().await;
    issue(&case).await;
    let now = crate::conversation_resources::now_ms();
    write(&case, &[named("a", "1", Severity::Crit, now)]).await;
    see(&case, i64::MAX).await;
    let events = [
        named("a", "2", Severity::Ok, now + 1),
        named("a", "3", Severity::Crit, now + 2),
    ];
    write(&case, &events).await;
    assert_eq!(new_names(&case).await, ["a"]);
    see(&case, i64::MAX).await;
    // Delivering the same events again changes nothing.
    assert_eq!(write(&case, &events).await, 0);
    assert!(new_names(&case).await.is_empty());
    assert_eq!(read(&case).await.alerts[0].count, 3);
    // A later warning does not take the crit down.
    write(&case, &[named("a", "4", Severity::Warn, now + 3)]).await;
    assert_eq!(read(&case).await.alerts[0].severity, Severity::Crit);
    case.finish().await;
}

#[tokio::test]
async fn operator_alerts_prunes_and_keeps_exact_totals_and_old_receipts() {
    let case = LedgerCase::new().await;
    issue(&case).await;
    let old = AlertEvent {
        occurred_at: Some(crate::conversation_resources::now_ms() - RETENTION_MS - 1000),
        ..event("expired", Severity::Ok)
    };
    write(&case, std::slice::from_ref(&old)).await;
    assert!(read(&case).await.alerts.is_empty());
    assert_eq!(write(&case, &[old]).await, 0);
    let info = AlertEvent {
        name: "notice".into(),
        ..event("notice", Severity::Info)
    };
    write(&case, &[info]).await;
    let owner = case.owner().to_string();
    sqlx::query(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<2000)
         INSERT INTO operator_alerts (id,owner_id,source,name,severity,state,action_item,title,
                                      first_seen,last_seen,count,resolved_at,updated_ms)
         SELECT 'id' || i, ?, 'synthetic', cast(i as text), 'ok', 'resolved',1,'test',
                1,i,1,?,1 FROM n",
    )
    .bind(owner)
    .bind(crate::conversation_resources::now_ms())
    .execute(&case.store().pool)
    .await
    .unwrap();
    write(&case, &[event("new", Severity::Warn)]).await;
    let snapshot = read(&case).await;
    assert_eq!(snapshot.alerts.len(), LIST_MAX);
    assert!(snapshot.truncated);
    assert_eq!(snapshot.totals.firing_action, 1);
    assert_eq!(snapshot.totals.firing, 2);
    assert_eq!(snapshot.totals.resolved, 1998);
    assert_eq!(snapshot.alerts[0].name, "capacity");
    assert_eq!(snapshot.alerts[2].name, "2000");
    case.finish().await;
}

#[tokio::test]
async fn operator_alerts_caps_validation_and_rate_are_atomic() {
    let case = LedgerCase::new().await;
    issue(&case).await;
    let valid = event("valid", Severity::Warn);
    for invalid in [
        AlertEvent {
            title: "é".repeat(129),
            ..valid.clone()
        },
        AlertEvent {
            impact: Some("two\nlines".into()),
            ..valid.clone()
        },
        AlertEvent {
            source: "s".repeat(129),
            ..valid.clone()
        },
        AlertEvent {
            link: Some("javascript:alert(1)".into()),
            ..valid.clone()
        },
        AlertEvent {
            link: Some("https://".into()),
            ..valid.clone()
        },
        AlertEvent {
            link: Some(format!("https://example.invalid/{}", "a".repeat(1024))),
            ..valid.clone()
        },
        AlertEvent {
            case_id: Some("anything".into()),
            ..valid.clone()
        },
    ] {
        assert!(matches!(
            case.store()
                .write_operator_alerts(TOKEN, &[valid.clone(), invalid])
                .await,
            Err(WriteError::Store(StoreError::Invalid))
        ));
    }
    assert!(read(&case).await.alerts.is_empty());
    for block in 0..WRITE_LIMIT as usize / BATCH_MAX {
        let rows: Vec<_> = (0..BATCH_MAX)
            .map(|i| event(&format!("{block}-{i}"), Severity::Warn))
            .collect();
        assert_eq!(write(&case, &rows).await, BATCH_MAX);
    }
    assert!(matches!(
        case.store().write_operator_alerts(TOKEN, &[valid]).await,
        Err(WriteError::RateLimited)
    ));
    assert_eq!(write(&case, &[event("0-0", Severity::Warn)]).await, 0);
    assert_eq!(read(&case).await.alerts[0].count, WRITE_LIMIT as u64);
    case.finish().await;
}

#[tokio::test]
async fn operator_alerts_down_steps_preserve_coordinator_and_refuse_alert_use() {
    let case = LedgerCase::new().await;
    case.store()
        .create_scoped_service_credential(
            case.browser(),
            "synthetic-hash",
            "coordinator",
            "coordinator-test-secret",
            Some(case.home()),
        )
        .await
        .unwrap()
        .unwrap();
    let mut tx = case
        .store()
        .pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .unwrap();
    crate::test_template::downgrade_read_indexes(&mut tx).await;
    rollback::downgrade(&mut tx).await;
    let (purpose, scope): (String, String) = sqlx::query_as(
        "SELECT purpose,conversation_scope FROM service_credentials WHERE label='coordinator'",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(purpose, "coordinator");
    assert_eq!(scope, case.home().to_string());
    tx.commit().await.unwrap();
    case.store().close().await;
    let reopened = Store::open(&case.database()).await.unwrap();
    let pins: Vec<(i64, String)> = sqlx::query_as(
        "SELECT version, lower(hex(checksum)) FROM _sqlx_migrations
         WHERE version BETWEEN 116 AND 117 ORDER BY version",
    )
    .fetch_all(&reopened.pool)
    .await
    .unwrap();
    assert_eq!(
        pins,
        [
            (
                116,
                concat!(
                    "14f64c657893d48cfe1059bedf88f52af5e6915a4cb39382c8",
                    "b78c662805c70142f1a8ec61d0a4e5ffe264cfbbccfd0d",
                )
                .into()
            ),
            (
                117,
                concat!(
                    "756f057651450677047adfb50e72c67f581fdc57eda8e6dec",
                    "19af94330b9e0e4a6792469fd47c7df4314db352018ae2f",
                )
                .into()
            ),
        ]
    );
    let id = reopened
        .create_alerts_service_credential(case.browser(), "synthetic-hash", "alerts", TOKEN)
        .await
        .unwrap()
        .unwrap();
    reopened
        .write_operator_alerts(TOKEN, &[event("1", Severity::Warn)])
        .await
        .unwrap();
    reopened
        .revoke_service_credential(case.browser(), &id)
        .await
        .unwrap();
    for check in [rollback::ROLLBACK_0117_CHECK, rollback::ROLLBACK_0116_CHECK] {
        let found: i64 = sqlx::query_scalar(check)
            .fetch_one(&reopened.pool)
            .await
            .unwrap();
        assert!(found > 0);
    }
    reopened.close().await;
    case.finish().await;
}

#[tokio::test]
async fn operator_alerts_owner_scope_and_expiry() {
    let case = LedgerCase::new().await;
    let id = issue(&case).await;
    write(&case, &[event("owner", Severity::Warn)]).await;
    let foreign = OwnerId(Uuid::new_v4());
    let mut conn = case.store().pool.acquire().await.unwrap();
    // The setup endpoint is a singleton. Exercise owner isolation independently.
    sqlx::raw_sql("PRAGMA ignore_check_constraints=ON")
        .execute(&mut *conn)
        .await
        .unwrap();
    sqlx::query("INSERT INTO owners(id,username,password_hash,singleton) VALUES(?,'synthetic-other-owner','synthetic-hash',2)")
        .bind(foreign.to_string()).execute(&mut *conn).await.unwrap();
    sqlx::raw_sql("PRAGMA ignore_check_constraints=OFF")
        .execute(&mut *conn)
        .await
        .unwrap();
    sqlx::query("UPDATE service_credentials SET expires_at=unixepoch()-1 WHERE id=?")
        .bind(id)
        .execute(&mut *conn)
        .await
        .unwrap();
    drop(conn);
    case.store()
        .save_session("browser:foreign", &foreign)
        .await
        .unwrap();
    let foreign_token = "b".repeat(64);
    case.store()
        .create_alerts_service_credential(
            "browser:foreign",
            "synthetic-hash",
            "other alerts",
            &foreign_token,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(case
        .store()
        .operator_alerts("browser:foreign")
        .await
        .unwrap()
        .alerts
        .is_empty());
    assert!(matches!(
        case.store()
            .write_operator_alerts(TOKEN, &[event("expired", Severity::Warn)])
            .await,
        Err(WriteError::Unauthorized)
    ));
    let mut foreign_alert = event("owner", Severity::Crit);
    foreign_alert.title = "Foreign synthetic alert".into();
    case.store()
        .write_operator_alerts(&foreign_token, &[foreign_alert])
        .await
        .unwrap();
    assert_eq!(read(&case).await.alerts[0].severity, Severity::Warn);
    assert_eq!(
        case.store()
            .operator_alerts("browser:foreign")
            .await
            .unwrap()
            .alerts[0]
            .severity,
        Severity::Crit
    );
    case.finish().await;
}

#[tokio::test]
async fn operator_alerts_prunes_receipts_after_thirty_days() {
    let case = LedgerCase::new().await;
    issue(&case).await;
    let expired = event("old", Severity::Warn);
    let recent = event("recent", Severity::Warn);
    let other_expired = event("other-old", Severity::Warn);
    let old_keys = [event_key(&expired), event_key(&other_expired)];
    assert_eq!(
        write(&case, &[expired.clone(), recent.clone(), other_expired]).await,
        3
    );

    for key in old_keys {
        sqlx::query(
            "UPDATE operator_alert_receipts SET received_ms=? WHERE owner_id=? AND event_key=?",
        )
        .bind(crate::conversation_resources::now_ms() - RECEIPT_RETENTION_MS - 1000)
        .bind(case.owner().to_string())
        .bind(key)
        .execute(&case.store().pool)
        .await
        .unwrap();
    }
    assert_eq!(write(&case, &[recent]).await, 0);
    let receipts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM operator_alert_receipts WHERE owner_id=?")
            .bind(case.owner().to_string())
            .fetch_one(&case.store().pool)
            .await
            .unwrap();
    assert_eq!(receipts, 1, "an idempotent write prunes expired receipts");
    assert_eq!(write(&case, std::slice::from_ref(&expired)).await, 1);
    assert_eq!(write(&case, &[expired]).await, 0);
    assert_eq!(read(&case).await.alerts[0].count, 4);
    case.finish().await;
}
