//! Finished answers and operator alerts with a synthetic push transport (the
//! sender's injected resolver and connector), never a real push service.
use super::*;
use crate::push_http::MUTES_FILE;
use crate::push_send::tests::{probe, service, HOST, LOOPBACK};
use orkestr_v2_contracts::{ConversationInput, SidebarKey};
use orkestr_v2_store_sqlite::{
    browser_devices::DevicePolicy, push_subscriptions::PushSubscription,
};
use sqlx::{Connection, SqliteConnection};

const HASH: &str = "synthetic-hash";
const MINUTE: i64 = 60_000;
const CREATED: &str = "HTTP/1.1 201 Created\r\n\r\n";
const FAILED: &str = "HTTP/1.1 503 Service Unavailable\r\n\r\n";
const GONE: &str = "HTTP/1.1 410 Gone\r\n\r\n";

struct Phone {
    root: PathBuf,
    store: Store,
    owner: OwnerId,
    token: String,
    push: Push,
    chat: ConversationId,
    /// A time safely after everything the test accepts "now".
    start: i64,
}

async fn phone() -> Phone {
    let root = std::env::temp_dir().join(format!("push-activity-{}", uuid::Uuid::new_v4()));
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
    let push = Push::configure(&root, Some("on"), Some(HOST))
        .unwrap()
        .unwrap();
    let chat = chat(&store, &token, "Garden").await;
    let phone = Phone {
        root,
        store,
        owner,
        token,
        push,
        chat,
        start: now_ms() + MINUTE,
    };
    phone.subscribe().await;
    phone
}

async fn chat(store: &Store, token: &str, name: &str) -> ConversationId {
    store
        .create_conversation_authenticated(
            token,
            &ConversationInput {
                client_request_id: format!("synthetic-{name}"),
                name: name.into(),
            },
        )
        .await
        .unwrap()
        .0
        .conversation_id
}

impl Phone {
    async fn subscribe(&self) {
        assert!(self
            .store
            .set_push_subscription(
                &self.owner,
                &self.token,
                &PushSubscription {
                    endpoint: format!("https://{HOST}/send/activity"),
                    p256dh: "synthetic-p256dh".into(),
                    auth: "synthetic-auth".into(),
                },
            )
            .await
            .unwrap());
    }
    async fn database(&self) -> SqliteConnection {
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(self.root.join("core.sqlite3"))
            .foreign_keys(false);
        SqliteConnection::connect_with(&options).await.unwrap()
    }
    /// A finished Deep answer in `chat`, without running a provider.
    async fn answer(&self, chat: &ConversationId, sequence: i64, text: &str) {
        let mut database = self.database().await;
        let run = uuid::Uuid::new_v4().to_string();
        for sql in [
            "PRAGMA ignore_check_constraints=ON",
            "INSERT INTO production_runs(id,context_id,incarnation_id,owner_id,conversation_id,session_id,native_session_id,
               provider_kind,binding_generation,message_id,event_id,scope_sequence,claim_generation,request_key,input_digest,
               lease_generation,dispatch_fence,lease_deadline_ms,attempt,state,dispatch_state,role)
             VALUES(?1,'x','x',?2,?3,?1,'x','codex',1,'x','input-'||?1,?4,0,?1,'x',1,1,1,1,'succeeded','reserved','deep')",
            "INSERT INTO events(id,owner_id,conversation_id,sequence,kind,schema_version) VALUES('event-'||?1,?2,?3,?4,'execution_accepted',9)",
            "INSERT INTO production_observations(event_id,run_id,run_sequence,semantic_digest,kind,lease_generation,dispatch_fence,receipt_state) VALUES('said-'||?1,?1,1,?1,'progress',1,1,'running')",
            "INSERT INTO production_payloads(id,event_id,owner_id,conversation_id,run_id,text) VALUES('text-'||?1,'said-'||?1,?2,?3,?1,?5)",
            "INSERT INTO production_acceptances(run_id,owner_id,conversation_id,completion_event_id,event_id,request_key,requested_revision,receipt_revision) VALUES(?1,?2,?3,'done-'||?1,'event-'||?1,?1,0,1)",
            "UPDATE conversations SET sequence=?4 WHERE id=?3",
        ] {
            let mut query = sqlx::query(sql);
            if !sql.starts_with("PRAGMA") {
                query = query
                    .bind(&run)
                    .bind(self.owner.to_string())
                    .bind(chat.to_string())
                    .bind(sequence)
                    .bind(text);
            }
            query.execute(&mut database).await.unwrap();
        }
        database.close().await.unwrap();
    }
    /// A post by `author` in `chat`, `ago` milliseconds before `start`.
    async fn post(&self, chat: &ConversationId, author: &str, ago: i64) {
        let mut database = self.database().await;
        sqlx::query(
            "INSERT INTO conversation_posts(id,owner_id,conversation_id,request_key,author,label,text,after_sequence,created_ms)
             VALUES(?1,?2,?3,?1,?4,'Synthetic','A synthetic secret post',0,?5)",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(self.owner.to_string())
        .bind(chat.to_string())
        .bind(author)
        .bind(self.start - ago)
        .execute(&mut database)
        .await
        .unwrap();
        database.close().await.unwrap();
    }
    async fn alert(&self, name: &str, severity: &str) {
        let mut database = self.database().await;
        sqlx::query(
            "INSERT INTO operator_alerts(id,owner_id,source,name,severity,state,action_item,title,first_seen,last_seen,count,resolved_at,updated_ms)
             VALUES(?1,?2,'synthetic',?1,?3,CASE WHEN ?3='ok' THEN 'resolved' ELSE 'firing' END,1,'Title '||?1,1,1,1,CASE WHEN ?3='ok' THEN 1 END,1)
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
    fn activity(&self, port: u16) -> Activity {
        Activity::new(probe(vec![LOOPBACK], port, true).sender, &self.root)
    }
    async fn round(&self, activity: &Activity, at: i64) -> usize {
        activity.round(&self.push, &self.store, at).await.unwrap()
    }
    /// What was announced, newest first, as chat id or alert id.
    fn announced(&self) -> Vec<String> {
        announced(&self.push, &self.owner)
            .unwrap()
            .into_iter()
            .map(|notice| match notice.subject {
                Subject::Answer { conversation, .. } => conversation.to_string(),
                Subject::Post {
                    conversation,
                    operator,
                    ..
                } => format!("{conversation} operator={operator}"),
                Subject::Alert { id } => id,
            })
            .collect()
    }
    fn done(self) {
        fs::remove_dir_all(self.root).unwrap();
    }
}

fn sent(seen: &Arc<std::sync::Mutex<Vec<String>>>) -> usize {
    seen.lock().unwrap().len()
}

#[tokio::test]
async fn an_answer_is_announced_once_also_after_a_restart() {
    let p = phone().await;
    let (port, seen) = service(vec![Some(CREATED); 3]).await;
    // Answered before the phone was subscribed and looked at: never announced.
    p.answer(&p.chat, 2, "An old answer").await;
    let first = p.activity(port);
    assert_eq!(p.round(&first, p.start).await, 0);
    p.answer(&p.chat, 4, "The synthetic secret answer").await;
    // An open chat gets time to mark it read.
    assert_eq!(p.round(&first, now_ms()).await, 0);
    assert_eq!(p.round(&first, p.start).await, 1);
    assert_eq!(p.announced(), [p.chat.to_string()]);
    assert_eq!(sent(&seen), 1);
    let state = fs::read_to_string(p.root.join(STATE_FILE)).unwrap();
    assert!(!state.contains("secret") && !state.contains("Garden"));
    assert!(!seen.lock().unwrap()[0].contains("Garden"));
    let restarted = p.activity(port);
    for minutes in [2, 4, 90] {
        assert_eq!(p.round(&restarted, p.start + minutes * MINUTE).await, 0);
    }
    assert_eq!(sent(&seen), 1);
    p.done();
}

#[tokio::test]
async fn a_burst_is_one_push_and_the_next_one_waits_for_the_quiet_time() {
    let p = phone().await;
    let (port, seen) = service(vec![Some(CREATED); 3]).await;
    let activity = p.activity(port);
    p.round(&activity, p.start).await;
    // A chat created later is announced too.
    let other = chat(&p.store, &p.token, "Travel").await;
    p.answer(&p.chat, 2, "One").await;
    p.answer(&p.chat, 3, "Two").await;
    p.answer(&other, 2, "Three").await;
    p.alert("whatsapp-down", "crit").await;
    assert_eq!(
        p.round(&activity, p.start).await,
        3,
        "one per chat or alert"
    );
    assert_eq!(sent(&seen), 1);
    p.answer(&p.chat, 5, "Four").await;
    assert_eq!(p.round(&activity, p.start + QUIET_MS - 1).await, 0);
    assert_eq!(sent(&seen), 1);
    assert_eq!(p.round(&activity, p.start + QUIET_MS).await, 1);
    assert_eq!(sent(&seen), 2);
    assert_eq!(
        p.announced().len(),
        3,
        "the newer answer replaced the older"
    );
    assert_eq!(p.announced()[0], p.chat.to_string());
    p.done();
}

#[tokio::test]
async fn silent_read_muted_and_hidden_chats_are_not_announced() {
    let p = phone().await;
    let (port, seen) = service(vec![Some(CREATED); 2]).await;
    let activity = p.activity(port);
    let (muted, hidden) = (
        chat(&p.store, &p.token, "Muted").await,
        chat(&p.store, &p.token, "Hidden").await,
    );
    let read = chat(&p.store, &p.token, "Read").await;
    p.round(&activity, p.start).await;
    p.push.set_muted(&muted, true).unwrap();
    p.store
        .set_sidebar_hidden(
            &p.token,
            &p.owner,
            &SidebarKey::V2(hidden.clone()),
            true,
            None,
        )
        .await
        .unwrap();
    p.answer(&p.chat, 2, "NO_REPLY").await;
    for chat in [&muted, &hidden, &read] {
        p.answer(chat, 2, "An answer").await;
    }
    p.store
        .mark_sidebar_read(&p.token, &p.owner, &SidebarKey::V2(read), 2)
        .await
        .unwrap();
    assert_eq!(p.round(&activity, p.start).await, 0);
    assert_eq!(sent(&seen), 0);
    // Unmuting announces new answers only.
    p.push.set_muted(&muted, false).unwrap();
    assert_eq!(p.round(&activity, p.start + MINUTE).await, 0);
    p.answer(&muted, 3, "A new answer").await;
    assert_eq!(p.round(&activity, p.start + 2 * MINUTE).await, 1);
    // Muting also hides what was already announced.
    p.push.set_muted(&muted, true).unwrap();
    assert!(p.announced().is_empty());
    // An unreadable list never counts as "nothing is muted".
    fs::write(p.root.join(MUTES_FILE), b"{").unwrap();
    assert!(activity
        .round(&p.push, &p.store, p.start + 4 * MINUTE)
        .await
        .is_err());
    p.done();
}

#[tokio::test]
async fn an_alert_is_announced_when_it_starts_or_becomes_critical() {
    let p = phone().await;
    let (port, seen) = service(vec![Some(CREATED); 4]).await;
    let activity = p.activity(port);
    p.alert("known", "warn").await;
    p.round(&activity, p.start).await;
    assert_eq!(p.round(&activity, p.start).await, 0, "already firing");
    p.alert("disk", "warn").await;
    assert_eq!(p.round(&activity, p.start + 2 * MINUTE).await, 1);
    // Repeats and flapping stay quiet, becoming critical does not.
    p.alert("disk", "warn").await;
    assert_eq!(p.round(&activity, p.start + 4 * MINUTE).await, 0);
    p.alert("disk", "crit").await;
    assert_eq!(p.round(&activity, p.start + 6 * MINUTE).await, 1);
    for minute in [8, 12, 16] {
        p.alert("disk", "ok").await;
        assert_eq!(p.round(&activity, p.start + minute * MINUTE).await, 0);
        p.alert("disk", "crit").await;
        assert_eq!(p.round(&activity, p.start + (minute + 2) * MINUTE).await, 0);
    }
    assert_eq!(sent(&seen), 2);
    // Still firing when the repeat time is over: announced again.
    assert_eq!(p.round(&activity, p.start + 36 * MINUTE).await, 1);
    p.done();
}

#[tokio::test]
async fn posts_written_into_a_chat_are_announced_and_alerts_are_marked() {
    let p = phone().await;
    let (port, seen) = service(vec![Some(CREATED); 3]).await;
    let activity = p.activity(port);
    let muted = chat(&p.store, &p.token, "Muted").await;
    p.push.set_muted(&muted, true).unwrap();
    p.post(&p.chat, "operator", 9_000).await;
    p.round(&activity, p.start).await;
    assert_eq!(p.round(&activity, p.start).await, 0, "older than the phone");
    p.post(&p.chat, "operator", 5_000).await;
    p.post(&p.chat, "coordinator", 4_000).await;
    p.post(&muted, "operator", 4_000).await;
    assert_eq!(p.round(&activity, p.start).await, 1);
    assert_eq!(p.announced(), [format!("{} operator=true", p.chat)]);
    assert!(!fs::read_to_string(p.root.join(STATE_FILE))
        .unwrap()
        .contains("secret"));
    p.post(&p.chat, "coordinator", 1_000).await;
    assert_eq!(p.round(&activity, p.start + 2 * MINUTE).await, 1);
    assert_eq!(p.announced(), [format!("{} operator=false", p.chat)]);
    assert_eq!(p.round(&activity, p.start + 4 * MINUTE).await, 0);
    assert_eq!(sent(&seen), 2);
    p.done();
}

#[tokio::test]
async fn failed_sends_are_retried_with_a_delay_and_then_dropped() {
    let p = phone().await;
    let (port, seen) = service(vec![Some(FAILED); 8]).await;
    let activity = p.activity(port);
    p.round(&activity, p.start).await;
    p.answer(&p.chat, 2, "An answer").await;
    let mut now = p.start;
    for attempt in 1..=MAX_ATTEMPTS {
        assert_eq!(p.round(&activity, now).await, 0);
        assert_eq!(sent(&seen), attempt);
        assert_eq!(p.round(&activity, now + 1_000).await, 0);
        assert_eq!(sent(&seen), attempt, "no retry before its delay");
        now += BACKOFF_MS[(attempt - 1).min(BACKOFF_MS.len() - 1)];
    }
    p.round(&activity, now + 5 * MINUTE).await;
    assert_eq!(sent(&seen), MAX_ATTEMPTS, "given up");
    p.done();
}

#[tokio::test]
async fn a_phone_that_subscribes_again_hears_nothing_old() {
    let p = phone().await;
    let (port, seen) = service(vec![Some(GONE), Some(CREATED)]).await;
    let activity = p.activity(port);
    p.round(&activity, p.start).await;
    p.answer(&p.chat, 2, "An answer").await;
    // The push service no longer knows the phone: its subscription ends.
    assert_eq!(p.round(&activity, p.start).await, 0);
    assert_eq!(sent(&seen), 1);
    p.answer(&p.chat, 3, "While away").await;
    assert_eq!(p.round(&activity, p.start + 2 * MINUTE).await, 0);
    assert!(p.announced().is_empty(), "nobody to tell");
    p.subscribe().await;
    assert_eq!(p.round(&activity, p.start + 4 * MINUTE).await, 0);
    assert_eq!(p.round(&activity, p.start + 6 * MINUTE).await, 0);
    p.answer(&p.chat, 4, "Back").await;
    assert_eq!(p.round(&activity, p.start + 8 * MINUTE).await, 1);
    p.done();
}
