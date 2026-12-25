//! Recover only private, abandoned upload temporaries in the configured export
//! namespace. Never reads bytes, follows aliases, or waits for a live writer.
use super::{private_fs, ExportDir};
use rustix::fs::{self, AtFlags, FlockOperation, Mode, OFlags};
use std::fs::File;
use uuid::Uuid;

#[derive(Default, Debug)]
pub struct Recovery {
    pub removed: u64,
    pub busy: u64,
    pub skipped: u64,
}
fn uuid(name: &str) -> bool {
    Uuid::parse_str(name).is_ok_and(|v| !v.is_nil() && v.to_string() == name)
}
/// An upload's temporary, or one of a content-addressed copy.
#[derive(Clone, Copy, PartialEq)]
enum Temporary {
    Upload,
    Copy,
}
fn temporary(name: &str) -> Option<Temporary> {
    let (first, nonce) = name
        .strip_prefix('.')?
        .strip_suffix(".tmp")?
        .split_once('.')?;
    let hex = |value: &str, length| {
        value.len() == length
            && value
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    if uuid(first) && uuid(nonce) {
        Some(Temporary::Upload)
    } else if hex(first, 64) && hex(nonce, 32) {
        Some(Temporary::Copy)
    } else {
        None
    }
}
fn private(meta: &fs::Stat, kind: Temporary) -> bool {
    let mode = meta.st_mode & 0o777;
    fs::FileType::from_raw_mode(meta.st_mode) == fs::FileType::RegularFile
        && meta.st_uid == rustix::process::geteuid().as_raw()
        && meta.st_nlink == 1
        // A copy gets its shared mode before it is renamed.
        && (mode == 0o600 || (kind == Temporary::Copy && mode == 0o640))
}
fn same(a: &fs::Stat, b: &fs::Stat) -> bool {
    a.st_dev == b.st_dev && a.st_ino == b.st_ino
}

pub fn recover(export: &ExportDir) -> Result<Recovery, &'static str> {
    match std::fs::symlink_metadata(&export.dir) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Recovery::default()),
        Err(_) => return Err("export recovery metadata unavailable"),
    }
    let root = private_fs::directory(&export.dir, false)?;
    let mut directories =
        fs::Dir::read_from(&root).map_err(|_| "export recovery directory unavailable")?;
    let mut result = Recovery::default();
    for entry in &mut directories {
        let entry = entry.map_err(|_| "export recovery entry unavailable")?;
        let Some(name) = entry.file_name().to_str().ok().filter(|v| uuid(v)) else {
            continue;
        };
        let folder: File = match fs::openat(
            &root,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd.into(),
            Err(_) => {
                result.skipped += 1;
                continue;
            }
        };
        let meta = fs::fstat(&folder).map_err(|_| "export recovery scope unavailable")?;
        if meta.st_uid != rustix::process::geteuid().as_raw() || meta.st_mode & 0o022 != 0 {
            result.skipped += 1;
            continue;
        }
        let mut files =
            fs::Dir::read_from(&folder).map_err(|_| "export recovery files unavailable")?;
        for item in &mut files {
            let item = item.map_err(|_| "export recovery entry unavailable")?;
            let Some((file_name, kind)) = item
                .file_name()
                .to_str()
                .ok()
                .and_then(|name| Some((name, temporary(name)?)))
            else {
                continue;
            };
            let named_before = match fs::statat(&folder, file_name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(m) if private(&m, kind) => m,
                _ => {
                    result.skipped += 1;
                    continue;
                }
            };
            let file: File = match fs::openat(
                &folder,
                file_name,
                OFlags::RDWR | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            ) {
                Ok(fd) => fd.into(),
                Err(_) => {
                    result.skipped += 1;
                    continue;
                }
            };
            let before = fs::fstat(&file).map_err(|_| "export recovery file unavailable")?;
            if !private(&before, kind) || !same(&before, &named_before) {
                result.skipped += 1;
                continue;
            }
            if fs::flock(&file, FlockOperation::NonBlockingLockExclusive).is_err() {
                result.busy += 1;
                continue;
            }
            let current = fs::fstat(&file).map_err(|_| "export recovery file changed")?;
            let named = fs::statat(&folder, file_name, AtFlags::SYMLINK_NOFOLLOW);
            let parent = fs::statat(&root, name, AtFlags::SYMLINK_NOFOLLOW);
            if !private(&current, kind)
                || !same(&before, &current)
                || !named.is_ok_and(|n| private(&n, kind) && same(&n, &current))
                || !parent.is_ok_and(|p| same(&p, &meta))
            {
                result.skipped += 1;
                continue;
            }
            fs::unlinkat(&folder, file_name, AtFlags::empty())
                .map_err(|_| "export recovery removal failed")?;
            result.removed += 1;
        }
        folder
            .sync_all()
            .map_err(|_| "export recovery sync failed")?;
    }
    Ok(result)
}

#[cfg(test)]
mod tests;
