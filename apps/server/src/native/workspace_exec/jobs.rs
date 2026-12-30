//! Records of detached workspace jobs that an earlier release started.
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum JobState {
    Running,
    Exited,
    Signaled,
    TimedOut,
    Cancelled,
    Failed,
    /// The server restarted while the job ran; its namespace died with it.
    Lost,
}

/// Durable operational record. Core separately audits the exact command text
/// (delegation source) and every status delivery.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    id: Uuid,
    state: JobState,
    command_sha256: String,
    started_at_ms: i64,
    finished_at_ms: Option<i64>,
    exit_code: Option<i32>,
    signal: Option<i32>,
    output_bytes: u64,
    tail: String,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

/// Checks the private job directory. A job ended with the server process that
/// started it, so a record still marked `running` is now `lost`.
pub(super) fn settle(directory: &Path) -> Result<(), &'static str> {
    private_directory(directory)?;
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let Some(id) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_suffix(".json"))
            .and_then(|id| Uuid::parse_str(id).ok())
        else {
            continue;
        };
        if let Some(mut record) = read(directory, id) {
            if record.state == JobState::Running {
                record.state = JobState::Lost;
                record.finished_at_ms = Some(now_ms());
                persist(directory, &record);
            }
        }
    }
    Ok(())
}

fn read(directory: &Path, id: Uuid) -> Option<Record> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(directory.join(format!("{id}.json")))
        .ok()?
        .take(64 * 1024)
        .read_to_end(&mut bytes)
        .ok()?;
    serde_json::from_slice::<Record>(&bytes)
        .ok()
        .filter(|record| record.id == id)
}

fn persist(directory: &Path, record: &Record) {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let target = directory.join(format!("{}.json", record.id));
    let temporary = target.with_extension("json.tmp");
    let written = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(&serde_json::to_vec(record).unwrap_or_default())?;
        file.sync_all()?;
        std::fs::rename(&temporary, &target)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
}

fn private_directory(directory: &Path) -> Result<(), &'static str> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    if !directory.is_absolute() {
        return Err("workspace job directory must be absolute");
    }
    match std::fs::DirBuilder::new().mode(0o700).create(directory) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err("workspace job directory unavailable"),
    }
    let meta = std::fs::symlink_metadata(directory).map_err(|_| "workspace job directory")?;
    // Same owner as the private server home that contains it.
    if !meta.is_dir()
        || meta.permissions().mode() & 0o077 != 0
        || meta.uid()
            != std::fs::metadata(directory.parent().unwrap_or(directory))
                .map_err(|_| "workspace job directory")?
                .uid()
    {
        return Err("workspace job directory must be private");
    }
    Ok(())
}

#[cfg(test)]
#[path = "jobs_tests.rs"]
mod tests;
