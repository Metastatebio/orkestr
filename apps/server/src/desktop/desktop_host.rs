//! Client of the host's desk service: which desks exist, their web port and runtime state, and
//! the fixed start, stop and restart of one desk.

// The service listens on a Unix socket the host creates (`ORKESTR_DESKS_SOCKET`, else
// `/run/orkestr-desks/desks.sock`) and answers one JSON line per connection:
//   {"verb":"list"} -> {"ok":true,"desks":[{"slug","label","state","web_port"}]}; web_port is null
//     while no process of the desk itself listens there
//   {"verb":"start"|"stop"|"restart","slug":"…"} -> {"ok":true,"state":"…"}
//   any refusal -> {"ok":false,"error":"unknown_desk"|"not_allowed"|…}
// It decides nothing about who may use a desk: Core checks that before it asks.
use crate::*;
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub(crate) const SOCKET: &str = "/run/orkestr-desks/desks.sock";
const LIST_TIMEOUT: Duration = Duration::from_secs(8);
/// Below the route's 60 s allowance.
const ACTION_TIMEOUT: Duration = Duration::from_secs(50);
const ANSWER_MAX: u64 = 256 * 1024;
/// How old a list may be: for the owner's page, and for a desk's existence and port.
pub(crate) const FRESH: Duration = Duration::from_secs(3);
#[cfg(not(test))]
pub(crate) const RECENT: Duration = Duration::from_secs(10);
#[cfg(test)]
pub(crate) const RECENT: Duration = Duration::from_millis(100);
/// A failed read falls back to a list this recent, so a short hiccup closes no view.
const FALLBACK: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct Desk {
    pub(crate) slug: String,
    pub(crate) label: String,
    pub(crate) state: String,
    /// The desk's web port while the desk itself listens there; `None` otherwise.
    pub(crate) web_port: Option<u16>,
}

pub(crate) struct Sample {
    pub(crate) desks: Vec<Desk>,
    pub(crate) observed_at_ms: i64,
    observed: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verb {
    Start,
    Stop,
    Restart,
}

#[derive(Default, Deserialize)]
struct Answer {
    ok: bool,
    #[serde(default)]
    desks: Vec<Desk>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

pub(crate) struct DesktopHost {
    socket: PathBuf,
    /// Held while a list is read, so concurrent callers share one read.
    sample: tokio::sync::Mutex<Option<Arc<Sample>>>,
    /// Desks with a stop or an acquire under way ([`DesktopHost::settle`]).
    settling: std::sync::Mutex<HashMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>>,
}

pub(crate) fn not_found() -> Error {
    Error(
        StatusCode::NOT_FOUND,
        "desktop_not_found",
        "This desk does not exist on this host",
    )
}
pub(crate) fn unavailable() -> Error {
    Error(
        StatusCode::SERVICE_UNAVAILABLE,
        "desktop_inventory_unavailable",
        "The host's desk service did not answer",
    )
}

impl DesktopHost {
    pub(crate) fn new(socket: PathBuf) -> Self {
        Self {
            socket,
            sample: tokio::sync::Mutex::default(),
            settling: std::sync::Mutex::default(),
        }
    }

    /// Held from the check to the end of a stop, and while a lease is recorded: a desk that is
    /// being stopped gets no new holder, and the check before a stop sees every holder.
    pub(crate) async fn settle(&self, slug: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut all = self.settling.lock().unwrap_or_else(|e| e.into_inner());
            all.retain(|_, lock| lock.strong_count() > 0);
            match all.get(slug).and_then(std::sync::Weak::upgrade) {
                Some(lock) => lock,
                None => {
                    let lock = Arc::<tokio::sync::Mutex<()>>::default();
                    all.insert(slug.to_owned(), Arc::downgrade(&lock));
                    lock
                }
            }
        };
        lock.lock_owned().await
    }

    /// The host's desks, at most `max_age` old.
    pub(crate) async fn desks(&self, max_age: Duration) -> Result<Arc<Sample>, Error> {
        let mut held = self.sample.lock().await;
        if let Some(sample) = held.as_ref().filter(|s| s.observed.elapsed() < max_age) {
            return Ok(sample.clone());
        }
        let observed = Instant::now();
        match self.ask(json!({"verb": "list"}), LIST_TIMEOUT).await {
            Some(answer) if answer.ok && valid(&answer.desks) => {
                let sample = Arc::new(Sample {
                    desks: answer.desks,
                    observed_at_ms: SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_or(0, |d| d.as_millis() as i64),
                    observed,
                });
                *held = Some(sample.clone());
                Ok(sample)
            }
            _ => held
                .as_ref()
                .filter(|s| s.observed.elapsed() < FALLBACK)
                .cloned()
                .ok_or_else(unavailable),
        }
    }

    /// One desk of the list; a desk the host does not have is `desktop_not_found`.
    pub(crate) async fn desk(&self, slug: &str, max_age: Duration) -> Result<Desk, Error> {
        let sample = self.desks(max_age).await?;
        let desk = sample.desks.iter().find(|desk| desk.slug == slug);
        desk.cloned().ok_or_else(not_found)
    }

    /// Runs one fixed action and returns the state after it. The next list is read again.
    pub(crate) async fn act(&self, slug: &str, verb: Verb) -> Result<String, Error> {
        let name = match verb {
            Verb::Start => "start",
            Verb::Stop => "stop",
            Verb::Restart => "restart",
        };
        let answer = self
            .ask(json!({"verb": name, "slug": slug}), ACTION_TIMEOUT)
            .await;
        *self.sample.lock().await = None;
        let answer = answer.ok_or(Error(
            StatusCode::SERVICE_UNAVAILABLE,
            "desktop_action_unknown",
            "The outcome is unknown; refresh before taking another action",
        ))?;
        if answer.ok {
            return Ok(answer.state.unwrap_or_else(|| "unknown".into()));
        }
        Err(match answer.error.as_deref() {
            Some("unknown_desk") => not_found(),
            Some("not_allowed") => Error(
                StatusCode::FORBIDDEN,
                "desktop_action_denied",
                "The host does not allow this on this desk; nothing was changed",
            ),
            _ => Error(
                StatusCode::SERVICE_UNAVAILABLE,
                "desktop_action_failed",
                "The host did not complete this action; refresh before trying again",
            ),
        })
    }

    async fn ask(&self, request: serde_json::Value, deadline: Duration) -> Option<Answer> {
        let started = Instant::now();
        let exchange = async {
            let mut socket = tokio::net::UnixStream::connect(&self.socket).await.ok()?;
            let line = format!("{request}\n");
            socket.write_all(line.as_bytes()).await.ok()?;
            let mut raw = Vec::new();
            socket
                .take(ANSWER_MAX + 1)
                .read_to_end(&mut raw)
                .await
                .ok()?;
            (raw.len() as u64 <= ANSWER_MAX)
                .then(|| serde_json::from_slice::<Answer>(&raw).ok())
                .flatten()
        };
        let answer = tokio::time::timeout(deadline, exchange)
            .await
            .ok()
            .flatten();
        crate::observability::upstream(
            "desks",
            request["verb"].as_str().unwrap_or_default().to_owned(),
            if answer.is_some() { 200 } else { 0 },
            started,
        );
        answer
    }
}

/// Each slug once, each port unprivileged.
fn valid(desks: &[Desk]) -> bool {
    let mut seen = std::collections::HashSet::new();
    desks.len() <= 1000
        && desks.iter().all(|desk| {
            desktop_slug_valid(&desk.slug)
                && seen.insert(desk.slug.as_str())
                && desk.web_port.is_none_or(|port| port >= 1024)
                && [&desk.label, &desk.state].iter().all(|text| {
                    (1..=256).contains(&text.len()) && !text.chars().any(char::is_control)
                })
        })
}

#[cfg(test)]
#[path = "desktop_host_tests.rs"]
pub(crate) mod tests;
