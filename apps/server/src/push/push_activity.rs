//! Notifications for finished answers, posts written into a chat (coordinator
//! messages and operator alerts) and firing alerts, beside the "needs you"
//! notifier for approvals. Runs only with `ORKESTR_PUSH=on`, and does
//! nothing while no device is subscribed.
//!
//! A push carries no data: the service worker asks this server, as the
//! signed-in owner, what it is about (`GET /api/v2/push/needs-you`).
//!
//! What keeps it quiet:
//! - The first round after a device subscribes only records where every chat
//!   and alert stands. Nothing older is ever announced.
//! - A chat is announced once per finished answer, never for silent results,
//!   first replies whose full answer is still coming, hidden or muted chats,
//!   or an answer the owner already read. An answer waits `SETTLE_MS` so an
//!   open chat can mark it read first.
//! - An alert is announced when it starts firing or becomes critical, not
//!   when it repeats, and one that flaps at most every `ALERT_REPEAT_MS`.
//! - Everything waiting is sent as one push, at most one per `QUIET_MS`.
//! - Failed sends are retried with a growing delay, `MAX_ATTEMPTS` times.
//!   Anything older than `MAX_AGE_MS` is dropped; it stays visible in the app.
//!
//! The state is `<home>/push-activity.json`. It is written before each send,
//! so a restart may lose an announcement but never repeats a delivered one.
use crate::{
    push_http::Push,
    push_notify::{classify, now_ms, replace_file, Unsent, INTERVAL},
    push_send::Sender,
};
use orkestr_v2_contracts::{ConversationId, OwnerId};
use orkestr_v2_store_sqlite::{push_activity::NewAnswer, Store};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

/// The state under the server home.
pub const STATE_FILE: &str = "push-activity.json";
/// How long an answer waits for an open chat to mark it read.
pub const SETTLE_MS: i64 = 8_000;
/// Minimum time between pushes to an owner.
pub const QUIET_MS: i64 = 60_000;
/// Older news is not announced any more.
pub const MAX_AGE_MS: i64 = 60 * 60_000;
/// How often the same alert may be announced when it flaps.
pub const ALERT_REPEAT_MS: i64 = 30 * 60_000;
/// Delay after the 1st, 2nd, ... failed send.
pub const BACKOFF_MS: [i64; 4] = [60_000, 120_000, 300_000, 600_000];
/// Sends tried for the same news.
pub const MAX_ATTEMPTS: usize = 5;
/// Announcements kept for the service worker and the app.
pub const KEEP: usize = 20;

/// What a notification is about. No names or text: they are read when asked.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Subject {
    Answer {
        conversation: ConversationId,
        sequence: i64,
    },
    /// A message written into the chat from outside a run.
    Post {
        conversation: ConversationId,
        posted_ms: i64,
        /// It is an operator alert.
        operator: bool,
    },
    Alert {
        id: String,
    },
}

impl Subject {
    fn chat(&self) -> Option<&ConversationId> {
        match self {
            Self::Answer { conversation, .. } | Self::Post { conversation, .. } => {
                Some(conversation)
            }
            Self::Alert { .. } => None,
        }
    }

    /// Two pieces of news about the same chat or alert replace each other.
    fn same_target(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Alert { id }, Self::Alert { id: other }) => id == other,
            _ => self.chat().is_some() && self.chat() == other.chat(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Notice {
    #[serde(flatten)]
    pub subject: Subject,
    /// When it happened.
    pub at_ms: i64,
    /// The push that announced it; news of one push share this time.
    #[serde(default)]
    pub pushed_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct AlertMark {
    firing: bool,
    critical: bool,
    announced_ms: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct OwnerState {
    /// The last event sequence looked at, per chat.
    seen: BTreeMap<String, i64>,
    /// When the last post looked at was written, per chat.
    posts: BTreeMap<String, i64>,
    alerts: BTreeMap<String, AlertMark>,
    /// News not accepted by a push service yet.
    waiting: Vec<Notice>,
    /// The latest announcements, oldest first.
    announced: Vec<Notice>,
    attempts: usize,
    /// No send before this time.
    next_ms: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct State {
    owners: BTreeMap<String, OwnerState>,
}

fn load(home: &Path) -> Result<State, &'static str> {
    match fs::read(home.join(STATE_FILE)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| "push activity: state is invalid"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
        Err(_) => Err("push activity: state cannot be read"),
    }
}

/// The owner's announcements that still stand, newest first: muted chats are
/// left out here, read chats and resolved alerts by the caller.
pub(crate) fn announced(push: &Push, owner: &OwnerId) -> Result<Vec<Notice>, &'static str> {
    let muted = push.muted()?;
    let mut notices = load(push.home())?
        .owners
        .remove(&owner.to_string())
        .map(|state| state.announced)
        .unwrap_or_default();
    notices.retain(|notice| !silenced(&muted, &notice.subject));
    notices.reverse();
    Ok(notices)
}

fn silenced(muted: &HashSet<ConversationId>, subject: &Subject) -> bool {
    subject.chat().is_some_and(|chat| muted.contains(chat))
}

fn enqueue(waiting: &mut Vec<Notice>, notice: Notice) {
    waiting.retain(|other| !other.subject.same_target(&notice.subject));
    waiting.push(notice);
}

pub struct Activity {
    sender: Sender,
    home: PathBuf,
    /// The state in memory (read from the file once), and whether the file
    /// still lacks something that must survive a restart.
    memory: tokio::sync::Mutex<Option<(State, bool)>>,
}

const UNAVAILABLE: &str = "push activity: store unavailable";

impl Activity {
    pub fn new(sender: Sender, home: &Path) -> Self {
        Self {
            sender,
            home: home.to_owned(),
            memory: tokio::sync::Mutex::new(None),
        }
    }

    /// One round at `now` (milliseconds). Returns how many pieces of news a
    /// push service accepted.
    pub async fn round(&self, push: &Push, store: &Store, now: i64) -> Result<usize, &'static str> {
        let mut memory = self.memory.lock().await;
        if memory.is_none() {
            *memory = Some((load(&self.home)?, false));
        }
        let Some((state, unsaved)) = memory.as_mut() else {
            return Ok(0);
        };
        let owners = store.push_owners().await.map_err(|_| UNAVAILABLE)?;
        // Without a subscribed device there is nobody to tell; a later
        // subscription starts from what is true then.
        let known = state.owners.len();
        state
            .owners
            .retain(|id, _| owners.iter().any(|owner| owner.to_string() == *id));
        *unsaved |= state.owners.len() != known;
        let mut accepted = 0;
        for owner in &owners {
            let id = owner.to_string();
            let muted = push.muted()?;
            let Some(mine) = state.owners.get_mut(&id) else {
                state.owners.insert(id, baseline(store, owner, now).await?);
                *unsaved = true;
                continue;
            };
            *unsaved |= collect(mine, store, owner, &muted, now).await?;
            *unsaved |= prune(mine, store, owner, &muted, now).await?;
            if mine.waiting.is_empty() || now < mine.next_ms {
                continue;
            }
            // Recorded before sending: the service worker asks what the push
            // is about as soon as it arrives, and a crash never repeats it
            // without a delay.
            for notice in mine.waiting.iter_mut() {
                notice.pushed_ms = now;
            }
            for notice in mine.waiting.clone() {
                enqueue(&mut mine.announced, notice);
            }
            let surplus = mine.announced.len().saturating_sub(KEEP);
            mine.announced.drain(..surplus);
            mine.next_ms = now + BACKOFF_MS[mine.attempts.min(BACKOFF_MS.len() - 1)].max(QUIET_MS);
            mine.attempts += 1;
            let last = mine.attempts >= MAX_ATTEMPTS;
            *unsaved = true;
            self.save(state)?;
            *unsaved = false;
            let results = self
                .sender
                .deliver_all(push, store, owner, (now / 1000).max(0) as u64)
                .await
                .map_err(|_| UNAVAILABLE)?;
            let outcome = classify(&results);
            let Some(mine) = state.owners.get_mut(&owner.to_string()) else {
                continue;
            };
            if outcome.is_ok() {
                accepted += mine.waiting.len();
            }
            if outcome.is_ok() || outcome == Err(Unsent::NoTarget) || last {
                mine.waiting.clear();
                mine.attempts = 0;
                mine.next_ms = now + QUIET_MS;
                *unsaved = true;
            }
        }
        if *unsaved {
            self.save(state)?;
            *unsaved = false;
        }
        Ok(accepted)
    }

    /// Run until the process ends. Errors are reported with a fixed text and
    /// retried on the next round.
    pub async fn run(self, push: Arc<Push>, store: Store) {
        loop {
            if let Err(reason) = self.round(&push, &store, now_ms()).await {
                eprintln!("{reason}");
            }
            tokio::time::sleep(INTERVAL).await;
        }
    }

    fn save(&self, state: &State) -> Result<(), &'static str> {
        serde_json::to_vec(state)
            .ok()
            .and_then(|bytes| replace_file(&self.home, STATE_FILE, &bytes).ok())
            .ok_or("push activity: state cannot be saved")
    }
}

/// Where everything stands when an owner's first device subscribes.
async fn baseline(store: &Store, owner: &OwnerId, now: i64) -> Result<OwnerState, &'static str> {
    let chats = store
        .push_chat_positions(owner)
        .await
        .map_err(|_| UNAVAILABLE)?;
    let alerts = store.push_alerts(owner).await.map_err(|_| UNAVAILABLE)?;
    Ok(OwnerState {
        seen: chats
            .iter()
            .map(|chat| (chat.conversation.to_string(), chat.sequence))
            .collect(),
        posts: chats
            .iter()
            .map(|chat| (chat.conversation.to_string(), chat.posted_ms))
            .collect(),
        alerts: alerts
            .into_iter()
            .map(|alert| {
                let mark = AlertMark {
                    firing: true,
                    critical: alert.critical,
                    announced_ms: now,
                };
                (alert.id, mark)
            })
            .collect(),
        ..OwnerState::default()
    })
}

/// Queue new finished answers, posts and alerts. Returns whether anything that
/// must survive a restart changed: a chat merely looked at is not saved, it
/// is looked at again.
async fn collect(
    mine: &mut OwnerState,
    store: &Store,
    owner: &OwnerId,
    muted: &HashSet<ConversationId>,
    now: i64,
) -> Result<bool, &'static str> {
    let mut changed = false;
    let chats = store
        .push_chat_positions(owner)
        .await
        .map_err(|_| UNAVAILABLE)?;
    for chat in &chats {
        let key = chat.conversation.to_string();
        let after = mine.posts.get(&key).copied().unwrap_or(0);
        if chat.posted_ms <= after {
            continue;
        }
        let operator = store
            .push_operator_posted(owner, &chat.conversation, after)
            .await
            .map_err(|_| UNAVAILABLE)?;
        mine.posts.insert(key, chat.posted_ms);
        changed = true;
        let subject = Subject::Post {
            conversation: chat.conversation.clone(),
            posted_ms: chat.posted_ms,
            operator,
        };
        if now - chat.posted_ms <= MAX_AGE_MS && !silenced(muted, &subject) {
            let notice = Notice {
                subject,
                at_ms: chat.posted_ms,
                pushed_ms: 0,
            };
            enqueue(&mut mine.waiting, notice);
        }
    }
    for chat in chats {
        let (conversation, current) = (chat.conversation, chat.sequence);
        let key = conversation.to_string();
        // A chat created after the baseline starts at its beginning.
        let after = mine.seen.get(&key).copied().unwrap_or(0);
        if current <= after {
            continue;
        }
        let answer = store
            .push_new_answer(owner, &conversation, after)
            .await
            .map_err(|_| UNAVAILABLE)?;
        let (sequence, at_ms) = match answer {
            NewAnswer::Unfinished => continue,
            NewAnswer::None => {
                mine.seen.insert(key, current);
                continue;
            }
            NewAnswer::Finished {
                accepted_ms,
                sequence,
            } if now - accepted_ms >= SETTLE_MS => (sequence, accepted_ms),
            NewAnswer::Finished { .. } => continue,
        };
        mine.seen.insert(key, sequence);
        changed = true;
        let subject = Subject::Answer {
            conversation,
            sequence,
        };
        if now - at_ms <= MAX_AGE_MS && !silenced(muted, &subject) {
            let notice = Notice {
                subject,
                at_ms,
                pushed_ms: 0,
            };
            enqueue(&mut mine.waiting, notice);
        }
    }
    let firing = store.push_alerts(owner).await.map_err(|_| UNAVAILABLE)?;
    let ids: HashSet<&str> = firing.iter().map(|alert| alert.id.as_str()).collect();
    let marks = mine.alerts.clone();
    mine.alerts.retain(|id, mark| {
        mark.firing = mark.firing && ids.contains(id.as_str());
        mark.firing || now - mark.announced_ms < ALERT_REPEAT_MS
    });
    for alert in firing {
        let news = match mine.alerts.get(&alert.id) {
            None => true,
            Some(mark) if alert.critical && !mark.critical => true,
            // Firing again after it was resolved: once the repeat time is over
            // its mark is gone and it counts as new.
            Some(_) => false,
        };
        if news {
            let mark = AlertMark {
                firing: true,
                critical: alert.critical,
                announced_ms: now,
            };
            mine.alerts.insert(alert.id.clone(), mark);
            let notice = Notice {
                subject: Subject::Alert { id: alert.id },
                at_ms: now,
                pushed_ms: 0,
            };
            enqueue(&mut mine.waiting, notice);
        }
    }
    Ok(changed || mine.alerts != marks)
}

/// Drop waiting news that is old, read, muted or resolved meanwhile.
async fn prune(
    mine: &mut OwnerState,
    store: &Store,
    owner: &OwnerId,
    muted: &HashSet<ConversationId>,
    now: i64,
) -> Result<bool, &'static str> {
    let before = mine.waiting.len();
    let mut kept = Vec::with_capacity(before);
    for notice in std::mem::take(&mut mine.waiting) {
        let stands = now - notice.at_ms <= MAX_AGE_MS
            && !silenced(muted, &notice.subject)
            && match &notice.subject {
                Subject::Answer {
                    conversation,
                    sequence,
                } => store
                    .push_unread_name(owner, conversation, *sequence)
                    .await
                    .map_err(|_| UNAVAILABLE)?
                    .is_some(),
                // Read marks do not cover posts; only a hidden chat is left out.
                Subject::Post { conversation, .. } => store
                    .push_unread_name(owner, conversation, i64::MAX)
                    .await
                    .map_err(|_| UNAVAILABLE)?
                    .is_some(),
                Subject::Alert { id } => mine.alerts.get(id).is_some_and(|mark| mark.firing),
            };
        if stands {
            kept.push(notice);
        } else if let Subject::Alert { id } = &notice.subject {
            // Resolved before it was announced: firing again is news.
            mine.alerts.remove(id);
        }
    }
    mine.waiting = kept;
    if mine.waiting.is_empty() {
        mine.attempts = 0;
    }
    Ok(mine.waiting.len() != before)
}

#[cfg(test)]
#[path = "push_activity_tests.rs"]
mod tests;
