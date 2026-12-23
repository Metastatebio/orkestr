//! Notifications for operator alerts: posts the operator tooling writes into
//! a chat, and firing alerts that need attention. They run beside the "needs
//! you" notifier for approvals, only with `ORKESTR_PUSH=on`.
//!
//! A push carries no data and the phone shows a fixed text. After a tap the
//! signed-in app asks the needs-you route what to open.
//!
//! - Work-driven: a round runs when a commit touches the alert tables or a
//!   retry is due. Idle, nothing is read, written or timed. Without a
//!   subscribed device a round ends after one small read.
//! - The start point is the start of this process, or the first subscription
//!   if that is later. What is firing or was posted before is never news, so
//!   turning push on again announces no backlog. Only alerts already waiting
//!   for a retry survive a restart, and nothing older than `MAX_AGE_MS` is sent.
//! - An alert is announced when it starts firing or becomes critical, not
//!   when it repeats; one that flaps at most every `ALERT_REPEAT_MS`.
//! - Everything waiting is one push, at most one per `QUIET_MS`, tried at most
//!   `MAX_ATTEMPTS` times.
//!
//! The state is `<home>/push-alerts.json`, written before each send and never
//! on a runtime worker thread.
use crate::{
    push_http::Push,
    push_notify::{classify, now_ms, replace_file, wait_for_work, Unsent},
    push_send::Sender,
};
use orkestr_v2_contracts::{ConversationId, OwnerId};
use orkestr_v2_store_sqlite::Store;
use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

/// The state under the server home.
pub const STATE_FILE: &str = "push-alerts.json";
/// Minimum time between pushes to an owner.
pub const QUIET_MS: i64 = 60_000;
/// Older news is not announced, and an announced post is listed this long.
pub const MAX_AGE_MS: i64 = 60 * 60_000;
/// How often the same alert may be announced when it flaps.
pub const ALERT_REPEAT_MS: i64 = 30 * 60_000;
/// Delay after the 1st, 2nd, ... failed send.
pub const BACKOFF_MS: [i64; 4] = [60_000, 120_000, 300_000, 600_000];
/// Sends tried for the same news.
pub const MAX_ATTEMPTS: usize = 5;
/// Announcements kept for the app.
pub const KEEP: usize = 20;
/// Posts read at once.
const PAGE: i64 = 200;
/// Wait after a failed round.
const ERROR_WAIT_MS: i64 = 30_000;

/// What a notification is about. No titles or text.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Subject {
    Post { conversation: ConversationId },
    Alert { id: String },
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Notice {
    #[serde(flatten)]
    pub subject: Subject,
    /// When it was posted or started firing.
    pub at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct AlertMark {
    firing: bool,
    critical: bool,
    announced_ms: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct OwnerState {
    alerts: BTreeMap<String, AlertMark>,
    /// News not accepted by a push service yet.
    waiting: Vec<Notice>,
    /// The latest announcements, oldest first.
    announced: Vec<Notice>,
    attempts: usize,
    /// No send before this time.
    next_ms: i64,
}

type State = BTreeMap<String, OwnerState>;

/// The state in memory. The file has all of it except places in the database,
/// which are only valid while this process runs.
#[derive(Default)]
struct Memory {
    owners: State,
    saved: State,
    /// Posts up to here were looked at; none while nobody is subscribed.
    post_row: Option<i64>,
    /// Owners whose start point was taken in this process.
    started: HashSet<String>,
}

fn enqueue(list: &mut Vec<Notice>, notice: Notice) {
    list.retain(|other| other.subject != notice.subject);
    list.push(notice);
}

pub struct AlertNotifier {
    sender: Sender,
    home: PathBuf,
    memory: tokio::sync::Mutex<Option<Memory>>,
}

const UNAVAILABLE: &str = "push alerts: store unavailable";

impl AlertNotifier {
    pub fn new(sender: Sender, home: &Path) -> Self {
        Self {
            sender,
            home: home.to_owned(),
            memory: tokio::sync::Mutex::new(None),
        }
    }

    /// One round at `now` (milliseconds). Returns when the next one is due
    /// without any new alert; `None`: never.
    pub async fn round(
        &self,
        push: &Push,
        store: &Store,
        now: i64,
    ) -> Result<Option<i64>, &'static str> {
        let mut slot = self.memory.lock().await;
        if slot.is_none() {
            let owners = self.load().await?;
            *slot = Some(Memory {
                saved: owners.clone(),
                owners,
                ..Memory::default()
            });
        }
        let Some(memory) = slot.as_mut() else {
            return Ok(None);
        };
        let owners = store.push_owners().await.map_err(|_| UNAVAILABLE)?;
        memory
            .owners
            .retain(|id, _| owners.iter().any(|owner| owner.to_string() == *id));
        memory
            .started
            .retain(|id| owners.iter().any(|owner| owner.to_string() == *id));
        if owners.is_empty() {
            memory.post_row = None;
            self.save(memory).await?;
            publish(push, memory);
            return Ok(None);
        }
        let more = collect_posts(memory, store, now).await?;
        for owner in &owners {
            collect_alerts(memory, store, owner, now).await?;
            self.save(memory).await?;
            self.send(memory, push, store, owner, now).await?;
        }
        self.save(memory).await?;
        publish(push, memory);
        let retry = memory
            .owners
            .values()
            .filter(|mine| !mine.waiting.is_empty())
            .map(|mine| mine.next_ms)
            .chain(memory.owners.values().flat_map(|mine| {
                // A flapping alert that fires again is news after its pause.
                mine.alerts
                    .values()
                    .filter(|mark| !mark.firing)
                    .map(|mark| mark.announced_ms + ALERT_REPEAT_MS)
            }))
            .min();
        Ok(if more { Some(now) } else { retry })
    }

    /// Send what waits for `owner`, when it is due.
    async fn send(
        &self,
        memory: &mut Memory,
        push: &Push,
        store: &Store,
        owner: &OwnerId,
        now: i64,
    ) -> Result<(), &'static str> {
        let id = owner.to_string();
        let Some(mine) = memory.owners.get_mut(&id) else {
            return Ok(());
        };
        let alerts = &mut mine.alerts;
        mine.waiting.retain(|notice| {
            let stands = match &notice.subject {
                Subject::Alert { id } => alerts.get(id).is_some_and(|mark| mark.firing),
                Subject::Post { .. } => true,
            };
            if let (false, Subject::Alert { id }) = (stands, &notice.subject) {
                // Resolved before it was announced: firing again is news.
                alerts.remove(id);
            }
            stands && now - notice.at_ms <= MAX_AGE_MS
        });
        if mine.waiting.is_empty() {
            mine.attempts = 0;
            return Ok(());
        }
        if now < mine.next_ms {
            return Ok(());
        }
        // Recorded before sending: a crash never repeats a push at once, and
        // the app can ask what it was about as soon as it arrives.
        for notice in mine.waiting.clone() {
            enqueue(&mut mine.announced, notice);
        }
        let surplus = mine.announced.len().saturating_sub(KEEP);
        mine.announced.drain(..surplus);
        mine.next_ms = now + BACKOFF_MS[mine.attempts.min(BACKOFF_MS.len() - 1)].max(QUIET_MS);
        mine.attempts += 1;
        self.save(memory).await?;
        publish(push, memory);
        let sent = self
            .sender
            .deliver_all(push, store, owner, (now / 1000).max(0) as u64)
            .await;
        let Some(mine) = memory.owners.get_mut(&id) else {
            return Ok(());
        };
        // A store error counts as a failed attempt: the cap applies to it too.
        let outcome = sent.map_or(Err(Unsent::Unavailable), |results| classify(&results));
        if outcome.is_ok() || outcome == Err(Unsent::NoTarget) || mine.attempts >= MAX_ATTEMPTS {
            mine.waiting.clear();
            mine.attempts = 0;
            mine.next_ms = now + QUIET_MS;
        }
        Ok(())
    }

    async fn load(&self) -> Result<State, &'static str> {
        let path = self.home.join(STATE_FILE);
        match tokio::task::spawn_blocking(move || std::fs::read(path)).await {
            Ok(Ok(bytes)) => {
                serde_json::from_slice(&bytes).map_err(|_| "push alerts: state is invalid")
            }
            Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
            _ => Err("push alerts: state cannot be read"),
        }
    }

    /// Write the state if it changed, on a blocking thread.
    async fn save(&self, memory: &mut Memory) -> Result<(), &'static str> {
        if memory.owners == memory.saved {
            return Ok(());
        }
        let failed = "push alerts: state cannot be saved";
        let bytes = serde_json::to_vec(&memory.owners).map_err(|_| failed)?;
        let home = self.home.clone();
        tokio::task::spawn_blocking(move || replace_file(&home, STATE_FILE, &bytes))
            .await
            .map_err(|_| failed)?
            .map_err(|_| failed)?;
        memory.saved = memory.owners.clone();
        Ok(())
    }

    /// Run until the process ends.
    pub async fn run(self, push: Arc<Push>, store: Store) {
        let mut work = store.changes().subscribe_push();
        loop {
            work.borrow_and_update();
            let next = match self.round(&push, &store, now_ms()).await {
                Ok(next) => next,
                Err(reason) => {
                    eprintln!("{reason}");
                    Some(now_ms() + ERROR_WAIT_MS)
                }
            };
            wait_for_work(&mut work, next).await;
        }
    }
}

/// Let the app read the announcements without touching the file.
fn publish(push: &Push, memory: &Memory) {
    push.publish(
        memory
            .owners
            .iter()
            .map(|(id, mine)| (id.clone(), mine.announced.clone()))
            .collect(),
    );
}

/// Queue the operator's posts stored since the last round. True when there
/// are more than one page.
async fn collect_posts(memory: &mut Memory, store: &Store, now: i64) -> Result<bool, &'static str> {
    let Some(after) = memory.post_row else {
        memory.post_row = Some(store.last_post_row().await.map_err(|_| UNAVAILABLE)?);
        return Ok(false);
    };
    let posts = store
        .posts_after_row(after, PAGE)
        .await
        .map_err(|_| UNAVAILABLE)?;
    let full = posts.len() as i64 >= PAGE;
    for post in posts {
        memory.post_row = Some(post.row);
        if !post.operator || now - post.created_ms > MAX_AGE_MS {
            continue;
        }
        // An owner who is not started yet has not subscribed long enough ago.
        if let Some(mine) = memory
            .owners
            .get_mut(&post.owner_id)
            .filter(|_| memory.started.contains(&post.owner_id))
        {
            let notice = Notice {
                subject: Subject::Post {
                    conversation: post.conversation,
                },
                at_ms: post.created_ms,
            };
            enqueue(&mut mine.waiting, notice);
        }
    }
    Ok(full)
}

/// Queue alerts that started firing or became critical.
async fn collect_alerts(
    memory: &mut Memory,
    store: &Store,
    owner: &OwnerId,
    now: i64,
) -> Result<(), &'static str> {
    let firing = store
        .attention_alerts(owner)
        .await
        .map_err(|_| UNAVAILABLE)?;
    let id = owner.to_string();
    let first = memory.started.insert(id.clone());
    let mine = memory.owners.entry(id).or_default();
    let ids: HashSet<&str> = firing.iter().map(|alert| alert.id.as_str()).collect();
    mine.alerts.retain(|id, mark| {
        mark.firing = mark.firing && ids.contains(id.as_str());
        mark.firing || now - mark.announced_ms < ALERT_REPEAT_MS
    });
    for alert in firing {
        let known = mine.alerts.get(&alert.id);
        let news = known.is_none_or(|mark| alert.critical && !mark.critical);
        if !news && !(first && known.is_some_and(|mark| !mark.firing)) {
            continue;
        }
        let mark = AlertMark {
            firing: true,
            critical: alert.critical,
            announced_ms: now,
        };
        mine.alerts.insert(alert.id.clone(), mark);
        if !first {
            let notice = Notice {
                subject: Subject::Alert { id: alert.id },
                at_ms: now,
            };
            enqueue(&mut mine.waiting, notice);
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "push_alerts_tests.rs"]
mod tests;
