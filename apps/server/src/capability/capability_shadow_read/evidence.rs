use ring::signature::{UnparsedPublicKey, ED25519};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{self, OpenOptions},
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

pub(super) const HOURS: u16 = 168;
const HOUR_MS: i64 = 3_600_000;
const GRACE_MS: i64 = 600_000;
const MAX_ROWS: usize = 256;
const MAX_FEED_BYTES: usize = 256 * 1024;

#[derive(Debug)]
pub(super) enum EvidenceError {
    Pending,
    Invalid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Keys {
    expected: String,
    legacy: String,
    candidate: String,
    monitor: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    collector_uid: u32,
    start_ms: i64,
    first_cursor: u64,
    receipt_sha256: String,
    projection_sha256: String,
    capabilities: Vec<String>,
    scope_refs: Vec<String>,
    producer_keys: Keys,
}

pub(super) struct Window {
    plan: Plan,
    sha256: String,
}

#[derive(Serialize)]
pub(super) struct WindowIdentity<'a> {
    window_sha256: &'a str,
    start_ms: i64,
    first_cursor: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Feed<T> {
    window_sha256: String,
    hour: u16,
    first_cursor: u64,
    next_cursor: u64,
    rows: Vec<T>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Access {
    Allowed,
    Denied,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Decision {
    Allow,
    Deny,
    Skip,
    Error,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Priority {
    Routine,
    Urgent,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Expected {
    capability: String,
    input_ref: String,
    scope_ref: String,
    expected_access: Access,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Alert {
    identity: String,
    target: String,
    priority: Priority,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    decision: Decision,
    effects: Vec<String>,
    alerts: Vec<Alert>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Observed {
    cursor: u64,
    input_ref: String,
    observation: Observation,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Monitor {
    cursor: u64,
    input_ref: String,
    candidate_effect_attempts: u32,
}

#[derive(Serialize)]
pub(super) struct Page<'a> {
    window_sha256: &'a str,
    hour: u16,
    start_ms: i64,
    next_cursor: u64,
    batch: Batch<'a>,
}

#[derive(Serialize)]
struct Batch<'a> {
    format: &'static str,
    receipt_sha256: &'a str,
    projection_sha256: &'a str,
    capabilities: &'a [String],
    first_cursor: u64,
    last_cursor: Option<u64>,
    expected: Vec<Expected>,
    legacy: Vec<Observed>,
    candidate: Vec<Observed>,
    monitor: Vec<Monitor>,
}

fn read(path: &Path, max: usize) -> io::Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(path)?;
    let before = file.metadata()?;
    if !before.is_file()
        || before.uid() != 0
        || before.nlink() != 1
        || before.mode() & 0o022 != 0
        || before.len() > max as u64
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let mut raw = Vec::new();
    let mut file = file.take((max + 1) as u64);
    file.read_to_end(&mut raw)?;
    let after = file.into_inner().metadata()?;
    if raw.len() as u64 != before.len()
        || before.len() != after.len()
        || before.modified()? != after.modified()?
        || (before.ctime(), before.ctime_nsec()) != (after.ctime(), after.ctime_nsec())
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(raw)
}

fn reference(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

fn public_key(value: &str) -> Result<[u8; 32], EvidenceError> {
    if !reference(value) {
        return Err(EvidenceError::Invalid);
    }
    let mut bytes = [0; 32];
    for (byte, offset) in bytes.iter_mut().zip((0..64).step_by(2)) {
        *byte = u8::from_str_radix(&value[offset..offset + 2], 16)
            .map_err(|_| EvidenceError::Invalid)?;
    }
    Ok(bytes)
}

impl Window {
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        if !path.is_absolute() || path != path.canonicalize()? {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        for directory in path.ancestors() {
            let stat = fs::symlink_metadata(directory)?;
            if !stat.is_dir() || stat.uid() != 0 || stat.mode() & 0o022 != 0 {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        Self::decode(&read(&path.join("window.json"), 8192)?)
    }

    fn decode(raw: &[u8]) -> io::Result<Self> {
        let plan: Plan = serde_json::from_slice(raw).map_err(|_| io::ErrorKind::InvalidData)?;
        let keys = &plan.producer_keys;
        let keys = [&keys.expected, &keys.legacy, &keys.candidate, &keys.monitor];
        if plan.collector_uid == 0
            || !(0..i64::MAX - i64::from(HOURS) * HOUR_MS - GRACE_MS).contains(&plan.start_ms)
            || plan.first_cursor > i64::MAX as u64 - u64::from(HOURS) * MAX_ROWS as u64
            || !reference(&plan.receipt_sha256)
            || !reference(&plan.projection_sha256)
            || !(1..=36).contains(&plan.capabilities.len())
            || plan.capabilities.iter().collect::<HashSet<_>>().len() != plan.capabilities.len()
            || !plan.capabilities.iter().all(|cap| {
                (1..=128).contains(&cap.len())
                    && cap
                        .bytes()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b".-".contains(&c))
            })
            || plan.scope_refs.is_empty()
            || plan.scope_refs.iter().collect::<HashSet<_>>().len() != plan.scope_refs.len()
            || !plan.scope_refs.iter().all(|scope| reference(scope))
            || keys.iter().any(|key| !reference(key))
            || keys.into_iter().collect::<HashSet<_>>().len() != 4
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Self {
            plan,
            sha256: format!("{:x}", Sha256::digest(raw)),
        })
    }

    pub(super) fn collector_uid(&self) -> u32 {
        self.plan.collector_uid
    }

    pub(super) fn identity(&self) -> WindowIdentity<'_> {
        WindowIdentity {
            window_sha256: &self.sha256,
            start_ms: self.plan.start_ms,
            first_cursor: self.plan.first_cursor,
        }
    }

    fn feed<T: DeserializeOwned>(
        &self,
        path: &Path,
        hour: u16,
        role: &str,
        key: &str,
    ) -> Result<Feed<T>, EvidenceError> {
        let read_file = |suffix: &str, max| {
            read(&path.join(format!("{hour:03}.{role}.{suffix}")), max).map_err(|error| match error
                .kind()
            {
                io::ErrorKind::NotFound => EvidenceError::Pending,
                _ => EvidenceError::Invalid,
            })
        };
        let raw = read_file("json", MAX_FEED_BYTES)?;
        let signature = read_file("sig", 64)?;
        self.decode_feed(hour, role, key, &raw, &signature)
    }

    fn decode_feed<T: DeserializeOwned>(
        &self,
        hour: u16,
        role: &str,
        key: &str,
        raw: &[u8],
        signature: &[u8],
    ) -> Result<Feed<T>, EvidenceError> {
        // Bind the signature to the feed name even when two empty feeds have
        // identical JSON bodies.
        verify(role, key, raw, signature)?;
        let feed: Feed<T> = serde_json::from_slice(raw).map_err(|_| EvidenceError::Invalid)?;
        if feed.window_sha256 != self.sha256 || feed.hour != hour || feed.rows.len() > MAX_ROWS {
            return Err(EvidenceError::Invalid);
        }
        Ok(feed)
    }

    pub(super) fn page(
        &self,
        path: &Path,
        hour: u16,
        now_ms: i64,
    ) -> Result<Page<'_>, EvidenceError> {
        if hour >= HOURS {
            return Err(EvidenceError::Invalid);
        }
        let close = self.plan.start_ms + (i64::from(hour) + 1) * HOUR_MS;
        if now_ms > close + GRACE_MS {
            return Err(EvidenceError::Invalid);
        }
        if now_ms < close {
            return Err(EvidenceError::Pending);
        }
        let keys = &self.plan.producer_keys;
        let result = self.assemble(
            hour,
            self.feed(path, hour, "expected", &keys.expected)?,
            self.feed(path, hour, "legacy", &keys.legacy)?,
            self.feed(path, hour, "candidate", &keys.candidate)?,
            self.feed(path, hour, "monitor", &keys.monitor)?,
        )?;
        Ok(result)
    }

    fn assemble(
        &self,
        hour: u16,
        expected: Feed<Expected>,
        legacy: Feed<Observed>,
        candidate: Feed<Observed>,
        monitor: Feed<Monitor>,
    ) -> Result<Page<'_>, EvidenceError> {
        let first = expected.first_cursor;
        let next = expected.next_cursor;
        let range = |first_cursor, next_cursor| first_cursor == first && next_cursor == next;
        if first < self.plan.first_cursor
            || (hour == 0 && first != self.plan.first_cursor)
            || next > i64::MAX as u64
            || first.checked_add(expected.rows.len() as u64) != Some(next)
            || !range(legacy.first_cursor, legacy.next_cursor)
            || !range(candidate.first_cursor, candidate.next_cursor)
            || !range(monitor.first_cursor, monitor.next_cursor)
            || monitor.rows.len() != expected.rows.len()
            || !expected.rows.iter().all(|row| {
                self.plan.capabilities.contains(&row.capability)
                    && self.plan.scope_refs.contains(&row.scope_ref)
                    && reference(&row.input_ref)
            })
        {
            return Err(EvidenceError::Invalid);
        }
        let matches = |cursor: u64, input: &str| {
            (first..next).contains(&cursor)
                && expected.rows[(cursor - first) as usize].input_ref == input
        };
        for observations in [&legacy.rows, &candidate.rows] {
            let mut cursors = HashSet::new();
            if !observations.iter().all(|row| {
                matches(row.cursor, &row.input_ref)
                    && cursors.insert(row.cursor)
                    && row.observation.effects.len() <= 16
                    && row.observation.alerts.len() <= 16
                    && row
                        .observation
                        .effects
                        .iter()
                        .all(|effect| reference(effect))
                    && row
                        .observation
                        .alerts
                        .iter()
                        .all(|alert| reference(&alert.identity) && reference(&alert.target))
            }) {
                return Err(EvidenceError::Invalid);
            }
        }
        if !monitor.rows.iter().enumerate().all(|(offset, row)| {
            row.cursor == first + offset as u64 && matches(row.cursor, &row.input_ref)
        }) {
            return Err(EvidenceError::Invalid);
        }
        Ok(Page {
            window_sha256: &self.sha256,
            hour,
            start_ms: self.plan.start_ms,
            next_cursor: next,
            batch: Batch {
                format: "orkestr-capability-shadow-batch-v1",
                receipt_sha256: &self.plan.receipt_sha256,
                projection_sha256: &self.plan.projection_sha256,
                capabilities: &self.plan.capabilities,
                first_cursor: first,
                last_cursor: (first < next).then(|| next - 1),
                expected: expected.rows,
                legacy: legacy.rows,
                candidate: candidate.rows,
                monitor: monitor.rows,
            },
        })
    }
}

fn verify(role: &str, key: &str, raw: &[u8], signature: &[u8]) -> Result<(), EvidenceError> {
    let message = [b"orkestr-shadow-feed-v1\0", role.as_bytes(), b"\0", raw].concat();
    UnparsedPublicKey::new(&ED25519, public_key(key)?)
        .verify(&message, signature)
        .map_err(|_| EvidenceError::Invalid)
}

#[cfg(test)]
pub(in crate::capability::capability_shadow_read) mod tests;
