//! Reading an owner message for reply binding (`binding.rs`): the owner's
//! own words, the request references they name, and the exact answer forms a
//! message can carry without interpretation. Anything outside these forms is
//! no answer; the binder records it as ambiguous and never guesses.
use super::*;

/// Distinct references read from one message: naming more is never one answer.
pub(super) const REFS_MAX: usize = 16;

/// A reserved note header at the start of the input, possibly inside the
/// adapter's envelope or pasted as a block quote. The envelope's real chat
/// rules line is allowed before a WhatsApp message with its transport header.
pub(crate) fn note_header(text: &str, whatsapp: bool) -> bool {
    fn unquote(text: &str) -> &str {
        text.trim_start_matches(|ch: char| {
            ch.is_whitespace() || matches!(ch, '>' | '"' | '\'' | '“' | '‘')
        })
    }
    let text = text.trim_start();
    let text = if whatsapp {
        crate::production_runtime::fast_rules::leading_line(text)
            .map_or(text, |line| text[line.len()..].trim_start())
    } else {
        text
    };
    let text = unquote(text);
    if note_line(text) {
        return true;
    }
    let words = unquote(body(text));
    // In a group with labelled participants the adapter prepends `Name: `.
    note_line(words)
        || (whatsapp
            && words
                .lines()
                .next()
                .and_then(|line| line.split_once(": "))
                .is_some_and(|(_, rest)| note_line(unquote(rest))))
}

fn note_line(text: &str) -> bool {
    let line = text.split(['\r', '\n']).next().unwrap_or_default();
    if line.starts_with("Host tool result for operation ") {
        return true;
    }
    let Some((header, _)) = line.split_once(']') else {
        return false;
    };
    ["[Chat rules ", "[Note from thread ", "[Peer note pn-"]
        .iter()
        .any(|prefix| header.starts_with(prefix))
        || header
            .strip_prefix("[Operator note (not typed by ")
            .and_then(|rest| rest.split_once(')'))
            .is_some_and(|(name, _)| !name.is_empty())
}

/// Approval keywords (folded: lowercase, dotless `ı` as `i`).
const APPROVE: [&str; 9] = [
    "approve",
    "approved",
    "yes",
    "ok",
    "ja",
    "genehmigt",
    "onay",
    "onayliyorum",
    "evet",
];
const DECLINE: [&str; 8] = [
    "decline",
    "declined",
    "no",
    "reject",
    "nein",
    "abgelehnt",
    "hayir",
    "ret",
];
/// A refusal of the question itself (folded as above).
const DROP: [&str; 18] = [
    "not relevant",
    "not relevant anymore",
    "no longer relevant",
    "irrelevant",
    "not needed",
    "not necessary",
    "drop it",
    "drop this",
    "drop that",
    "forget it",
    "never mind",
    "nevermind",
    "skip it",
    "nicht relevant",
    "nicht nötig",
    "vergiss es",
    "gerek yok",
    "boşver",
];
/// Punctuation outside ASCII allowed around an approval keyword. Question
/// marks are never allowed: a question is not a decision.
const PUNCTUATION: [char; 11] = ['–', '—', '…', '“', '”', '„', '‘', '’', '«', '»', '¡'];

/// The owner's words as a text answer, for the binder and for an agent's
/// `request.bind_message` alike: past the relay's marker lines and a leading
/// reference to request `number`, trimmed, cut to `LEDGER_TEXT_MAX` bytes on
/// a character boundary; `None` when nothing valid remains.
pub(super) fn owner_words(text: &str, number: Option<i64>) -> Option<String> {
    let words = body(text);
    let words = match number {
        Some(number) => after_leading_ref(words, number),
        None => words,
    };
    answer_text(words)
}

/// Bound the answer without interpreting any of its words.
pub(super) fn answer_text(words: &str) -> Option<String> {
    let words = words.trim();
    let mut end = words.len().min(LEDGER_TEXT_MAX);
    while !words.is_char_boundary(end) {
        end -= 1;
    }
    let cut = words[..end].trim_end();
    valid_ledger_text(cut, LEDGER_TEXT_MAX).then(|| cut.to_owned())
}

/// Quoted text without a trailing word the relay's clip may have cut (a
/// clipped `R-12` reads as `R-1`): a quote at the clip length, or ending in an
/// ellipsis, loses its last word.
pub(super) fn unclipped_quote(text: &str) -> &str {
    if text.chars().count() < orkestr_v2_contracts::ReplyTo::TEXT_MAX - 1 && !text.ends_with('…')
    {
        return text;
    }
    let text = text.trim_end_matches(['…', '.']);
    let word = |ch: char| ch.is_ascii_alphanumeric() || ch == '-';
    match text.char_indices().rev().find(|(_, ch)| !word(*ch)) {
        Some((at, _)) => &text[..at],
        None => "",
    }
}

/// The owner's own words: the text after the relay's leading marker lines
/// (one-line `[...]` paragraphs such as `[WhatsApp: ...]` or `[Replying to
/// ...]`, whose quoted excerpt is not the owner's).
pub(super) fn body(text: &str) -> &str {
    let mut rest = text;
    loop {
        let (paragraph, tail) = rest.split_once("\n\n").unwrap_or((rest, ""));
        let line = paragraph.trim();
        let line = line.split_once(": ").map_or(line, |(_, after_label)| {
            if after_label.starts_with("[Replying to ") {
                after_label
            } else {
                line
            }
        });
        if !(line.starts_with('[') && line.ends_with(']') && !line.contains('\n')) {
            return rest;
        }
        rest = tail;
    }
}

/// Distinct request numbers named as whole `R-n` words (case-insensitive),
/// in order; at most one more than `REFS_MAX`.
pub(super) fn request_numbers(text: &str) -> Vec<i64> {
    let mut numbers = Vec::new();
    for word in text.split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '-')) {
        if let Some(number) = parse_request_ref(word) {
            if !numbers.contains(&number) {
                numbers.push(number);
                if numbers.len() > REFS_MAX {
                    break;
                }
            }
        }
    }
    numbers
}

/// `text` without a leading reference to request `number` (optionally in
/// brackets or after `#`), then at most one separator and the space around
/// it; otherwise `text` unchanged. A `-` or `.` directly before a digit is
/// the answer's own sign or decimal point and stays (`R-1: -20%`).
pub(super) fn after_leading_ref(text: &str, number: i64) -> &str {
    let trimmed = text.trim_start();
    let (open, start) = match trimmed.chars().next() {
        Some(open @ ('(' | '[' | '#')) => (Some(open), &trimmed[1..]),
        _ => (None, trimmed),
    };
    let end = start
        .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '-'))
        .unwrap_or(start.len());
    if parse_request_ref(&start[..end]) != Some(number) {
        return text;
    }
    let mut rest = &start[end..];
    let close = match open {
        Some('(') => Some(')'),
        Some('[') => Some(']'),
        _ => None,
    };
    if let Some(close) = close.filter(|close| rest.starts_with(*close)) {
        rest = &rest[close.len_utf8()..];
    }
    rest = rest.trim_start();
    let mut chars = rest.chars();
    if let Some(separator) = chars.next() {
        let signed = matches!(separator, '-' | '.')
            && chars.next().is_some_and(|next| next.is_ascii_digit());
        if !signed
            && matches!(
                separator,
                ':' | ',' | ';' | '.' | '-' | '–' | '—' | '>' | '='
            )
        {
            rest = rest[separator.len_utf8()..].trim_start();
        }
    }
    rest
}

/// A line that starts with the plain number of a request.
pub(super) struct Lead<'a> {
    pub number: i64,
    /// What follows the number and its separator.
    pub words: &'a str,
    /// Nothing but a space follows the number ("12 people", "12 yes").
    pub bare: bool,
    /// A small letter follows the number and a hyphen ("12-page", "12-yes").
    pub glued: bool,
    /// Written as `R-12`.
    pub reference: bool,
}

impl Lead<'_> {
    /// Without an open question: still a line of its own, a wrong number for
    /// one. Else ("12 people", "2 - the room") it belongs to the answer above,
    /// so that no condition below a yes is lost.
    pub(super) fn own_line(&self) -> bool {
        let words = self.words.lines().next().unwrap_or_default();
        self.number >= 10
            && (!(self.bare || self.glued)
                || dropped(words)
                || approval_decision(words, self.number).is_some())
    }
}

/// `12 - ...`, `12: ...`, `12 -> ...`, `12-We ...`, `#12 ...` and `12 ...`. A
/// range, a time or a decimal (`12-15`, `12 - 15`, `12:30`, `12.5`) starts with
/// a figure, not with a number of a request.
fn lead(line: &str) -> Option<Lead<'_>> {
    let line = line.trim_start();
    let reference = line
        .strip_prefix(['R', 'r'])
        .and_then(|line| line.strip_prefix('-'));
    let marked = reference.or_else(|| line.strip_prefix('#'));
    let (reference, hash, line) = (
        reference.is_some(),
        marked.is_some(),
        marked.unwrap_or(line),
    );
    let end = line
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(line.len());
    let (digits, rest) = line.split_at(end);
    let number = parse_request_ref(&format!("R-{digits}"))?;
    let words = rest.trim_start();
    let spaced = words.len() < rest.len();
    let figure = |words: &str| words.starts_with(|ch: char| ch.is_ascii_digit());
    let mut glued = false;
    let arrow = ["->", "=>", "\u{2013}>", "\u{2014}>", "\u{2192}"]
        .iter()
        .find_map(|arrow| words.strip_prefix(arrow));
    let separated = if arrow.is_some() {
        arrow
    } else if let Some(words) = words.strip_prefix(':') {
        (!figure(words)).then_some(words)
    } else if let Some(words) = words.strip_prefix(['-', '–', '—']) {
        glued = !spaced && words.starts_with(char::is_lowercase);
        let apart = spaced || words.starts_with(|c: char| c.is_whitespace() || c.is_alphabetic());
        (apart && !figure(words.trim_start())).then_some(words)
    } else {
        None
    };
    let (words, bare) = match separated {
        Some(words) => (words, false),
        None if spaced => (words, !hash),
        None => return None,
    };
    let words = words.trim();
    (!words.is_empty()).then_some(Lead {
        number,
        words,
        bare,
        glued,
        reference,
    })
}

/// The plain request number the owner's words start with, and every later line
/// with one, each with where it starts. Empty unless the first words name one.
pub(super) fn leads(text: &str) -> Vec<(usize, Lead<'_>)> {
    let mut leads = Vec::new();
    let mut start = 0;
    for line in text.split_inclusive('\n') {
        if let Some(found) = lead(&text[start..]).filter(|_| !line.trim().is_empty()) {
            leads.push((start, found));
        }
        start += line.len();
        if leads.is_empty() || leads.len() > REFS_MAX {
            break;
        }
    }
    leads
}

/// Lowercase, with the Turkish dotless `ı` as `i`.
fn folded(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .filter(|ch| *ch != '\u{307}')
        .map(|ch| if ch == 'ı' { 'i' } else { ch })
        .collect()
}

/// The owner refuses the question and says nothing else ("not relevant",
/// "no, drop it").
pub(super) fn dropped(words: &str) -> bool {
    let words = folded(words);
    let mut phrases = words
        .split(['.', ',', ';', '!', '-', '–', '—', '…', '\n'])
        .map(|phrase| phrase.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|phrase| !phrase.is_empty())
        .peekable();
    phrases.peek().is_some()
        && phrases
            .all(|phrase| DROP.contains(&phrase.as_str()) || DECLINE.contains(&phrase.as_str()))
}

/// The option an answer names exactly: one option's key or label, or
/// `option <key>` (case-insensitive, ignoring spacing and a final `.`/`!`).
/// Anything else, or several options, is no choice.
pub(super) fn chosen(answer: &str, options: &[RequestOption]) -> Option<String> {
    choice(answer, options, true)
}

pub(super) fn choice(answer: &str, options: &[RequestOption], legacy: bool) -> Option<String> {
    let norm = |value: &str| {
        let value = value.trim();
        let value = if legacy {
            value.trim_end_matches(['.', '!'])
        } else {
            value
        };
        value
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    };
    let said = norm(answer);
    let mut named = options.iter().filter(|option| {
        let key = norm(&option.key);
        said == key || said == norm(&option.label) || (legacy && said == format!("option {key}"))
    });
    let option = named.next()?;
    (!said.is_empty() && named.next().is_none()).then(|| option.key.clone())
}

/// The explicit approval form `R-<n> approve` / `R-<n> decline`: only the
/// request's own reference (optional here when the quoted card names it),
/// keywords of one kind, and punctuation. Both kinds, neither, another
/// reference or any other word or symbol is no decision.
pub(super) fn approval_decision(text: &str, number: i64) -> Option<ApprovalDecision> {
    let word_char = |ch: char| ch.is_alphanumeric() || ch == '-';
    if !text.chars().all(|ch| {
        word_char(ch)
            || ch.is_whitespace()
            || (ch.is_ascii_punctuation() && ch != '?')
            || PUNCTUATION.contains(&ch)
    }) {
        return None;
    }
    let (mut approve, mut decline) = (false, false);
    for word in text.split(|ch: char| !word_char(ch)) {
        let word = word.trim_matches('-');
        if word.is_empty() {
            continue;
        }
        if let Some(named) = parse_request_ref(word) {
            if named != number {
                return None;
            }
            continue;
        }
        let folded = folded(word);
        if APPROVE.contains(&folded.as_str()) {
            approve = true;
        } else if DECLINE.contains(&folded.as_str()) {
            decline = true;
        } else {
            return None;
        }
    }
    match (approve, decline) {
        (true, false) => Some(ApprovalDecision::Approve),
        (false, true) => Some(ApprovalDecision::Decline),
        _ => None,
    }
}
