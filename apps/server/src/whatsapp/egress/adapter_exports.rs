//! Adapter export stage for outputs without a WhatsApp input of their own.
//!
//! Conversation posts, web-UI mirrors, their answers and
//! progress notes, and returned thread-ask answers reach the group under a
//! pseudo timer parent. This module reproduces the parent label, source ID,
//! post author, export ID and export text the Python adapter lists for them
//! (`ledger.py` `enqueue_post`, `enqueue_digest`, `_pseudo_timer`,
//! `enqueue_web`, `web_progress`, `complete_web`, `watch_label`, and
//! `worker.py` `web_text`, `finish_digest`). The relay stage in
//! [`super::relay`] turns the result into WhatsApp text.

use super::identity::{self, uuid5};
use super::text::{py_join_split, py_rstrip, py_strip, take_chars};
use fancy_regex::{Captures, Regex};
use std::sync::LazyLock;
use uuid::Uuid;

/// `ledger.TIMER_TEXT_LIMIT`: characters kept of a pseudo parent label.
pub const TIMER_TEXT_LIMIT: usize = 500;
/// `ledger.WEB_TEXT_LIMIT` and `worker.PROGRESS_MAX_CHARS`.
pub const WEB_TEXT_LIMIT: usize = 3500;
pub const PROGRESS_MAX_CHARS: usize = 3500;
/// `ledger.WEB_EXCERPT_CHARS`.
pub const WEB_EXCERPT_CHARS: usize = 60;
/// `ledger.WEB_LABEL`.
pub const WEB_LABEL: &str = "\u{1f5a5}\u{fe0f} (web)";

/// Pseudo timer source IDs the V1 relay distinguishes.
pub mod source {
    pub const POST: &str = "post";
    pub const WORK_STATUS: &str = "work-status";
    pub const WEB: &str = "web";
    pub const WEB_PROGRESS: &str = "web-progress";
    pub const TASK_UPDATE: &str = "task-update";
    pub const TASK_UPDATE_PROGRESS: &str = "task-update-progress";
}

/// The listed pseudo timer parent (`ledger.listing` timer row).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Parent {
    pub remote_id: Uuid,
    /// Parent text and timer label, at most [`TIMER_TEXT_LIMIT`] characters.
    pub label: String,
    pub timer_source_id: String,
    /// `postAuthor`, listed only for conversation posts.
    pub post_author: Option<String>,
}

impl Parent {
    pub fn public_message_id(&self) -> String {
        format!("{}{}", identity::TIMER_PREFIX, self.remote_id)
    }
}

/// Identity fields an export carries for the V1 footer.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ExportIdentity {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub observed_reasoning_effort: Option<String>,
    pub layer: Option<String>,
    pub identity_source: Option<String>,
}

/// One listed export with its pseudo parent.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PseudoExport {
    pub id: Uuid,
    pub parent: Parent,
    pub text: String,
    /// `kind: notice` on the export (web mirror).
    pub notice: bool,
    pub source: &'static str,
    pub identity: ExportIdentity,
}

/// Binding audience of the export scrub (`Ledger.scrub`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Audience {
    /// `registry.scrubs_paths`: bare server paths are rewritten too.
    pub scrub_paths: bool,
}

/// `Ledger.scrub`: attachment marker lines leave, then local paths are
/// rewritten (shared chats) or local links neutralised (every chat).
pub fn scrub(text: &str, audience: Audience) -> String {
    let stripped = strip_markers(text);
    crate::whatsapp::rendering::rewrite_local_paths(&stripped, audience.scrub_paths)
        .unwrap_or(stripped)
}

/// `Ledger._pseudo_timer` scrubs the reply and `Ledger._export` scrubs it
/// again (as does `Ledger.complete` before its export).
pub fn scrub_twice(text: &str, audience: Audience) -> String {
    scrub(&scrub(text, audience), audience)
}

fn strip_markers(text: &str) -> String {
    text.split_inclusive('\n')
        .filter(|line| orkestr_v2_contracts::agent_attachment_ref(line).is_none())
        .collect()
}

/// `needs_you.append`: work summary (when routine work is shown), then the
/// question block, each after a blank line.
pub fn append_needs_you(text: &mut String, footer: Option<&NeedsYouFooter>, include_work: bool) {
    let Some(footer) = footer else { return };
    if include_work {
        if let Some(work) = footer.work.as_deref().filter(|work| !work.is_empty()) {
            *text = format!("{}\n\n{work}", py_rstrip(text));
        }
    }
    if let Some(block) = footer.text.as_deref().filter(|block| !block.is_empty()) {
        *text = format!("{}\n\n{block}", py_rstrip(text));
    }
}

/// The footer decision Core's `/ledger/whatsapp-footer` returns.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct NeedsYouFooter {
    pub text: Option<String>,
    pub work: Option<String>,
}

/// `goals_footer.append_final` once the caller decided the final is eligible.
pub fn append_goals(text: &mut String, line: Option<&str>) {
    let Some(line) = line.filter(|line| !line.is_empty()) else {
        return;
    };
    let trimmed = py_strip(text);
    if trimmed.is_empty() || trimmed == "NO_REPLY" {
        return;
    }
    *text = format!("{}\n\n{line}", py_rstrip(text));
}

/// A conversation post as Core lists it to the adapter (`GET /posts`).
pub struct Post<'a> {
    pub id: Uuid,
    pub author: &'a str,
    pub label: Option<&'a str>,
    pub text: &'a str,
    pub provider: Option<&'a str>,
    pub model: Option<&'a str>,
    pub reasoning_effort: Option<&'a str>,
    pub request_key: Option<&'a str>,
    pub include_needs_you_footer: bool,
    pub needs_you_footer: Option<&'a NeedsYouFooter>,
    pub thread_work: Option<&'a str>,
}

/// `Ledger.enqueue_post`. `routine` is the binding's routine footer setting
/// and `goals` the goal footer line it would append.
pub fn post(
    post: &Post<'_>,
    audience: Audience,
    routine: bool,
    goals: Option<&str>,
) -> PseudoExport {
    let id = post.id.to_string();
    let body = if audience.scrub_paths {
        crate::whatsapp::rendering::rewrite_local_paths(post.text, true)
            .unwrap_or_else(|| post.text.to_owned())
    } else {
        post.text.to_owned()
    };
    let label = take_chars(post.label.unwrap_or("Coordinator"), TIMER_TEXT_LIMIT);
    let mut text = body.clone();
    let mut export_identity = ExportIdentity::default();
    if post.author != "assistant_question" {
        export_identity.provider = post.provider.filter(|v| !v.is_empty()).map(str::to_owned);
        export_identity.model = post.model.filter(|v| !v.is_empty()).map(str::to_owned);
        if export_identity.provider.is_some()
            && export_identity.model.is_some()
            && post.reasoning_effort.is_some_and(|effort| {
                matches!(
                    effort,
                    "low" | "medium" | "high" | "xhigh" | "max" | "ultra"
                )
            })
        {
            export_identity.observed_reasoning_effort = post.reasoning_effort.map(str::to_owned);
        }
        export_identity.identity_source = Some("post".to_owned());
        if post.author == "coordinator" {
            export_identity.layer = Some("coordinator".to_owned());
            if post.include_needs_you_footer {
                if let Some(footer) = post.needs_you_footer {
                    append_needs_you(&mut text, Some(footer), routine);
                }
            } else if routine {
                if let Some(work) = post.thread_work.filter(|work| !work.is_empty()) {
                    text = format!("{}\n\n{work}", py_rstrip(&body));
                }
            }
        }
    }
    let mut timer_source_id = source::POST.to_owned();
    if post.author == "coordinator"
        && post
            .request_key
            .is_some_and(|key| key.starts_with("codex-coordinator-background-"))
    {
        timer_source_id = source::WORK_STATUS.to_owned();
    }
    let mut text = scrub(&text, audience);
    // A work-status post is an activity notice, which never carries goals.
    if routine
        && timer_source_id != source::WORK_STATUS
        && !matches!(post.author, "assistant_question" | "operator")
    {
        append_goals(&mut text, goals);
    }
    PseudoExport {
        id: uuid5(identity::POST, &format!("reply:{id}")),
        parent: Parent {
            remote_id: uuid5(identity::POST, &format!("post:{id}")),
            label,
            timer_source_id,
            post_author: Some(post.author.to_owned()),
        },
        text,
        notice: false,
        source: "rust-v2-pilot",
        identity: export_identity,
    }
}

static APP_FILES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\n*\[Files attached in the Orkestr app[^\n]*:\n((?:- [^\n]*\n?)*)\]?")
        .expect("app files pattern")
});
static APP_FILE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\n*\[File attached in the Orkestr app, encrypted upload [^:\n]+: ([^\n]+?) \([^()\n]*, [0-9]+ bytes\), SHA-256 [0-9a-fA-F]+, local file [^\n]*\]",
    )
    .expect("app file pattern")
});
static LOCAL_FILE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r",? local file /[^\]\n]*").expect("local file pattern"));

fn replace_all(pattern: &Regex, text: &str, mut each: impl FnMut(&Captures<'_>)) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for captures in pattern.captures_iter(text).flatten() {
        let whole = captures.get(0).expect("whole match");
        out.push_str(&text[at..whole.start()]);
        each(&captures);
        at = whole.end();
    }
    out.push_str(&text[at..]);
    out
}

/// `Worker.web_text`: the owner's web message for WhatsApp.
pub fn web_text(text: &str, attachments: bool) -> String {
    let mut files = Vec::new();
    let body = replace_all(&APP_FILES, text, |captures| {
        let block = captures.get(1).map_or("", |m| m.as_str());
        for line in super::text::py_splitlines(block) {
            if let Some(rest) = line.strip_prefix("- ") {
                files.push(rest.split(" (").next().unwrap_or_default().to_owned());
            }
        }
    });
    let body = replace_all(&APP_FILE, &body, |captures| {
        files.push(captures.get(1).map_or("", |m| m.as_str()).to_owned());
    });
    let body = replace_all(&LOCAL_FILE, &body, |_| {});
    let mut body = py_strip(&body).to_owned();
    if !files.is_empty() {
        let note = if attachments {
            format!("\u{1f4ce} You shared in the app: {}", files.join(", "))
        } else {
            format!("\u{1f4ce} You shared {} file(s) in the app", files.len())
        };
        body = if body.is_empty() {
            note
        } else {
            format!("{body}\n\n{note}")
        };
    }
    if body.chars().count() > WEB_TEXT_LIMIT {
        body = format!("{} \u{2026}", py_rstrip(&take_chars(&body, WEB_TEXT_LIMIT)));
    }
    body
}

/// What the chat sees of a connected app's message at most.
const APP_LINES: usize = 6;
const APP_CHARS: usize = 500;

/// The label of an app's connection on one line. The app chose it itself, so
/// it cannot bring WhatsApp formatting or a second line.
pub fn app_label(name: &str) -> String {
    let plain = |c: &char| !c.is_control() && !"*_~`[]<>".contains(*c);
    let name: String = py_join_split(name).chars().filter(plain).collect();
    let name = take_chars(py_strip(&name), 40);
    if name.is_empty() {
        "a connected app".to_owned()
    } else {
        py_rstrip(&name).to_owned()
    }
}

/// The line about a connected app's message whose text stays in the app.
pub fn app_notice(app: &str) -> String {
    format!("From {app}: new message, text in the app")
}

/// A connected app's message for WhatsApp, a long one shortened.
pub fn app_text(app: &str, text: &str, attachments: bool) -> String {
    let body = web_text(text, attachments);
    if body.is_empty() {
        return app_notice(app);
    }
    let lines: Vec<&str> = body.lines().take(APP_LINES).collect();
    let short = take_chars(&lines.join("\n"), APP_CHARS);
    if short.chars().count() == body.chars().count() {
        return format!("From {app}: {body}");
    }
    format!(
        "From {app}: {} \u{2026}\n\nFull text in the app",
        py_rstrip(&short)
    )
}

/// `Ledger.enqueue_web` excerpt: whitespace runs collapsed, at most 60
/// characters with an ellipsis.
pub fn web_excerpt(text: &str) -> String {
    let excerpt = py_join_split(text);
    if excerpt.chars().count() <= WEB_EXCERPT_CHARS {
        return excerpt;
    }
    format!(
        "{}\u{2026}",
        py_rstrip(&take_chars(&excerpt, WEB_EXCERPT_CHARS))
    )
}

/// The awaited answer of a web message, a returned thread-ask answer or an
/// internal task update (`web_watch` row).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Watch {
    pub message_id: String,
    pub excerpt: String,
    pub thread_name: Option<String>,
    pub thread_ask: bool,
    pub internal_context: bool,
}

impl Watch {
    /// `thread_ask_relay._adopt`.
    pub fn thread_ask(message_id: &str, target_name: &str) -> Self {
        let mut label = take_chars(&py_join_split(target_name), WEB_EXCERPT_CHARS);
        if label.is_empty() {
            label = "another thread".to_owned();
        }
        Self {
            message_id: message_id.to_owned(),
            excerpt: format!("thread answer from {label}"),
            thread_name: Some(label),
            thread_ask: true,
            internal_context: false,
        }
    }

    /// `ledger.watch_label`.
    pub fn label(&self, progress: bool) -> String {
        if self.internal_context {
            return if self.excerpt.is_empty() {
                "Task update".to_owned()
            } else {
                self.excerpt.clone()
            };
        }
        if let (true, Some(name)) = (self.thread_ask, self.thread_name.as_deref()) {
            if !name.is_empty() {
                let suffix = if progress { " (progress)" } else { "" };
                return format!("\u{21a9} from {name}{suffix}");
            }
        }
        if progress {
            format!("{WEB_LABEL} progress: {}", self.excerpt)
        } else {
            format!("{WEB_LABEL} \u{21a9} {}", self.excerpt)
        }
    }
}

/// `Ledger.enqueue_web`: the owner's web message itself. `text` is
/// [`web_text`]'s result; an empty text is never mirrored.
pub fn web_mirror(
    message_id: &str,
    text: &str,
    audience: Audience,
    agent: ExportIdentity,
) -> PseudoExport {
    PseudoExport {
        id: uuid5(identity::WEB, &format!("mirror-reply:{message_id}")),
        parent: Parent {
            remote_id: uuid5(identity::WEB, &format!("mirror:{message_id}")),
            label: WEB_LABEL.to_owned(),
            timer_source_id: source::WEB.to_owned(),
            post_author: None,
        },
        text: scrub_twice(text, audience),
        notice: true,
        source: "rust-v2-web-mirror",
        identity: agent,
    }
}

/// The export of the progress note [`web_progress`] makes for `payload_id`.
pub fn web_progress_id(watch: &Watch, payload_id: &str) -> uuid::Uuid {
    let key = format!("progress-reply:{}:{payload_id}", watch.message_id);
    uuid5(identity::WEB, &key)
}

/// `Worker.web_progress` and `Ledger.web_progress`: one progress note.
pub fn web_progress(
    watch: &Watch,
    payload_id: &str,
    text: &str,
    audience: Audience,
    agent: ExportIdentity,
) -> PseudoExport {
    let text = if text.chars().count() > PROGRESS_MAX_CHARS {
        format!(
            "{} \u{2026}",
            py_rstrip(&take_chars(text, PROGRESS_MAX_CHARS))
        )
    } else {
        text.to_owned()
    };
    let key = format!("{}:{payload_id}", watch.message_id);
    PseudoExport {
        id: web_progress_id(watch, payload_id),
        parent: Parent {
            remote_id: uuid5(identity::WEB, &format!("progress:{key}")),
            label: take_chars(&watch.label(true), TIMER_TEXT_LIMIT),
            timer_source_id: if watch.internal_context {
                source::TASK_UPDATE_PROGRESS
            } else {
                source::WEB_PROGRESS
            }
            .to_owned(),
            post_author: None,
        },
        text: scrub_twice(&text, audience),
        notice: false,
        source: "rust-v2-web-mirror",
        identity: agent,
    }
}

/// `Ledger.complete_web`: the accepted answer, after Core's reply settings
/// and reply-file preparation. `goals` is appended only to eligible answers.
pub fn web_answer(
    watch: &Watch,
    text: &str,
    footer: Option<&NeedsYouFooter>,
    audience: Audience,
    routine: bool,
    goals: Option<&str>,
    agent: ExportIdentity,
) -> PseudoExport {
    let mut body = text.to_owned();
    append_needs_you(&mut body, footer, routine);
    let mut body = scrub_twice(&body, audience);
    if routine {
        append_goals(&mut body, goals);
    }
    PseudoExport {
        id: uuid5(identity::WEB, &format!("answer-reply:{}", watch.message_id)),
        parent: Parent {
            remote_id: uuid5(identity::WEB, &format!("answer:{}", watch.message_id)),
            label: take_chars(&watch.label(false), TIMER_TEXT_LIMIT),
            timer_source_id: if watch.internal_context {
                source::TASK_UPDATE
            } else {
                source::WEB
            }
            .to_owned(),
            post_author: None,
        },
        text: body,
        notice: false,
        source: "rust-v2-pilot",
        identity: agent,
    }
}

#[cfg(test)]
mod tests;
