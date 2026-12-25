//! When this Core home first sent answers to host tool results, and to notes
//! from another thread or the operator session. Each has its own record.
//!
//! Answers to messages admitted earlier were missed by older releases and are
//! not sent later, all at once. The record is written when Core first has a
//! granted route under a cut, never by a start that fails before that, and
//! read at every later start under the same cut. Another cut gets a new time,
//! and the record is removed once Core no longer owns the route. Anything but
//! one complete record in a regular file is an error: the caller then sends
//! no such answer, and Core does not replace the file.
use rustix::fs::OFlags;
use sha2::{Digest, Sha256};
use std::io::{Error, ErrorKind, Read, Result, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

pub(super) const FILE: &str = "whatsapp-host-result-answers-since";
pub(super) const NOTES: &str = "whatsapp-note-answers-since";
const FORMAT: &str = "orkestr-host-result-answers-since-v1";
const MAX_RECORD: u64 = 256;

/// `<format> <cut generation> <milliseconds> <SHA-256 of the rest>` and a
/// newline.
fn record(cut: i64, since_ms: i64) -> String {
    let body = format!("{FORMAT} {cut} {since_ms}");
    format!("{body} {:x}\n", Sha256::digest(body.as_bytes()))
}

/// The time recorded for `cut` in milliseconds, recording `now_ms` when there
/// is none or it belongs to another cut.
pub(super) fn read_or_record(home: &Path, file: &str, cut: i64, now_ms: i64) -> Result<i64> {
    read_or_record_with(home, file, cut, now_ms, |home| {
        std::fs::File::open(home)?.sync_all()
    })
}

fn read_or_record_with(
    home: &Path,
    file: &str,
    cut: i64,
    now_ms: i64,
    sync_directory: impl Fn(&Path) -> Result<()>,
) -> Result<i64> {
    if !home.is_absolute() {
        return Err(Error::from(ErrorKind::InvalidInput));
    }
    let path = home.join(file);
    match read(&path) {
        Ok((recorded, since_ms)) if recorded == cut => return Ok(since_ms),
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let temporary = home.join(format!(".{file}-{}", uuid::Uuid::new_v4()));
    let written = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&temporary)
        .and_then(|mut file| {
            file.write_all(record(cut, now_ms).as_bytes())?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&temporary, &path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written?;
    let recorded = sync_directory(home).and_then(|()| match read(&path)? {
        (recorded, since_ms) if recorded == cut => Ok(since_ms),
        _ => Err(Error::from(ErrorKind::InvalidData)),
    });
    if recorded.is_err() {
        // This start sends no such answer, so the next one must not take its
        // time for the first: it would send what this one left out.
        let _ = std::fs::remove_file(&path);
        let _ = sync_directory(home);
    }
    recorded
}

/// Forget the records when Legacy takes the route back.
pub(crate) fn clear(home: &Path) -> Result<()> {
    if !home.is_absolute() {
        return Ok(());
    }
    let removed = [FILE, NOTES].map(|file| match std::fs::remove_file(home.join(file)) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        removed => removed.map(|()| true),
    });
    let mut any = false;
    for removed in removed {
        any |= removed?;
    }
    if any {
        std::fs::File::open(home)?.sync_all()?;
    }
    Ok(())
}

fn read(path: &Path) -> Result<(i64, i64)> {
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
    let mut fields = text.split(' ').skip(1).map(str::parse::<i64>);
    match (fields.next(), fields.next()) {
        (Some(Ok(cut)), Some(Ok(since_ms))) if since_ms > 0 && record(cut, since_ms) == text => {
            Ok((cut, since_ms))
        }
        _ => Err(damaged()),
    }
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
    fn the_first_time_of_a_cut_stays_until_the_next_cut_or_legacy() {
        let home = home();
        let (first, later) = (1_798_000_000_000, 1_799_000_000_000);
        assert_eq!(read_or_record(&home, FILE, 7, first).unwrap(), first);
        assert_eq!(read_or_record(&home, FILE, 7, later).unwrap(), first);
        assert_eq!(read_or_record(&home, FILE, 8, later).unwrap(), later);
        assert_eq!(read_or_record(&home, FILE, 8, later + 1).unwrap(), later);
        assert_eq!(std::fs::read_dir(&home).unwrap().count(), 1);
        // Notes started with a later release and have their own time.
        assert_eq!(
            read_or_record(&home, NOTES, 8, later + 1).unwrap(),
            later + 1
        );
        assert_eq!(read_or_record(&home, FILE, 8, later + 1).unwrap(), later);
        clear(&home).unwrap();
        assert_eq!(std::fs::read_dir(&home).unwrap().count(), 0);
        clear(&home).unwrap();
        assert_eq!(
            read_or_record(&home, FILE, 8, later + 2).unwrap(),
            later + 2
        );
        std::fs::remove_dir_all(&home).unwrap();
        assert!(read_or_record(&home, FILE, 7, 1).is_err());
        assert!(read_or_record(Path::new(""), FILE, 7, 1).is_err());
        clear(Path::new("")).unwrap();
    }

    #[test]
    fn a_start_that_cannot_make_its_record_durable_leaves_none() {
        let home = home();
        let (failed, served) = (1_798_000_000_000, 1_799_000_000_000);
        let refused =
            read_or_record_with(&home, FILE, 7, failed, |_| Err(Error::other("synthetic")));
        assert!(refused.is_err());
        assert_eq!(std::fs::read_dir(&home).unwrap().count(), 0);
        assert_eq!(read_or_record(&home, FILE, 7, served).unwrap(), served);
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn every_damaged_record_is_an_error_and_stays() {
        let home = home();
        let path = home.join(FILE);
        let whole = record(7, 1_798_000_000_000);
        let mut damaged: Vec<String> = (0..whole.len())
            .map(|end| whole[..end].to_owned())
            .collect();
        damaged.extend([
            whole.replace("1798", "1797"),
            format!("{whole}{whole}"),
            format!("{whole}{}", " ".repeat(4096)),
            "1798000000000\n".to_owned(),
            record(7, -5),
        ]);
        for text in damaged {
            std::fs::write(&path, &text).unwrap();
            assert!(
                read_or_record(&home, FILE, 7, 1_799_000_000_000).is_err(),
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
        assert!(read_or_record(&home, FILE, 7, 1).is_err());
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(read_or_record(&home, FILE, 7, 1).is_err());
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(home.join("elsewhere"), record(7, 5)).unwrap();
        std::os::unix::fs::symlink(home.join("elsewhere"), &path).unwrap();
        assert!(read_or_record(&home, FILE, 7, 1).is_err());
        std::fs::remove_dir_all(&home).unwrap();
    }
}
