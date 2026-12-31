//! How a timer run's final answer is treated when the timer is "silent unless
//! changed". The marker is the first line of the answer, so a run that really has
//! news is never swallowed by a marker buried in its body.
use crate::conversation_settings::is_no_reply;

pub const SUMMARY_LIMIT: usize = 300;
/// The Store keeps at most this many bytes of a summary with its file names.
const SUMMARY_BYTES: usize = 1200;
const MARKER: &str = "[orkestr-attachment ";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimerResult {
    /// Send the answer as usual.
    Deliver,
    /// Send nothing. `NO_REPLY` or a "no news" marker.
    Silent { summary: String },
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
/// name.
pub fn name_attachments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(MARKER) {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        let end = tail.find([']', '\n']).map_or(tail.len(), |end| {
            end + usize::from(tail[end..].starts_with(']'))
        });
        out.push_str(attachment_name(&tail[..end]).unwrap_or("file"));
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

/// `silent_unless_changed` enables the `NO_NEWS` markers. An exact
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
    // The files of the answer are named after the summary.
    let (files, lines): (Vec<_>, Vec<_>) = text.lines().partition(|line| is_marker(line.trim()));
    let text = name_attachments(&lines.join("\n"));
    let trimmed = text.trim_start();
    let (first, rest) = trimmed.split_once('\n').unwrap_or((trimmed, ""));
    if let Some(head) = marker(first, &["NO_NEWS", "NO NEWS", "NO-NEWS"]) {
        let mut summary = summary(head, rest, "no news");
        if !files.is_empty() {
            let files: Vec<_> = files.iter().map(|file| file.trim()).collect();
            let names = name_attachments(&files.join(", "));
            summary.push_str(&format!(" \u{1f4ce} {names}"));
        }
        return TimerResult::Silent {
            summary: cut(summary, SUMMARY_BYTES),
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
    fn a_summary_names_the_files_of_its_answer() {
        let id = "6a0e0c1a-0000-4000-8000-000000000001";
        let marker =
            |name: &str| format!("[orkestr-attachment manifest={id} reference={id}{name}]");
        let (named, bare) = (marker(" name=\"a b.pdf\""), marker(""));
        let text = format!("{named}\nNO_NEWS: Report {bare} is ready\nMore.\n {bare} ");
        assert_eq!(
            silent(&text).as_deref(),
            Some("Report file is ready \u{1f4ce} a b.pdf, file")
        );
        // A marker that was cut is named too.
        assert_eq!(name_attachments(&named[..named.len() - 1]), "a b.pdf");
        // The Store refuses a longer summary, which would lose the outcome.
        let files = vec![marker(&format!(" name=\"{}\"", "\u{1f600}".repeat(120))); 11];
        let text = format!("NO_NEWS: {}\n{}", "\u{1f600}".repeat(400), files.join("\n"));
        assert!(silent(&text).unwrap().len() <= SUMMARY_BYTES);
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
    fn low_signal_is_delivered_and_summaries_are_bounded() {
        assert_eq!(
            classify_timer_result("LOW_SIGNAL: two promo mails", true),
            TimerResult::Deliver
        );
        let long = format!("NO_NEWS: {}", "x".repeat(500));
        assert_eq!(silent(&long).unwrap().chars().count(), SUMMARY_LIMIT + 1);
    }
}
