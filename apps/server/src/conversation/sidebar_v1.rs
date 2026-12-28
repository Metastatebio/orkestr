//! The saved thread registry of the older runtime: chat names, WhatsApp groups, parents and
//! old links. Nothing here admits work.
//! Retires: W4-07 (older-runtime registry view)

use crate::desktop_broker::Broker;
use orkestr_v2_contracts::{
    valid_v1_instance_ref, valid_v1_thread_id, valid_v1_thread_ref, SidebarAuthor, SidebarPreview,
    SIDEBAR_NAME_MAX, SIDEBAR_PREVIEW_MAX,
};
use serde_json::Value;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

/// V1 registry responses are large (every thread's runtime state).
const REGISTRY_CAP: usize = 8 * 1024 * 1024;
const FRESH: Duration = Duration::from_secs(15);
/// A stale registry is still better than none while V1 restarts.
const STALE: Duration = Duration::from_secs(120);
/// One V1 thread, reduced to what the sidebar shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct V1Thread {
    pub id: String,
    pub name: String,
    pub parent: Option<String>,
    pub kind: Option<String>,
    /// Bound to an enabled WhatsApp chat (an owner group thread).
    pub whatsapp: bool,
    /// The remote (V2 conversation) id a delegated thread runs in.
    pub delegated_to: Option<String>,
    pub retired: bool,
    /// V1 public reference (`thr_…`) of old deep links.
    pub public_ref: Option<String>,
    /// The instance reference of its canonical path (`/instance/ins_…/…`).
    pub instance_ref: Option<String>,
    /// Bound WhatsApp chat id and the label V1 draws its chat icon from.
    pub chat_id: Option<String>,
    pub icon_title: String,
}

impl V1Thread {
    /// The WhatsApp group name of an owner group thread: the chat's display
    /// name, else the thread name (never the raw chat id).
    pub(crate) fn whatsapp_group(&self) -> Option<String> {
        self.whatsapp.then(|| {
            if self.chat_id.as_deref() == Some(self.icon_title.as_str()) {
                self.name.clone()
            } else {
                self.icon_title.clone()
            }
        })
    }

    /// The V2 conversation this thread's runtime is delegated to, when the
    /// V1 binding names it directly (`remoteThreadId` = conversation id).
    pub(crate) fn delegated_conversation(&self) -> Option<uuid::Uuid> {
        self.delegated_to
            .as_deref()
            .and_then(|id| uuid::Uuid::parse_str(id).ok())
            .filter(|id| !id.is_nil())
    }
}

fn text(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}
fn flag(value: &Value, key: &str) -> bool {
    value.get(key).and_then(Value::as_bool).unwrap_or(false)
}
/// Free display text: control characters become spaces, then bounded.
pub(crate) fn display(value: &str, max: usize) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(max)
        .collect::<String>()
        .trim()
        .to_owned()
}

pub(crate) fn parse_thread(value: &Value) -> Option<V1Thread> {
    let id = text(value, "id").filter(|id| valid_v1_thread_id(id))?;
    let name = text(value, "name")
        .or_else(|| text(value, "title"))
        .map(|n| display(&n, SIDEBAR_NAME_MAX))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| id.clone());
    let binding = value.get("binding").filter(|b| b.is_object());
    let whatsapp = binding.is_some_and(|b| {
        b.get("connector").and_then(Value::as_str) == Some("whatsapp")
            && b.get("enabled").and_then(Value::as_bool) != Some(false)
            && !flag(b, "retired")
    });
    // Mirrors V1 `remoteWhatsAppRuntimeBinding()`: a remote thread id and a
    // runtime switch that is not off. Fails closed: any remote id counts
    // unless V1 says the runtime is explicitly disabled.
    let delegated_to = binding.and_then(|b| {
        let remote = [
            "remoteThreadId",
            "remoteRuntimeThreadId",
            "delegatedThreadId",
        ]
        .iter()
        .find_map(|k| text(b, k))?;
        (b.get("remoteRuntimeEnabled").and_then(Value::as_bool) != Some(false)
            && b.get("remoteRouterEnabled").and_then(Value::as_bool) != Some(false))
        .then_some(remote)
    });
    // V1 web UI: a chat-bound thread is labelled by its chat display name
    // (or chat id), any other thread by its own name.
    let chat_id = binding
        .and_then(|b| text(b, "chatId"))
        .filter(|c| c.len() <= 200 && !c.chars().any(char::is_control));
    let icon_title = match &chat_id {
        Some(chat) => binding
            .and_then(|b| text(b, "displayName"))
            .map(|n| display(&n, SIDEBAR_NAME_MAX))
            .unwrap_or_else(|| chat.clone()),
        None => name.clone(),
    };
    Some(V1Thread {
        chat_id,
        icon_title,
        parent: text(value, "parentThreadId").filter(|p| valid_v1_thread_id(p) && *p != id),
        kind: text(value, "threadKind"),
        whatsapp,
        delegated_to,
        retired: flag(value, "retired"),
        public_ref: text(value, "publicRef").filter(|r| valid_v1_thread_ref(r)),
        instance_ref: text(value, "canonicalPath").and_then(|path| {
            path.strip_prefix("/instance/")
                .and_then(|rest| rest.split('/').next())
                .filter(|r| valid_v1_instance_ref(r))
                .map(str::to_owned)
        }),
        id,
        name,
    })
}

pub(crate) fn parse_registry(value: &Value) -> Option<Vec<V1Thread>> {
    let threads = value.get("threads")?.as_array()?;
    Some(threads.iter().filter_map(parse_thread).collect())
}

/// One line of preview text: connector headers such as `[WhatsApp: …]` and
/// blank lines are skipped; whitespace is collapsed; bounded.
pub(crate) fn preview_text(value: &str) -> String {
    let line = value
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !(l.starts_with('[') && l.ends_with(']') && l.contains(':')))
        .unwrap_or("");
    let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = display(&collapsed, SIDEBAR_PREVIEW_MAX);
    if collapsed.chars().count() > SIDEBAR_PREVIEW_MAX {
        out = out
            .chars()
            .take(SIDEBAR_PREVIEW_MAX - 1)
            .collect::<String>()
            + "…";
    }
    out
}

/// The bare `NO_REPLY` control token: a message whose whole text, after
/// trimming space, tab, CR and LF, is exactly `NO_REPLY`. It means "send
/// nothing" and must never be shown as an assistant preview. Any other text
/// (other case, punctuation, or the word inside a sentence) is not a control
/// token. The store's SQL preview selection uses the same definition.
pub(crate) fn is_no_reply_token(value: &str) -> bool {
    value.trim_matches([' ', '\t', '\n', '\r']) == "NO_REPLY"
}

pub(crate) fn preview(author: SidebarAuthor, value: &str) -> Option<SidebarPreview> {
    if author == SidebarAuthor::Assistant && is_no_reply_token(value) {
        return None;
    }
    let text = preview_text(value);
    (!text.is_empty()).then_some(SidebarPreview { author, text })
}

#[derive(Default)]
struct CacheState {
    registry: Option<(Instant, Arc<Vec<V1Thread>>)>,
    /// A background registry read is running.
    refreshing: bool,
}

/// Process-wide cache. The registry is read from V1 at most once per
/// `FRESH` interval; after that the cached copy is served at once while one
/// background read replaces it, so no sidebar request waits for V1's
/// multi-megabyte registry unless no copy younger than `STALE` exists.
#[derive(Default, Clone)]
pub(crate) struct V1Cache {
    state: Arc<std::sync::Mutex<CacheState>>,
    /// Single flight: concurrent cold callers share one registry read.
    fetch: Arc<tokio::sync::Mutex<()>>,
}

async fn read_registry(broker: &Broker) -> Option<Arc<Vec<V1Thread>>> {
    match broker
        .read("/api/threads/summary?includeRetired=1", REGISTRY_CAP)
        .await
    {
        Ok((200, value)) => parse_registry(&value).map(Arc::new),
        _ => None,
    }
}

impl V1Cache {
    fn lock(&self) -> std::sync::MutexGuard<'_, CacheState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// A copy younger than `limit`, if any.
    fn cached(&self, limit: Duration) -> Option<Arc<Vec<V1Thread>>> {
        self.lock()
            .registry
            .as_ref()
            .filter(|(at, _)| at.elapsed() < limit)
            .map(|(_, threads)| threads.clone())
    }

    /// One registry read; keeps the previous copy when V1 does not answer.
    async fn refresh(&self, broker: &Broker) -> Option<Arc<Vec<V1Thread>>> {
        let fetched = read_registry(broker).await;
        let mut state = self.lock();
        state.refreshing = false;
        match fetched {
            Some(threads) => {
                state.registry = Some((Instant::now(), threads.clone()));
                Some(threads)
            }
            None => state
                .registry
                .as_ref()
                .filter(|(at, _)| at.elapsed() < STALE)
                .map(|(_, t)| t.clone()),
        }
    }

    pub(crate) async fn registry(&self, broker: &Arc<Broker>) -> Option<Arc<Vec<V1Thread>>> {
        {
            let mut state = self.lock();
            if let Some((at, threads)) = &state.registry {
                let age = at.elapsed();
                if age < FRESH {
                    return Some(threads.clone());
                }
                if age < STALE {
                    let threads = threads.clone();
                    if !state.refreshing {
                        state.refreshing = true;
                        let (cache, broker) = (self.clone(), broker.clone());
                        tokio::spawn(async move {
                            let _single = cache.fetch.lock().await;
                            cache.refresh(&broker).await;
                        });
                    }
                    return Some(threads);
                }
            }
        }
        // No usable copy: wait for one read, shared with concurrent callers.
        let _single = self.fetch.lock().await;
        if let Some(threads) = self.cached(FRESH) {
            return Some(threads);
        }
        self.refresh(broker).await
    }
}

#[cfg(test)]
mod no_reply_tests {
    use super::*;

    #[test]
    fn control_token_is_never_a_preview() {
        for t in ["NO_REPLY", "NO_REPLY\n", " NO_REPLY ", "\t NO_REPLY\r\n"] {
            assert!(preview(SidebarAuthor::Assistant, t).is_none(), "{t:?}");
        }
        for t in [
            "no_reply",
            "NO_REPLY.",
            "No_Reply!",
            "Say NO_REPLY when done",
        ] {
            assert_eq!(preview(SidebarAuthor::Assistant, t).unwrap().text, t);
        }
        // An owner (or participant) message with the same text is real input.
        for author in [SidebarAuthor::Owner, SidebarAuthor::Participant] {
            assert_eq!(preview(author, "NO_REPLY").unwrap().text, "NO_REPLY");
        }
    }
}
