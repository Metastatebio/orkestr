//! Reads the closed quota projection files the provider broker writes
//! (`codex_quota.py`, `claude_quota.py`). Every file that is missing, foreign,
//! malformed or not in the expected custody counts as "no reading".
use super::{ObservationSource, Provider, WindowStatus};
use serde::Deserialize;
use std::{
    io::Read as _,
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

const MAX_BYTES: u64 = 8192;
/// A reading older than this is stale.
pub(super) const STALE_AFTER_MS: i64 = 6 * 3600 * 1000;
/// Tolerated clock difference of an observation "from the future".
const SKEW_MS: i64 = 60_000;
/// Longest wait for one file. Callers include the serial WhatsApp producer.
const READ_WAIT: Duration = Duration::from_millis(250);

/// One provider's file and the identities it must carry.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct File {
    pub(super) path: PathBuf,
    pub(super) account_ref: uuid::Uuid,
    /// Held by the one running read, also after its caller stopped waiting.
    #[serde(skip)]
    running: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reading {
    format: String,
    provider: String,
    owner_id: uuid::Uuid,
    account_ref: uuid::Uuid,
    windows: Windows,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Windows {
    five_hour: Option<Window>,
    seven_day: Option<Window>,
}
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Window {
    used_percent: Option<f64>,
    resets_at: Option<f64>,
    status: Option<WindowStatus>,
    observed_at: i64,
}
impl Window {
    fn valid(&self, now: i64) -> bool {
        self.used_percent
            .is_none_or(|used| (0.0..=100.0).contains(&used))
            && self.resets_at.is_none_or(|at| at > 0.0)
            && self.observed_at > 0
            && self.observed_at <= now + SKEW_MS
    }
    fn resets_at_ms(&self) -> Option<i64> {
        self.resets_at
            .map(|at| if at < 1e12 { at * 1000.0 } else { at } as i64)
    }
    /// A window that has reset since, or that reports nothing, says nothing
    /// about current use.
    fn describes_now(&self, now: i64) -> bool {
        self.resets_at_ms().is_none_or(|at| at > now)
            && (self.used_percent.is_some() || self.resets_at.is_some() || self.status.is_some())
    }
    fn remaining(&self) -> Option<f64> {
        self.used_percent.map(|used| (100.0 - used).round())
    }
}

fn load(file: &File, uid: u32) -> Option<Reading> {
    let source = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(&file.path)
        .ok()?;
    let meta = source.metadata().ok()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.uid() != uid || meta.mode() & 0o027 != 0 {
        return None;
    }
    let mut raw = Vec::new();
    source.take(MAX_BYTES + 1).read_to_end(&mut raw).ok()?;
    if raw.len() as u64 > MAX_BYTES {
        return None;
    }
    serde_json::from_slice(&raw).ok()
}

/// Reads the file on its own thread and waits a short time for the answer. A
/// read that hangs keeps its place, so no second one starts for this file.
pub(super) async fn read(
    file: &File,
    name: &'static str,
    owner: uuid::Uuid,
    uid: u32,
    now: i64,
) -> Provider {
    let task = file.clone();
    bounded(file, move || read_now(&task, name, owner, uid, now)).await
}

async fn bounded(file: &File, job: impl FnOnce() -> Provider + Send + 'static) -> Provider {
    let answer = async {
        let running = file.running.clone().lock_owned().await;
        let (send, answer) = tokio::sync::oneshot::channel();
        // Not a runtime thread: a hung one would hold up the server's stop.
        std::thread::Builder::new()
            .name("provider-quota".into())
            .spawn(move || {
                let provider = job();
                drop(running);
                let _ = send.send(provider);
            })
            .ok()?;
        answer.await.ok()
    };
    let answer = tokio::time::timeout(READ_WAIT, answer).await;
    answer.ok().flatten().unwrap_or_default()
}

fn read_now(file: &File, name: &str, owner: uuid::Uuid, uid: u32, now: i64) -> Provider {
    load(file, uid)
        .filter(|reading| {
            reading.format == "orkestr-provider-quota-v1"
                && reading.provider == name
                && reading.owner_id == owner
                && reading.account_ref == file.account_ref
        })
        .map(|reading| project(&reading.windows, now))
        .unwrap_or_default()
}

fn project(windows: &Windows, now: i64) -> Provider {
    let all = [&windows.five_hour, &windows.seven_day];
    if all
        .iter()
        .any(|w| w.as_ref().is_some_and(|w| !w.valid(now)))
    {
        return Provider::default();
    }
    let [five_hour, weekly] = all.map(|w| w.clone().filter(|w| w.describes_now(now)));
    // The older of both observations: one fresh window never hides an old one.
    let Some(observed) = five_hour.iter().chain(&weekly).map(|w| w.observed_at).min() else {
        return Provider::default();
    };
    let limited = five_hour
        .iter()
        .chain(&weekly)
        .any(|w| matches!(w.status, Some(WindowStatus::Rejected)));
    let resets = |w: &Option<Window>| w.as_ref().and_then(Window::resets_at_ms).and_then(iso);
    Provider {
        five_hour_remaining_pct: five_hour.as_ref().and_then(Window::remaining),
        weekly_remaining_pct: weekly.as_ref().and_then(Window::remaining),
        five_hour_resets_at: resets(&five_hour),
        weekly_resets_at: resets(&weekly),
        observed_at: iso(observed),
        five_hour_status: five_hour.as_ref().and_then(|w| w.status),
        weekly_status: weekly.as_ref().and_then(|w| w.status),
        source: Some(ObservationSource::Telemetry),
        stale: now - observed > STALE_AFTER_MS,
        limited,
    }
}

pub(super) fn iso(ms: i64) -> Option<String> {
    let time = jiff::Timestamp::from_millisecond(ms).ok()?;
    Some(format!("{time:.3}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    };

    #[tokio::test]
    async fn a_hung_read_is_no_reading_and_never_a_second_one() {
        let file = File {
            path: "/nonexistent".into(),
            account_ref: uuid::Uuid::nil(),
            running: Arc::default(),
        };
        let started = Arc::new(AtomicUsize::new(0));
        let (release, hang) = mpsc::channel::<()>();
        let count = started.clone();
        let before = std::time::Instant::now();
        let first = bounded(&file, move || {
            count.fetch_add(1, Ordering::SeqCst);
            let _ = hang.recv();
            Provider::default()
        });
        assert!(first.await.source.is_none());
        let seen = |count: Arc<AtomicUsize>| {
            move || {
                count.fetch_add(1, Ordering::SeqCst);
                Provider {
                    source: Some(ObservationSource::Telemetry),
                    ..Provider::default()
                }
            }
        };
        for _ in 0..3 {
            assert!(bounded(&file, seen(started.clone())).await.source.is_none());
        }
        assert_eq!(started.load(Ordering::SeqCst), 1);
        assert!(before.elapsed() < Duration::from_secs(5));
        release.send(()).unwrap();
        // The file recovers: the next read runs again.
        assert!(bounded(&file, seen(started.clone())).await.source.is_some());
        assert_eq!(started.load(Ordering::SeqCst), 2);
    }
}
