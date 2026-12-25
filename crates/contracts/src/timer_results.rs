//! How a timer run's final answer is treated when the timer is "silent unless
//! changed". The marker is the first line of the answer, so a run that really has
//! news is never swallowed by a marker buried in its body.
use crate::conversation_settings::is_no_reply;

pub const SUMMARY_LIMIT: usize = 300;
/// The Store keeps at most this many bytes of a summary with its file names.
const SUMMARY_BYTES: usize = 1200;
/// The most of them that file markers take; the names go first.
const MARKER_BYTES: usize = 960;
/// Files kept per answer: one reply carries no more.
const SUMMARY_FILES: usize = 8;
const MARKER: &str = "[orkestr-attachment ";
/// A marker up to the end of its second ID.
const MARKER_IDS: usize = 112;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimerResult {
    /// Send the answer as usual.
    Deliver,
    /// Send nothing. `NO_REPLY` or a "no news" marker; the summary feeds the digest.
    Silent { summary: String },
    /// Worth a line in the digest, not worth a message of its own.
    LowSignal { summary: String },
}

fn marker(line: &str, names: &[&str]) -> Option<String> {
    let line = line
        .trim()
        .trim_start_matches(['[', '*', '_', '`', '#', ' '])
        .trim_end_matches([']', '*', '`']);
    for name in names {
        if line.len() >= name.len()
            && line.is_char_boundary(name.len())
            && line[..name.len()].eq_ignore_ascii_case(name)
        {
            let rest = line[name.len()..].trim_start_matches([']', '*', '_', '`', ' ']);
            if rest.is_empty() {
                return Some(String::new());
            }
            if let Some(rest) = rest
                .strip_prefix(':')
                .or_else(|| rest.strip_prefix('-'))
                .or_else(|| rest.strip_prefix('—'))
                .or_else(|| rest.strip_prefix('–'))
            {
                return Some(rest.trim().to_owned());
            }
        }
    }
    None
}

fn summary(first: String, rest: &str, fallback: &str) -> String {
    let mut text = first;
    if text.is_empty() {
        text = rest.trim().replace('\n', " ");
    }
    if text.is_empty() {
        text = fallback.to_owned();
    }
    if text.chars().count() > SUMMARY_LIMIT {
        text = text.chars().take(SUMMARY_LIMIT).collect::<String>() + "…";
    }
    text
}

/// `text` cut to `limit` bytes at a character, with "…" when it was cut.
fn cut(text: String, limit: usize) -> String {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit - "…".len();
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// The first usable `name="…"` of a marker: 1 to 120 characters on one line.
pub fn attachment_name(attributes: &str) -> Option<&str> {
    let mut search = attributes;
    while let Some(at) = search.find("name=\"") {
        let value = &search[at + 6..];
        let end = value.find(['"', '\n']).unwrap_or(value.len());
        let count = value[..end].chars().count();
        if value[end..].starts_with('"') && (1..=120).contains(&count) {
            return Some(&value[..end]);
        }
        search = &search[at + 1..];
    }
    None
}

fn is_marker(text: &str) -> bool {
    let ids = || {
        let rest = text.strip_prefix(MARKER)?.strip_prefix("manifest=")?;
        uuid::Uuid::parse_str(rest.get(..36)?).ok()?;
        let rest = rest[36..].strip_prefix(" reference=")?;
        uuid::Uuid::parse_str(rest.get(..36)?).ok()?;
        Some(&rest[36..])
    };
    ids().is_some_and(|rest| rest.starts_with([' ', ']']) && rest.find(']') == Some(rest.len() - 1))
}

/// `text` with every attachment marker, also a cut one, replaced by its file
/// name, and the markers that are whole.
pub fn name_attachments(text: &str) -> (String, Vec<&str>) {
    let mut out = String::with_capacity(text.len());
    let mut markers = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find(MARKER) {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        let end = tail.find([']', '\n']).map_or(tail.len(), |end| {
            end + usize::from(tail[end..].starts_with(']'))
        });
        out.push_str(attachment_name(&tail[..end]).unwrap_or("file"));
        if is_marker(&tail[..end]) {
            markers.push(&tail[..end]);
        }
        rest = &tail[end..];
    }
    out.push_str(rest);
    (out, markers)
}

/// `text` without its marker lines, and those markers. A marker inside a line
/// is only a mention and becomes the file's name.
fn files_aside(text: &str) -> (String, Vec<&str>) {
    let mut kept = Vec::new();
    let mut files: Vec<&str> = Vec::new();
    for line in text.lines() {
        let line = line.trim_end();
        if !is_marker(line.trim_start()) {
            kept.push(name_attachments(line).0);
        } else if !files
            .iter()
            .any(|file| file[..MARKER_IDS] == line.trim_start()[..MARKER_IDS])
        {
            files.push(line.trim_start());
        }
    }
    (kept.join("\n"), files)
}

/// A summary with the markers of the answer's files after it, whole, so that
/// the digest can send them. The text gives way, never a marker.
fn with_files(text: String, files: &[&str]) -> String {
    if files.is_empty() {
        return cut(text, SUMMARY_BYTES);
    }
    let kept = &files[..files.len().min(SUMMARY_FILES)];
    let mut markers = kept.join(", ");
    if markers.len() > MARKER_BYTES {
        let short: Vec<String> = kept
            .iter()
            .map(|file| format!("{}]", &file[..MARKER_IDS]))
            .collect();
        markers = short.join(", ");
    }
    let more = match files.len() - kept.len() {
        0 => String::new(),
        more => format!(" and {more} more (in the Orkestr app)"),
    };
    let files = format!(" \u{1f4ce} {markers}{more}");
    cut(text, SUMMARY_BYTES - files.len()) + &files
}

/// `silent_unless_changed` enables the `NO_NEWS` / `LOW_SIGNAL` markers. An exact
/// `NO_REPLY` is silent either way, as for every other conversation.
pub fn classify_timer_result(text: &str, silent_unless_changed: bool) -> TimerResult {
    if text.trim().is_empty() || is_no_reply(text) {
        return TimerResult::Silent {
            summary: "no reply".into(),
        };
    }
    if !silent_unless_changed {
        return TimerResult::Deliver;
    }
    let (text, files) = files_aside(text);
    let trimmed = text.trim_start();
    let (first, rest) = trimmed.split_once('\n').unwrap_or((trimmed, ""));
    if let Some(head) = marker(first, &["NO_NEWS", "NO NEWS", "NO-NEWS"]) {
        return TimerResult::Silent {
            summary: with_files(summary(head, rest, "no news"), &files),
        };
    }
    if let Some(head) = marker(first, &["LOW_SIGNAL", "LOW SIGNAL", "LOW-SIGNAL"]) {
        return TimerResult::LowSignal {
            summary: with_files(summary(head, rest, "low signal"), &files),
        };
    }
    TimerResult::Deliver
}

#[cfg(test)]
mod tests {
    use super::*;

    fn silent(text: &str) -> Option<String> {
        match classify_timer_result(text, true) {
            TimerResult::Silent { summary } => Some(summary),
            _ => None,
        }
    }

    #[test]
    fn no_reply_is_silent_with_or_without_the_policy() {
        for on in [false, true] {
            assert!(matches!(
                classify_timer_result("  NO_REPLY\n", on),
                TimerResult::Silent { .. }
            ));
        }
        assert_eq!(
            classify_timer_result("no_reply", false),
            TimerResult::Deliver
        );
        assert!(matches!(
            classify_timer_result("   ", false),
            TimerResult::Silent { .. }
        ));
    }

    #[test]
    fn a_summary_keeps_the_files_of_its_answer_whole() {
        let id = |n: usize| format!("6a0e0c1a-0000-4000-8000-{n:012}");
        let marker = |n: usize, name: &str| {
            format!(
                "[orkestr-attachment manifest={} reference={}{name}]",
                id(n),
                id(n)
            )
        };
        let (named, bare) = (marker(1, " name=\"a b.pdf\""), marker(2, ""));
        assert_eq!(bare.len(), MARKER_IDS + 1);
        let text = format!("LOW_SIGNAL: Report is ready\nMore.\n{named}\n {bare} \n{named}");
        let TimerResult::LowSignal { summary } = classify_timer_result(&text, true) else {
            panic!("low signal")
        };
        assert_eq!(
            summary,
            format!("Report is ready \u{1f4ce} {named}, {bare}")
        );
        let (shown, markers) = name_attachments(&summary);
        assert_eq!(shown, "Report is ready \u{1f4ce} a b.pdf, file");
        assert_eq!(markers, [named.as_str(), bare.as_str()]);
        // A cut marker is only named.
        let (shown, markers) = name_attachments(&summary[..summary.len() - 1]);
        assert_eq!(shown, "Report is ready \u{1f4ce} a b.pdf, file");
        assert_eq!(markers, [named.as_str()]);
        // The Store refuses a longer summary, which would lose the outcome.
        let wide = "\u{1f600}".repeat(SUMMARY_LIMIT);
        let name = format!(" name=\"{}\"", "\u{1f600}".repeat(120));
        for count in [0, 1, 8, 11] {
            let markers: Vec<String> = (0..count).map(|n| marker(n, &name)).collect();
            let text = format!("NO_NEWS: {wide}\n{}", markers.join("\n"));
            let summary = silent(&text).unwrap();
            assert!(summary.len() <= SUMMARY_BYTES, "{count}");
            assert_eq!(name_attachments(&summary).1.len(), count.min(8), "{count}");
            assert_eq!(
                summary.ends_with("and 3 more (in the Orkestr app)"),
                count == 11
            );
        }
    }

    #[test]
    fn no_news_markers_need_the_policy_and_the_first_line() {
        assert_eq!(silent("NO_NEWS").as_deref(), Some("no news"));
        assert_eq!(
            silent("no news: inbox unchanged").as_deref(),
            Some("inbox unchanged")
        );
        assert_eq!(
            silent("**NO NEWS** - 0 new mails").as_deref(),
            Some("0 new mails")
        );
        assert_eq!(
            silent("[NO_NEWS]\n3 newsletters ignored").as_deref(),
            Some("3 newsletters ignored")
        );
        assert_eq!(
            classify_timer_result("NO_NEWS", false),
            TimerResult::Deliver
        );
        // A marker later in the body never hides real news.
        assert_eq!(
            classify_timer_result("New offer from X\nNO_NEWS elsewhere", true),
            TimerResult::Deliver
        );
        // A word that merely starts like the marker is ordinary text.
        assert_eq!(
            classify_timer_result("NO_NEWSLETTER arrived", true),
            TimerResult::Deliver
        );
    }

    #[test]
    fn low_signal_goes_to_the_digest_and_summaries_are_bounded() {
        assert_eq!(
            classify_timer_result("LOW_SIGNAL: two promo mails", true),
            TimerResult::LowSignal {
                summary: "two promo mails".into()
            }
        );
        let long = format!("NO_NEWS: {}", "x".repeat(500));
        assert_eq!(silent(&long).unwrap().chars().count(), SUMMARY_LIMIT + 1);
    }
}
