//! Operator alerts with a synthetic push transport (the sender's injected
//! resolver and connector), never a real push service.
use super::*;
use crate::push_send::tests::{probe, service, HOST, LOOPBACK};
use orkestr_v2_contracts::ConversationInput;
use orkestr_v2_store_sqlite::{
    browser_devices::DevicePolicy, push_subscriptions::PushSubscription,
};
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection};
use sqlx::Connection;
use std::fs;

const HASH: &str = "synthetic-hash";
const MINUTE: i64 = 60_000;
const DAY: i64 = 24 * 60 * MINUTE;
const CREATED: &str = "HTTP/1.1 201 Created\r\n\r\n";
const FAILED: &str = "HTTP/1.1 503 Service Unavailable\r\n\r\n";
const GONE: &str = "HTTP/1.1 410 Gone\r\n\r\n";
const T0: i64 = 1_900_000_000_000;

struct Phone {
    root: PathBuf,
    store: Store,
    owner: OwnerId,
    token: String,
    push: Push,
    chat: ConversationId,
}

async fn phone() -> Phone {
    let root = std::env::temp_dir().join(format!("push-alerts-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&root).unwrap();
    let store = Store::open(&root.join("core.sqlite3")).await.unwrap();
    store.setup("synthetic-owner", HASH).await.unwrap();
    let owner = store
        .credentials("synthetic-owner")
        .await
        .unwrap()
        .unwrap()
        .0;
    let token = format!("browser:{}", uuid::Uuid::new_v4().simple());
    store
        .save_verified_device_session(&token, &owner, HASH, "Phone", DevicePolicy::default())
        .await
        .unwrap()
        .unwrap();
    let chat = store
        .create_conversation_authenticated(
            &token,
            &ConversationInput {
                client_request_id: "synthetic-alert-chat".into(),
                name: "Alerts".into(),
            },
        )
        .await
        .unwrap()
        .0
        .conversation_id;
    let push = Push::configure(&root, Some("on"), Some(HOST))
        .unwrap()
        .unwrap();
    let phone = Phone {
        root,
        store,
        owner,
        token,
        push,
        chat,
    };
    phone.subscribe().await;
    phone
}

impl Phone {
    async fn subscribe(&self) {
        assert!(self
            .store
            .set_push_subscription(
                &self.owner,
                &self.token,
                &PushSubscription {
                    endpoint: format!("https://{HOST}/send/alerts"),
                    p256dh: "synthetic-p256dh".into(),
                    auth: "synthetic-auth".into(),
                },
            )
            .await
            .unwrap());
    }
    async fn database(&self) -> SqliteConnection {
        let options = SqliteConnectOptions::new().filename(self.root.join("core.sqlite3"));
        SqliteConnection::connect_with(&options).await.unwrap()
    }
    async fn post(&self, author: &str, at: i64) {
        let mut database = self.database().await;
        sqlx::query(
            "INSERT INTO conversation_posts(id,owner_id,conversation_id,request_key,author,label,text,after_sequence,created_ms)
             VALUES(?1,?2,?3,?1,?4,'Synthetic','A synthetic secret',0,?5)",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(self.owner.to_string())
        .bind(self.chat.to_string())
        .bind(author)
        .bind(at)
        .execute(&mut database)
        .await
        .unwrap();
        database.close().await.unwrap();
    }
    async fn alert(&self, name: &str, severity: &str) {
        let mut database = self.database().await;
        sqlx::query(
            "INSERT INTO operator_alerts(id,owner_id,source,name,severity,state,action_item,title,first_seen,last_seen,count,resolved_at,updated_ms)
             VALUES(?1,?2,'synthetic',?1,?3,CASE WHEN ?3='ok' THEN 'resolved' ELSE 'firing' END,1,'A synthetic secret',1,1,1,CASE WHEN ?3='ok' THEN 1 END,1)
             ON CONFLICT(id) DO UPDATE SET severity=excluded.severity,state=excluded.state,resolved_at=excluded.resolved_at,count=count+1",
        )
        .bind(name)
        .bind(self.owner.to_string())
        .bind(severity)
        .execute(&mut database)
        .await
        .unwrap();
        database.close().await.unwrap();
    }
    fn notifier(&self, port: u16) -> AlertNotifier {
        AlertNotifier::new(probe(vec![LOOPBACK], port, true).sender, &self.root)
    }
    async fn round(&self, notifier: &AlertNotifier, at: i64) -> Option<i64> {
        notifier.round(&self.push, &self.store, at).await.unwrap()
    }
    fn done(self) {
        fs::remove_dir_all(self.root).unwrap();
    }
}

fn sent(seen: &Arc<std::sync::Mutex<Vec<String>>>) -> usize {
    seen.lock().unwrap().len()
}

#[tokio::test]
async fn a_new_alert_and_an_operator_post_are_one_push_and_never_repeat() {
    let p = phone().await;
    let (port, seen) = service(vec![Some(CREATED); 3]).await;
    let notifier = p.notifier(port);
    p.alert("old", "crit").await;
    p.post("operator", T0).await;
    assert_eq!(p.round(&notifier, T0).await, None, "only the start point");
    p.alert("disk", "warn").await;
    p.post("operator", T0).await;
    p.post("coordinator", T0).await;
    assert_eq!(p.round(&notifier, T0).await, None, "nothing left to do");
    assert_eq!(sent(&seen), 1);
    assert_eq!(p.push.announced(&p.owner).len(), 2);
    // Nothing about the news reaches the push service or the state file.
    let state = fs::read_to_string(p.root.join(STATE_FILE)).unwrap();
    assert!(!state.contains("secret") && !seen.lock().unwrap()[0].contains("secret"));
    // Repeats, coordinator messages and a restart are quiet.
    p.alert("disk", "warn").await;
    p.post("coordinator", T0).await;
    p.round(&notifier, T0 + 2 * MINUTE).await;
    p.round(&p.notifier(port), T0 + 4 * MINUTE).await;
    assert_eq!(sent(&seen), 1);
    p.done();
}

#[tokio::test]
async fn turning_push_on_again_announces_no_backlog() {
    let p = phone().await;
    let (port, seen) = service(vec![Some(FAILED), Some(CREATED)]).await;
    let before = p.notifier(port);
    p.round(&before, T0).await;
    p.alert("unsent", "crit").await;
    p.round(&before, T0).await;
    assert_eq!(sent(&seen), 1, "failed, so it waits in the saved state");
    drop(before);
    // Push is off for days: alerts and posts go on.
    p.alert("days-old", "crit").await;
    p.post("operator", T0 + DAY).await;
    let after = p.notifier(port);
    for minutes in [0, 2, 40] {
        p.round(&after, T0 + 3 * DAY + minutes * MINUTE).await;
    }
    assert_eq!(sent(&seen), 1);
    p.alert("new", "crit").await;
    p.round(&after, T0 + 3 * DAY + 41 * MINUTE).await;
    assert_eq!(sent(&seen), 2);
    p.done();
}

#[tokio::test]
async fn a_flapping_alert_is_quiet_until_its_pause_ends_but_becoming_critical_is_news() {
    let p = phone().await;
    let (port, seen) = service(vec![Some(CREATED); 4]).await;
    let notifier = p.notifier(port);
    p.round(&notifier, T0).await;
    p.alert("disk", "warn").await;
    p.round(&notifier, T0).await;
    p.alert("disk", "crit").await;
    let due = p.round(&notifier, T0 + 10_000).await;
    assert_eq!((sent(&seen), due), (1, Some(T0 + QUIET_MS)), "quiet time");
    p.round(&notifier, T0 + QUIET_MS).await;
    assert_eq!(sent(&seen), 2);
    p.alert("disk", "ok").await;
    p.round(&notifier, T0 + 3 * MINUTE).await;
    p.alert("disk", "crit").await;
    let due = p.round(&notifier, T0 + 4 * MINUTE).await;
    assert_eq!(
        (sent(&seen), due),
        (2, Some(T0 + 10_000 + ALERT_REPEAT_MS)),
        "looked at again when its pause ends"
    );
    p.round(&notifier, due.unwrap()).await;
    assert_eq!(sent(&seen), 3);
    p.done();
}

#[tokio::test]
async fn failed_sends_and_store_errors_share_one_limit() {
    let p = phone().await;
    let (port, seen) = service(vec![Some(FAILED); 8]).await;
    let notifier = p.notifier(port);
    p.round(&notifier, T0).await;
    p.post("operator", T0).await;
    let mut now = T0;
    for attempt in 1..=MAX_ATTEMPTS {
        if attempt == 3 {
            // The outcome of this send cannot be recorded.
            let mut database = p.database().await;
            sqlx::query("CREATE TRIGGER refuse BEFORE UPDATE ON push_subscriptions BEGIN SELECT RAISE(ABORT,'synthetic'); END")
                .execute(&mut database)
                .await
                .unwrap();
            database.close().await.unwrap();
        }
        let next = p.round(&notifier, now).await;
        assert_eq!(sent(&seen), attempt);
        let Some(next) = next else {
            assert_eq!(attempt, MAX_ATTEMPTS, "given up");
            break;
        };
        assert_eq!(next, now + BACKOFF_MS[(attempt - 1).min(3)]);
        now = next;
    }
    assert_eq!(p.round(&notifier, now + 20 * MINUTE).await, None);
    assert_eq!(sent(&seen), MAX_ATTEMPTS);
    p.done();
}

#[tokio::test]
async fn without_a_phone_nothing_is_kept_and_a_new_one_starts_fresh() {
    let p = phone().await;
    let (port, seen) = service(vec![Some(GONE), Some(CREATED)]).await;
    let notifier = p.notifier(port);
    p.round(&notifier, T0).await;
    p.post("operator", T0).await;
    p.round(&notifier, T0).await;
    p.post("operator", T0 + MINUTE).await;
    assert_eq!(p.round(&notifier, T0 + 2 * MINUTE).await, None);
    assert!(p.push.announced(&p.owner).is_empty());
    p.subscribe().await;
    for minutes in [4, 6] {
        p.round(&notifier, T0 + minutes * MINUTE).await;
    }
    assert_eq!(sent(&seen), 1);
    p.post("operator", T0 + 8 * MINUTE).await;
    p.round(&notifier, T0 + 8 * MINUTE).await;
    assert_eq!(sent(&seen), 2);
    p.done();
}

#[tokio::test(start_paused = true)]
async fn idle_waits_for_a_commit_and_a_due_retry_ends_the_wait() {
    let (wake, mut work) = tokio::sync::watch::channel(());
    let day = std::time::Duration::from_secs(24 * 3600);
    let idle = tokio::time::timeout(day, wait_for_work(&mut work, None));
    assert!(idle.await.is_err(), "no timer runs while idle");
    wake.send_replace(());
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        wait_for_work(&mut work, None),
    )
    .await
    .unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(6),
        wait_for_work(&mut work, Some(now_ms() + 5_000)),
    )
    .await
    .unwrap();
}
