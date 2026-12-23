//! When this Core home first ran with task updates.
//!
//! Answers to host results admitted earlier were missed by older releases
//! and are not sent later, all at once. The time is written once, when a Core
//! route first starts, and read at every later start.
use std::io::{Error, ErrorKind, Read, Result, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

pub(super) const FILE: &str = "whatsapp-task-updates-since";

/// The recorded time in milliseconds, recording `now_ms` when there is none.
/// An unreadable or malformed file is an error, never a new time.
pub(super) fn read_or_record(home: &Path, now_ms: i64) -> Result<i64> {
    if !home.is_absolute() {
        return Err(Error::from(ErrorKind::InvalidInput));
    }
    let path = home.join(FILE);
    match read(&path) {
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        found => return found,
    }
    let temporary = home.join(format!(".{FILE}-{}", uuid::Uuid::new_v4()));
    let written = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&temporary)
        .and_then(|mut file| {
            writeln!(file, "{now_ms}")?;
            file.sync_all()
        })
        // A link never replaces a time another start recorded first.
        .and_then(|()| match std::fs::hard_link(&temporary, &path) {
            Err(error) if error.kind() != ErrorKind::AlreadyExists => Err(error),
            _ => Ok(()),
        });
    let _ = std::fs::remove_file(&temporary);
    written?;
    std::fs::File::open(home)?.sync_all()?;
    read(&path)
}

fn read(path: &Path) -> Result<i64> {
    let mut text = String::new();
    std::fs::File::open(path)?
        .take(64)
        .read_to_string(&mut text)?;
    text.trim()
        .parse()
        .ok()
        .filter(|since| *since > 0)
        .ok_or_else(|| Error::from(ErrorKind::InvalidData))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_time_stays_and_a_damaged_file_is_never_replaced() {
        let home = std::env::temp_dir().join(format!("task-updates-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&home).unwrap();
        assert_eq!(read_or_record(&home, 1_000).unwrap(), 1_000);
        assert_eq!(read_or_record(&home, 2_000).unwrap(), 1_000);
        assert_eq!(std::fs::read_dir(&home).unwrap().count(), 1);
        for damaged in ["", "soon", "-5"] {
            std::fs::write(home.join(FILE), damaged).unwrap();
            assert!(read_or_record(&home, 3_000).is_err(), "{damaged:?}");
            assert_eq!(std::fs::read_to_string(home.join(FILE)).unwrap(), damaged);
        }
        std::fs::remove_dir_all(&home).unwrap();
        assert!(read_or_record(&home, 4_000).is_err());
    }
}
