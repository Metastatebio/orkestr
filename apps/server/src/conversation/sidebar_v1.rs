//! The saved thread registry of the older runtime, for its old links, and the sidebar's preview
//! text. Nothing here admits work.
//! Retires: W4-07 (older-runtime registry view)

use orkestr_v2_contracts::{
    valid_v1_instance_ref, valid_v1_thread_id, valid_v1_thread_ref, SidebarAuthor, SidebarPreview,
    SIDEBAR_PREVIEW_MAX,
};
use serde_json::Value;
use std::path::Path;

/// Next to the configured file, so that no release setting changes.
const SAVED_FILE: &str = "v1-registry.json";

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedFile {
    saved_registry: Value,
}

/// `{"saved_registry":{"threads":[...]}}` in [`SAVED_FILE`] next to `config`: a private (0600)
/// regular file of the service user. It never keeps Core from starting: an unusable file is an
/// empty list and one alert.
pub(crate) fn load(config: &Path) -> Vec<V1Thread> {
    read_saved(&config.with_file_name(SAVED_FILE)).unwrap_or_else(|reason| {
        eprintln!("ALERT orkestr-v2-server v1_registry_unusable reason={reason:?}");
        Vec::new()
    })
}

fn read_saved(path: &Path) -> Result<Vec<V1Thread>, &'static str> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path).map_err(|_| "unreadable")?;
    let uid = std::fs::metadata("/proc/self").map_or(u32::MAX, |m| m.uid());
    if !meta.file_type().is_file() || meta.mode() & 0o077 != 0 || meta.uid() != uid {
        return Err("must be a private regular file");
    }
    let raw = std::fs::read(path).map_err(|_| "unreadable")?;
    let saved: SavedFile = serde_json::from_slice(&raw).map_err(|_| "invalid")?;
    parse_registry(&saved.saved_registry).ok_or("invalid")
}

/// One V1 thread, reduced to what its old links need.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct V1Thread {
    pub id: String,
    /// V1 public reference (`thr_…`) of old deep links.
    pub public_ref: Option<String>,
    /// The instance reference of its canonical path (`/instance/ins_…/…`).
    pub instance_ref: Option<String>,
}

fn text(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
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
    Some(V1Thread {
        id,
        public_ref: text(value, "publicRef").filter(|r| valid_v1_thread_ref(r)),
        instance_ref: text(value, "canonicalPath").and_then(|path| {
            path.strip_prefix("/instance/")
                .and_then(|rest| rest.split('/').next())
                .filter(|r| valid_v1_instance_ref(r))
                .map(str::to_owned)
        }),
    })
}

pub(crate) fn parse_registry(value: &Value) -> Option<Vec<V1Thread>> {
    let threads = value.get("threads")?.as_array()?;
    Some(threads.iter().filter_map(parse_thread).collect())
}

#[cfg(test)]
pub(crate) fn saved(registry: Value) -> std::sync::Arc<Vec<V1Thread>> {
    std::sync::Arc::new(parse_registry(&registry).unwrap())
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
