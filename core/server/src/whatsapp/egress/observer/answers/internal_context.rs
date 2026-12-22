//! Root-registered machine context (`internal_context.registered`): an
//! owner or API message whose exact text a Root producer recorded before
//! admitting it is awaited as a task update and never mirrored.
//!
//! A record is `<sha256(text)>.json` in a root-owned `0700` directory,
//! root-owned `0400`, one link, at most 4096 bytes, naming the conversation.
//! A malformed record or directory stops the scan.

use sha2::{Digest, Sha256};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path};

const FORMAT: &str = "orkestr-internal-context-v1";
const MAX_RECORD: u64 = 4096;

#[derive(Debug, Eq, PartialEq)]
pub enum ContextError {
    Directory,
    Record,
}

fn directory(path: &Path) -> Result<std::fs::File, ContextError> {
    if !path.is_absolute()
        || path.components().any(|c| matches!(c, Component::ParentDir))
        || std::fs::canonicalize(path).ok().as_deref() != Some(path)
    {
        return Err(ContextError::Directory);
    }
    let dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc_flags(true))
        .open(path)
        .map_err(|_| ContextError::Directory)?;
    let meta = dir.metadata().map_err(|_| ContextError::Directory)?;
    if !meta.is_dir() || meta.uid() != 0 || meta.mode() & 0o7777 != 0o700 {
        return Err(ContextError::Directory);
    }
    Ok(dir)
}

fn libc_flags(directory: bool) -> i32 {
    let nofollow = rustix::fs::OFlags::NOFOLLOW.bits() as i32;
    let cloexec = rustix::fs::OFlags::CLOEXEC.bits() as i32;
    let dir = if directory {
        rustix::fs::OFlags::DIRECTORY.bits() as i32
    } else {
        0
    };
    nofollow | cloexec | dir
}

fn canonical_uuid(value: &serde_json::Value) -> bool {
    value
        .as_str()
        .and_then(|text| uuid::Uuid::parse_str(text).ok().map(|id| (text, id)))
        .is_some_and(|(text, id)| id.hyphenated().to_string() == text)
}

/// Whether `text` was registered for `conversation` under `root`.
pub fn registered(
    root: Option<&Path>,
    conversation: &str,
    text: &str,
) -> Result<bool, ContextError> {
    let Some(root) = root else {
        return Ok(false);
    };
    directory(root)?;
    let digest = format!("{:x}", Sha256::digest(text.as_bytes()));
    let path = root.join(format!("{digest}.json"));
    let mut file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc_flags(false))
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err(ContextError::Record),
    };
    let meta = file.metadata().map_err(|_| ContextError::Record)?;
    if !meta.is_file()
        || meta.uid() != 0
        || meta.nlink() != 1
        || meta.mode() & 0o7777 != 0o400
        || !(1..=MAX_RECORD).contains(&meta.len())
    {
        return Err(ContextError::Record);
    }
    let mut raw = Vec::new();
    (&mut file)
        .take(MAX_RECORD + 1)
        .read_to_end(&mut raw)
        .map_err(|_| ContextError::Record)?;
    if raw.len() as u64 != meta.len() {
        return Err(ContextError::Record);
    }
    let value: serde_json::Value =
        serde_json::from_slice(&raw).map_err(|_| ContextError::Record)?;
    let object = value.as_object().ok_or(ContextError::Record)?;
    let keys: std::collections::BTreeSet<&str> = object.keys().map(String::as_str).collect();
    let expected = std::collections::BTreeSet::from([
        "format",
        "conversation_id",
        "text_sha256",
        "operation_id",
        "artifact_sha256",
    ]);
    let artifact = object["artifact_sha256"].as_str().unwrap_or_default();
    if keys != expected
        || object["format"] != FORMAT
        || object["text_sha256"] != digest.as_str()
        || !canonical_uuid(&object["conversation_id"])
        || !canonical_uuid(&object["operation_id"])
        || artifact.len() != 64
        || !artifact
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(ContextError::Record);
    }
    let current = std::fs::symlink_metadata(&path).map_err(|_| ContextError::Record)?;
    if (current.dev(), current.ino()) != (meta.dev(), meta.ino()) {
        return Err(ContextError::Record);
    }
    Ok(object["conversation_id"] == conversation)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_directory_setting_never_matches() {
        assert_eq!(registered(None, "c", "text"), Ok(false));
        assert_eq!(
            registered(Some(Path::new("relative/dir")), "c", "text"),
            Err(ContextError::Directory)
        );
    }
}
