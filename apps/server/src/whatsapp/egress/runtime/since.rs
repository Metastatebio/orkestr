//! When this Core home first sent answers to host tool results.
//!
//! Answers to results admitted earlier were missed by older releases and are
//! not sent later, all at once. The record is written once, when a Core route
//! first starts, and read at every later start. Anything but one complete
//! record in a regular file is an error: the caller then sends no such
//! answer, and the file is never replaced.
use rustix::fs::OFlags;
use sha2::{Digest, Sha256};
use std::io::{Error, ErrorKind, Read, Result, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

pub(super) const FILE: &str = "whatsapp-host-result-answers-since";
const FORMAT: &str = "orkestr-host-result-answers-since-v1";
const MAX_RECORD: u64 = 256;

/// `<format> <milliseconds> <SHA-256 of both>` and a newline.
fn record(since_ms: i64) -> String {
    let body = format!("{FORMAT} {since_ms}");
    format!("{body} {:x}\n", Sha256::digest(body.as_bytes()))
}

/// The recorded time in milliseconds, recording `now_ms` when there is none.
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
            file.write_all(record(now_ms).as_bytes())?;
            file.sync_all()
        })
        // A link never replaces a record another start wrote first.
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
    let damaged = || Error::from(ErrorKind::InvalidData);
    // Without NONBLOCK, opening a FIFO would wait for a writer.
    let flags = OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits() as i32)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(damaged());
    }
    let mut raw = Vec::new();
    file.take(MAX_RECORD + 1).read_to_end(&mut raw)?;
    let text = String::from_utf8(raw).map_err(|_| damaged())?;
    text.split(' ')
        .nth(1)
        .and_then(|since| since.parse().ok())
        .filter(|since| *since > 0 && record(*since) == text)
        .ok_or_else(damaged)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> std::path::PathBuf {
        let home = std::env::temp_dir().join(format!("host-answers-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&home).unwrap();
        home
    }

    #[test]
    fn the_first_time_stays() {
        let home = home();
        assert_eq!(
            read_or_record(&home, 1_798_000_000_000).unwrap(),
            1_798_000_000_000
        );
        assert_eq!(
            read_or_record(&home, 1_799_000_000_000).unwrap(),
            1_798_000_000_000
        );
        assert_eq!(std::fs::read_dir(&home).unwrap().count(), 1);
        std::fs::remove_dir_all(&home).unwrap();
        assert!(read_or_record(&home, 1).is_err());
        assert!(read_or_record(Path::new(""), 1).is_err());
    }

    #[test]
    fn every_damaged_record_is_an_error_and_stays() {
        let home = home();
        let path = home.join(FILE);
        let whole = record(1_798_000_000_000);
        let mut damaged: Vec<String> = (0..whole.len())
            .map(|end| whole[..end].to_owned())
            .collect();
        damaged.extend([
            whole.replace("1798", "1797"),
            format!("{whole}{whole}"),
            format!("{whole}{}", " ".repeat(4096)),
            "1798000000000\n".to_owned(),
            record(-5),
        ]);
        for text in damaged {
            std::fs::write(&path, &text).unwrap();
            assert!(
                read_or_record(&home, 1_799_000_000_000).is_err(),
                "{text:?}"
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_path_that_is_no_regular_file_is_an_error_without_waiting() {
        let home = home();
        let path = home.join(FILE);
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &path,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
            0,
        )
        .unwrap();
        assert!(read_or_record(&home, 1).is_err());
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(read_or_record(&home, 1).is_err());
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(home.join("elsewhere"), record(5)).unwrap();
        std::os::unix::fs::symlink(home.join("elsewhere"), &path).unwrap();
        assert!(read_or_record(&home, 1).is_err());
        std::fs::remove_dir_all(&home).unwrap();
    }
}
