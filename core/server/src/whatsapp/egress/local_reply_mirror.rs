//! The group copy of a reply to a locally queued input.
//!
//! An input written in Orkestr by the owner (`v1_owner`), a connected agent
//! (`v1_agent`) or an external source (`v1_external`) gets its reply in
//! Orkestr. When the input asked for a group reply and the binding mirrors
//! local replies, its accepted final (or refusal notice) is also copied once
//! to the group as its own pseudo timer turn: a localized `↩` header naming
//! the requester, an excerpt of the request (not for external content), the
//! reply, and the names of its files. A connected assistant's silent final is
//! copied as `Noted.`; any other silent final is not copied.

use super::adapter_exports::{
    self, append_goals, append_needs_you, Audience, ExportIdentity, NeedsYouFooter, Parent,
    PseudoExport, TIMER_TEXT_LIMIT,
};
use super::identity::{uuid5, LOCAL_REPLY};
use super::notices::{self, Lang, Template, Value};
use super::text::{py_join_split, py_rstrip, py_strip, take_chars};

/// The pseudo timer source: a named transport source, so the relay adds no
/// timer header and types the copy as an answer.
pub const SOURCE_ID: &str = "local-reply";
pub const EXCERPT_CHARS: usize = 80;
pub const MAX_FILE_NAMES: usize = 8;
/// The source of a connected assistant's input (`thread_bridge_message`).
pub const CONNECTED_ASSISTANT_SOURCE: &str = "thread_bridge_message";
/// Author roles of a locally queued input.
pub const LOCAL_ROLES: [&str; 3] = ["v1_owner", "v1_agent", "v1_external"];

/// The pinned origin of one locally queued input.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LocalAuthor<'a> {
    pub role: &'a str,
    pub label: Option<&'a str>,
    pub source: Option<&'a str>,
    /// Pinned at intake: the input asked for a group reply and the binding's
    /// `local_reply_mirror` setting was on ([`group_mirror`]).
    pub group_mirror: bool,
    /// The binding's `connected_assistant_label`, pinned for a mirrored
    /// connected assistant's input.
    pub connected_assistant_label: Option<&'a str>,
}

/// Whether a reply to a local input is also copied to the group, decided
/// once at intake (`groupReply` of the origin and the binding setting).
pub fn group_mirror(group_reply: bool, binding_local_reply_mirror: bool) -> bool {
    group_reply && binding_local_reply_mirror
}

/// `local_inputs.is_connected_assistant`.
pub fn is_connected_assistant(author: &LocalAuthor<'_>) -> bool {
    author.role == "v1_agent" && author.source == Some(CONNECTED_ASSISTANT_SOURCE)
}

/// The exported final of a local input, as the adapter exported it (already
/// scrubbed, no footers).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LocalFinal<'a> {
    /// The export (reply) ID.
    pub id: &'a str,
    pub text: &'a str,
    /// A refusal notice (`kind: notice`).
    pub notice: bool,
    /// Explicitly silent (`noReply`).
    pub no_reply: bool,
    /// Its files' names (`filename`, else `name`), in order.
    pub files: Vec<&'a str>,
    pub identity: ExportIdentity,
}

fn silent(text: &str) -> bool {
    matches!(py_strip(text), "" | "NO_REPLY")
}

/// `local_reply_mirror.wanted` for a newly exported final of a local input.
pub fn wanted(author: &LocalAuthor<'_>, message: &LocalFinal<'_>) -> bool {
    if !LOCAL_ROLES.contains(&author.role) || !author.group_mirror {
        return false;
    }
    if silent(message.text) {
        return is_connected_assistant(author) && message.files.is_empty();
    }
    !message.no_reply
}

/// The request excerpt: whitespace collapsed, at most 80 characters.
pub fn excerpt(text: &str) -> String {
    let words = py_join_split(text);
    if words.chars().count() <= EXCERPT_CHARS {
        return words;
    }
    format!("{}…", py_rstrip(&take_chars(&words, EXCERPT_CHARS)))
}

/// Distinct file names (whitespace collapsed, 120 characters), at most eight
/// then `…`.
pub fn file_names(files: &[&str]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for file in files {
        let name = take_chars(&py_join_split(file), 120);
        if !name.is_empty() && !names.contains(&name) {
            names.push(name);
        }
    }
    if names.len() > MAX_FILE_NAMES {
        names.truncate(MAX_FILE_NAMES);
        names.push("…".to_owned());
    }
    names
}

/// `local_reply_mirror.compose`: the copy's header and text.
pub fn compose(
    lang: Lang,
    author: &LocalAuthor<'_>,
    request: &str,
    reply: &str,
    files: &[&str],
    assistant_label: Option<&str>,
) -> (String, String) {
    let header = if is_connected_assistant(author) {
        let suffix = assistant_label
            .filter(|label| !label.is_empty())
            .map(|label| format!(" ({label})"))
            .unwrap_or_default();
        notices::render(
            lang,
            Template::ConnectedAssistantReplyHeader,
            &[("label", Value::Str(&suffix))],
        )
    } else {
        let label = author
            .label
            .filter(|label| !label.is_empty())
            .unwrap_or("Orkestr");
        notices::render(
            lang,
            Template::LocalReplyHeader,
            &[("label", Value::Str(label))],
        )
    };
    let mut text = header.clone();
    if author.role != "v1_external" {
        let request = excerpt(request);
        if !request.is_empty() {
            text.push_str("\n> ");
            text.push_str(&request);
        }
    }
    text.push_str("\n\n");
    text.push_str(py_strip(reply));
    let names = file_names(files);
    if !names.is_empty() {
        let files = names.join(", ");
        text.push_str("\n\n");
        text.push_str(&notices::render(
            lang,
            Template::LocalReplyFiles,
            &[("files", Value::Str(&files))],
        ));
    }
    (header, text)
}

/// The copy's pseudo parent and reply IDs.
pub fn copy_ids(input: &str, reply: &str) -> (uuid::Uuid, uuid::Uuid) {
    let key = format!("{input}:{reply}");
    (
        uuid5(LOCAL_REPLY, &format!("copy:{key}")),
        uuid5(LOCAL_REPLY, &format!("copy-reply:{key}")),
    )
}

/// What the copy is rendered with.
pub struct GroupCopy<'a> {
    /// The input's identity (the adapter's `remote_id`; Core's message ID).
    pub input: &'a str,
    /// The input's own text, for the excerpt and its language.
    pub request: &'a str,
    pub author: LocalAuthor<'a>,
    pub message: LocalFinal<'a>,
    /// `notices.language_for` of the input.
    pub lang: Lang,
    pub audience: Audience,
    /// The binding's routine footer setting (work summary and goals line).
    pub routine: bool,
    /// The Needs-you footer Core returned for the copy's text.
    pub footer: Option<&'a NeedsYouFooter>,
    /// The goals line, already passed through the export scrub.
    pub goals: Option<&'a str>,
}

/// `local_reply_mirror.copy` with the adapter's export stage: the copy as
/// its pseudo timer export.
pub fn copy(input: &GroupCopy<'_>) -> PseudoExport {
    let reply_text = if silent(input.message.text) {
        notices::SILENT_FINAL_ACKNOWLEDGEMENT
    } else {
        input.message.text
    };
    // A label the export scrub would rewrite is left out.
    let assistant_label = input
        .author
        .connected_assistant_label
        .filter(|label| adapter_exports::scrub(label, input.audience) == *label);
    let (header, text) = compose(
        input.lang,
        &input.author,
        input.request,
        reply_text,
        &input.message.files,
        assistant_label,
    );
    let (remote, reply) = copy_ids(input.input, input.message.id);
    let mut text = text;
    append_needs_you(&mut text, input.footer, input.routine);
    let mut text = adapter_exports::scrub_twice(&text, input.audience);
    if input.routine && !input.message.notice {
        append_goals(&mut text, input.goals);
    }
    PseudoExport {
        id: reply,
        parent: Parent {
            remote_id: remote,
            label: take_chars(&header, TIMER_TEXT_LIMIT),
            timer_source_id: SOURCE_ID.to_owned(),
            post_author: None,
        },
        text,
        notice: input.message.notice,
        // The original's source: the adapter's notices, else the accepted run.
        source: if input.message.notice {
            "rust-v2-adapter"
        } else {
            "rust-v2-pilot"
        },
        identity: input.message.identity.clone(),
    }
}

#[cfg(test)]
#[path = "extras_tests/local_reply_mirror.rs"]
mod tests;
