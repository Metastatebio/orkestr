//! Port of the scoped group relay text stage (`whatsapp-scoped-group-formatting.js`).
//!
//! Turns one reply text into the exact entries the relay sends to a group:
//! one text, numbered parts, or a first part with the attachment marker plus
//! the full text as a Markdown document. Lengths, limits and cut positions
//! count UTF-16 code units and whitespace follows the JS `trim()` set, so every
//! entry is byte-identical to the pinned JS (the `egress/relay.json` fixture).

use sha2::{Digest, Sha256};
use unicode_segmentation::UnicodeSegmentation;

/// Reply budget when neither the relay config nor the environment sets one: a
/// reply up to here is one message, a longer one goes as a document.
pub const DEFAULT_REPLY_CHARS: usize = PART_CHARS;
/// Smallest configurable reply budget.
pub const MIN_REPLY_CHARS: usize = 1_000;
/// Largest configurable reply budget.
pub const MAX_REPLY_CHARS: usize = 60_000;
/// One WhatsApp message, label included (footer excluded). WhatsApp takes about
/// 65,000 characters; messages of this length are known to arrive.
pub const PART_CHARS: usize = 20_000;
/// The message above the document of a reply over the budget.
const PREVIEW_CHARS: usize = 4_000;
/// Numbered parts of one reply at most; more goes as a document instead.
pub const MAX_PARTS: usize = 16;
/// Largest footer (supplied or embedded) that rides on a message.
pub const FOOTER_MAX_CHARS: usize = 4_000;
/// Closes the first part of a reply sent with its full text attached.
pub const ATTACHED_MARKER: &str = "… (full reply attached)";
/// Media type of the full-text document.
pub const DOCUMENT_MIMETYPE: &str = "text/markdown";
/// Largest document text; a longer reply is cut and ends with the truncation note.
pub const DOCUMENT_MAX_CHARS: usize = 2_000_000;
/// Pseudo timer source of a V2 conversation post.
pub const POST_TIMER_SOURCE_ID: &str = "post";
/// Pseudo timer sources whose replies are updates, not answers.
pub const UPDATE_TIMER_SOURCE_IDS: [&str; 4] = [
    "status",
    "work-status",
    "web-progress",
    "task-update-progress",
];

const TRUNCATED_NOTE: &str = "\n\n[Reply truncated: exceeds the attachment limit]";
const LF: u16 = b'\n' as u16;
const PARAGRAPH: [u16; 2] = [LF, LF];
const SENTENCE_PUNCTUATION: [u16; 7] = [0x2e, 0x21, 0x3f, 0x2026, 0x3002, 0xff01, 0xff1f];
const SENTENCE_CLOSERS: [u16; 6] = [0x22, 0x27, 0x201d, 0x2019, 0x29, 0x5d];
const WORK_STATES: [&str; 5] = [
    "🔵 Working",
    "🟢 Verified",
    "🟡 Waiting",
    "🔴 Blocked",
    "🟠 Needs you",
];
const EMBEDDED_HEADERS: [&str; 5] = ["dbg: ", "🤖 ", "⚡ Quick:", "🧠 Deep:", "🧠 Coordinator:"];
const STRIP_HEADERS: [&str; 5] = ["dbg:", "🤖 ", "⚡ quick:", "🧠 deep:", "🧠 coordinator:"];

/// How the relay classifies a reply; only final and timer replies keep their
/// "This thread" and "Needs you" blocks on the last message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    /// A routed answer to a group input (`final`).
    Final,
    /// A timer, Quick, coordinator or question reply (`timer_reply`).
    TimerReply,
    /// A status line or progress note (`progress`).
    Progress,
    /// An operator or system notice (`router_update`).
    RouterUpdate,
}

impl Delivery {
    /// The JS `deliveryType` string.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Final => "final",
            Self::TimerReply => "timer_reply",
            Self::Progress => "progress",
            Self::RouterUpdate => "router_update",
        }
    }

    fn keeps_blocks(self) -> bool {
        matches!(self, Self::Final | Self::TimerReply)
    }
}

/// One payload entry, sent in order: a text or the full-text document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry {
    Text(String),
    Document {
        filename: String,
        mimetype: &'static str,
        text: String,
    },
}

/// The supplied footer exceeds [`FOOTER_MAX_CHARS`] (`group_footer_too_large`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FooterTooLarge;

impl std::fmt::Display for FooterTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("group_footer_too_large")
    }
}

impl std::error::Error for FooterTooLarge {}

/// Inputs of [`chunks`]; the caller resolves the formatter decisions.
pub struct ChunkInput<'a> {
    /// The reply text, with the timer header line already joined for timer replies.
    pub text: &'a str,
    pub delivery: Delivery,
    /// Relay config `replyPrefix` as configured (trimmed here).
    pub reply_prefix: &'a str,
    /// The reply budget from [`reply_limit`].
    pub limit: usize,
    /// A formatter is present: strip trailing debug footers from the text.
    pub strip_footer: bool,
    /// The rendered footer when the formatter appends one.
    pub footer: Option<&'a str>,
    /// The reply message id; names the document (the content does when absent).
    pub message_id: Option<&'a str>,
}

/// The reply budget: config `maxReplyChars`, then the environment value, then
/// the default; a blank or non-numeric value is skipped, the result clamped.
pub fn reply_limit(config_max_reply_chars: Option<&str>, env: Option<&str>) -> usize {
    for raw in [config_max_reply_chars, env].into_iter().flatten() {
        let raw = trim_js(raw);
        if raw.is_empty() {
            continue;
        }
        let Some(value) = js_number(raw).filter(|value| value.is_finite()) else {
            continue;
        };
        return value
            .floor()
            .clamp(MIN_REPLY_CHARS as f64, MAX_REPLY_CHARS as f64) as usize;
    }
    DEFAULT_REPLY_CHARS
}

/// Delivery type of a V2 pseudo-timer reply: updates are progress, an
/// operator or system post is a notice, everything else a timer reply.
pub fn delivery_type(label: &str, timer_id: &str, post_author: &str) -> Delivery {
    let source = trim_js(timer_id);
    if UPDATE_TIMER_SOURCE_IDS.contains(&source) {
        return Delivery::Progress;
    }
    if source == POST_TIMER_SOURCE_ID && operator_post(&one_line(label), post_author) {
        Delivery::RouterUpdate
    } else {
        Delivery::TimerReply
    }
}

/// The "⏰ label" line of a scheduled timer reply (no id or a UUID); empty for
/// named conversation sources.
pub fn header(label: &str, timer_id: &str) -> String {
    let source = trim_js(timer_id);
    if !source.is_empty() && !is_uuid(source) {
        return String::new();
    }
    let label = one_line(label);
    format!(
        "⏰ {}",
        if label.is_empty() {
            "Scheduled task"
        } else {
            &label
        }
    )
}

/// The label of a materialized V2 timer parent (its text without "Scheduled timer:").
pub fn timer_label(parent_text: &str) -> &str {
    parent_text
        .strip_prefix("Scheduled timer:")
        .map_or(parent_text, |rest| rest.trim_start_matches(is_space_char))
}

/// JS `String#trim()`, which the group relay applies to a routed answer before [`chunks`].
pub fn trim_js(text: &str) -> &str {
    text.trim_matches(is_space_char)
}

/// A pseudo-timer reply text: the header line, when there is one, above the answer.
pub fn timer_text(header: &str, answer_text: &str) -> String {
    if header.is_empty() {
        answer_text.to_owned()
    } else {
        format!("{header}\n{answer_text}")
    }
}

/// The first part of `text` within `limit` code units, cut at the last
/// paragraph, line, sentence end or space in the window's last quarter, else
/// hard cut on a grapheme boundary.
pub fn preview(text: &str, limit: usize) -> String {
    let units = utf16(text);
    string(preview16(&units, limit))
}

/// `text` as numbered messages of at most `size` code units ("<prefix> (i/n)"
/// on the first line); `None` past [`MAX_PARTS`] or for a label over half a part.
pub fn parts(text: &str, size: usize, prefix: &str) -> Option<Vec<String>> {
    let parts = parts16(&utf16(text), size, &utf16(prefix))?;
    Some(parts.iter().map(|part| string(part)).collect())
}

/// `reply-<first 10 hex of sha256(seed)>.md`.
pub fn document_name(seed: &str) -> String {
    let digest = Sha256::digest(seed.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("reply-{}.md", &hex[..10])
}

/// `stripWhatsAppDebugFooter`: removes up to eight trailing debug footer
/// blocks and trims the rest.
pub fn strip_debug_footer(text: &str) -> String {
    string(&strip16(&utf16(text)))
}

/// Index of the last text entry that carries the reply's "Needs you" block:
/// `None` when the reply has no block, `Some(None)` when no entry carries it.
pub fn needs_you_part(entries: &[Entry], text: &str) -> Option<Option<usize>> {
    let units = utf16(text);
    let needle = format!("\n\n{}", string(needs_you_block(&units)?));
    Some(
        entries
            .iter()
            .rposition(|entry| matches!(entry, Entry::Text(text) if text.contains(&needle))),
    )
}

/// The entries the relay sends for one reply, in order (empty for a blank reply).
pub fn chunks(input: &ChunkInput<'_>) -> Result<Vec<Entry>, FooterTooLarge> {
    chunks_of(input, PART_CHARS)
}

fn chunks_of(input: &ChunkInput<'_>, size: usize) -> Result<Vec<Entry>, FooterTooLarge> {
    let text = utf16(input.text);
    let needs_you = input
        .delivery
        .keeps_blocks()
        .then(|| needs_you_block(&text))
        .flatten();
    let without_questions = match needs_you {
        Some(block) => {
            let trimmed = trim(&text);
            trim_end(&trimmed[..trimmed.len() - block.len()])
        }
        None => &text[..],
    };
    let work = input
        .delivery
        .keeps_blocks()
        .then(|| work_block(without_questions))
        .flatten();
    let draft = match work {
        Some(block) => trim_end(&without_questions[..without_questions.len() - block.len()]),
        None => without_questions,
    };
    let clean = if input.strip_footer {
        strip16(draft)
    } else {
        draft.to_vec()
    };
    let prefix = trim(&utf16(input.reply_prefix)).to_vec();
    let content = if !prefix.is_empty() && !starts_with_lower(&clean, &prefix) {
        [&prefix[..], &[b' ' as u16][..], &clean[..]].concat()
    } else {
        clean.clone()
    };
    if trim(&content).is_empty() {
        return Ok(Vec::new());
    }
    let mut suffix = Vec::new();
    if let Some(footer) = input.footer {
        let footer = utf16(footer);
        if footer.len() > FOOTER_MAX_CHARS {
            return Err(FooterTooLarge);
        }
        suffix = [&PARAGRAPH[..], &footer[..]].concat();
    }
    if let Some(block) = needs_you {
        suffix = [&PARAGRAPH[..], block, &suffix[..]].concat();
    }
    if let Some(block) = work {
        suffix = [&PARAGRAPH[..], block, &suffix[..]].concat();
    }
    let body = trim(&content);
    let part = input.limit.min(size);
    if body.len() <= part {
        return Ok(vec![text_entry(&[body, &suffix[..]])]);
    }
    let marker = utf16(&format!("\n\n{ATTACHED_MARKER}"));
    // A footer already embedded at the end of the reply stays on the message.
    let mut lead = body;
    if suffix.is_empty() {
        if let Some((index, block)) = embedded_footer(body) {
            if block.len() <= FOOTER_MAX_CHARS {
                suffix = [&PARAGRAPH[..], block].concat();
                lead = trim_end(&body[..index]);
            }
        }
    }
    if lead.len() <= input.limit {
        // Every part carries the prefix; the reply's own leading one is not repeated.
        let prefixed = !prefix.is_empty() && starts_with_lower(lead, &prefix);
        let source = if prefixed {
            &lead[prefix.len().min(lead.len())..]
        } else {
            lead
        };
        if let Some(mut parts) = parts16(source, part, &prefix) {
            if parts.len() == 1 {
                return Ok(vec![text_entry(&[lead, &suffix[..]])]);
            }
            // JS appends the suffix to `parts.at(-1)`, which is undefined for no parts.
            let last = parts.pop().unwrap_or_else(|| utf16("undefined"));
            let mut entries: Vec<Entry> =
                parts.iter().map(|part| text_entry(&[&part[..]])).collect();
            entries.push(text_entry(&[&last[..], &suffix[..]]));
            return Ok(entries);
        }
    }
    let first = preview16(lead, part.min(PREVIEW_CHARS).saturating_sub(marker.len()));
    let whole = trim(&clean);
    let full = if whole.len() > DOCUMENT_MAX_CHARS {
        let note = utf16(TRUNCATED_NOTE);
        [preview16(whole, DOCUMENT_MAX_CHARS - note.len()), &note[..]].concat()
    } else {
        whole.to_vec()
    };
    let seed = match input.message_id {
        Some(id) if !id.is_empty() => id.to_owned(),
        _ => string(&content),
    };
    Ok(vec![
        text_entry(&[first, &marker[..], &suffix[..]]),
        Entry::Document {
            filename: document_name(&seed),
            mimetype: DOCUMENT_MIMETYPE,
            text: string(&full),
        },
    ])
}

fn text_entry(pieces: &[&[u16]]) -> Entry {
    Entry::Text(string(&pieces.concat()))
}

fn preview16(text: &[u16], limit: usize) -> &[u16] {
    if text.len() <= limit {
        return text;
    }
    let end = safe_end(text, limit);
    // Math.floor(end * (1 - 0.25)): boundaries count only in the last quarter.
    let floor = end * 3 / 4;
    let after_floor = |at: &usize| *at >= floor && *at > 0;
    let cut = if let Some(paragraph) = last_index_of(text, &PARAGRAPH, end).filter(after_floor) {
        paragraph
    } else if let Some(line) = last_index_of(text, &[LF], end).filter(after_floor) {
        line
    } else if let Some(sentence) = (floor + 1..text.len().min(end + 1))
        .rev()
        .find(|&at| sentence_end(text, floor, at))
    {
        sentence
    } else {
        (floor.max(1)..=end)
            .rev()
            .find(|&at| text[at] == b' ' as u16 || text[at] == b'\t' as u16)
            .unwrap_or(end)
    };
    let kept = trim_end(&text[..cut.max(1)]);
    if kept.is_empty() {
        &text[..end]
    } else {
        kept
    }
}

/// `/[.!?…。！？]["'”’)\]]*(?=\s)/u` ends at `at` with the match inside `text[floor..]`.
fn sentence_end(text: &[u16], floor: usize, at: usize) -> bool {
    if !is_space(text[at]) {
        return false;
    }
    let mut start = at;
    while start > floor && SENTENCE_CLOSERS.contains(&text[start - 1]) {
        start -= 1;
    }
    start > floor && SENTENCE_PUNCTUATION.contains(&text[start - 1])
}

/// Largest end <= `end` that splits neither a surrogate pair nor a grapheme
/// cluster, segmenting from the start of the line holding `end`; only a first
/// grapheme longer than `end` is hard cut (surrogate-safe).
fn safe_end(text: &[u16], end: usize) -> usize {
    if end >= text.len() {
        return text.len();
    }
    let mut safe = end;
    let start = if end > 0 {
        last_index_of(text, &[LF], end - 1).map_or(0, |at| at + 1)
    } else {
        0
    };
    let window = string(&text[start..text.len().min(end + 128)]);
    let mut boundary = start;
    let mut index = start;
    for grapheme in window.graphemes(true) {
        if index > end {
            break;
        }
        boundary = index;
        index += grapheme.encode_utf16().count();
    }
    if boundary > 0 {
        safe = boundary;
    }
    if safe > 0 && (0xdc00..=0xdfff).contains(&text[safe]) {
        safe -= 1;
    }
    safe
}

fn parts16(text: &[u16], size: usize, prefix: &[u16]) -> Option<Vec<Vec<u16>>> {
    let head = |index: usize, count: usize| {
        let mut head = Vec::new();
        if !prefix.is_empty() {
            head.extend_from_slice(prefix);
            head.push(b' ' as u16);
        }
        head.extend(format!("({index}/{count})").encode_utf16());
        head
    };
    let room = size as i64 - head(MAX_PARTS, MAX_PARTS).len() as i64 - 1;
    if 2 * room < size as i64 {
        return None;
    }
    let room = room as usize;
    let mut parts = Vec::new();
    let mut rest = trim(text);
    while !rest.is_empty() {
        if parts.len() == MAX_PARTS {
            return None;
        }
        let part = preview16(rest, room);
        rest = trim_start(&rest[part.len()..]);
        parts.push(part);
    }
    let count = parts.len();
    Some(
        parts
            .iter()
            .enumerate()
            .map(|(index, part)| [&head(index + 1, count)[..], &[LF][..], *part].concat())
            .collect(),
    )
}

/// The trailing "—\n*Needs you here (n)*" block (one to four lines) of the trimmed text.
fn needs_you_block(text: &[u16]) -> Option<&[u16]> {
    let text = trim(text);
    let block = &text[last_index_of(text, &PARAGRAPH, text.len())? + 2..];
    let lines: Vec<&[u16]> = block.split(|unit| *unit == LF).collect();
    if !(3..=6).contains(&lines.len()) || lines[0] != utf16("—") {
        return None;
    }
    let count = lines[1]
        .strip_prefix(&utf16("*Needs you here (")[..])
        .and_then(|rest| rest.strip_suffix(&utf16(")*")[..]))?;
    let numbered = count
        .first()
        .is_some_and(|unit| (0x31..=0x39).contains(unit))
        && count.iter().all(|unit| (0x30..=0x39).contains(unit));
    (numbered && lines[2..].iter().all(|line| !line.is_empty())).then_some(block)
}

/// The "—\n*This thread*" block (one to five state lines) ending the text
/// exactly; trailing whitespace hides it, as in JS.
fn work_block(text: &[u16]) -> Option<&[u16]> {
    let block = &text[last_index_of(text, &PARAGRAPH, text.len())? + 2..];
    let lines: Vec<&[u16]> = block.split(|unit| *unit == LF).collect();
    let state_line = |line: &&[u16]| {
        WORK_STATES.iter().any(|state| {
            line.strip_prefix(&utf16(&format!("{state} · "))[..])
                .is_some_and(|rest| {
                    (1..=140).contains(&char::decode_utf16(rest.iter().copied()).count())
                })
        })
    };
    (lines.len() >= 3
        && lines.len() <= 7
        && lines[0] == utf16("—")
        && lines[1] == utf16("*This thread*")
        && lines[2..].iter().all(state_line))
    .then_some(block)
}

/// A footer embedded after the body's last paragraph break: a "dbg: " (or
/// layer) block of up to five lines, or provider lines over a "q: … help:/help" line.
fn embedded_footer(body: &[u16]) -> Option<(usize, &[u16])> {
    let index = last_index_of(body, &PARAGRAPH, body.len())?;
    let block = &body[index + 2..];
    let lines: Vec<&[u16]> = block.split(|unit| *unit == LF).collect();
    let layer = EMBEDDED_HEADERS
        .iter()
        .any(|header| block.starts_with(&utf16(header)))
        && lines.len() <= 5
        && lines[1..].iter().all(|line| !line.is_empty());
    let (last, providers) = lines.split_last()?;
    let quota = lines.len() <= 3
        && providers.iter().all(|line| provider_line(line, false))
        && queue_line(last, false)
        && ends_with_ascii(last, "help:/help", false);
    (layer || quota).then_some((index, block))
}

fn strip16(text: &[u16]) -> Vec<u16> {
    let mut len = text.len();
    for _ in 0..8 {
        match strip_start(&text[..len]) {
            Some(start) => len = start,
            None => break,
        }
    }
    trim(&text[..len]).to_vec()
}

/// Start of the trailing debug footer match: a layer or "dbg:" line, up to two
/// provider lines and an optional queue line, or (without a header) provider
/// lines over a queue line ending in "help:/help". Case-insensitive (ASCII).
/// Either form starts at a line break, so its first line is never the text's
/// first line; the header-less form then keeps one provider line fewer.
fn strip_start(text: &[u16]) -> Option<usize> {
    let end = trim_end(text).len();
    if end == 0 {
        return None;
    }
    let line_at = |line_end: usize| {
        let start = last_index_of(&text[..line_end], &[LF], line_end).map_or(0, |at| at + 1);
        (start, line_end)
    };
    let above = |(start, _): (usize, usize)| (start > 0).then(|| line_at(start - 1));
    let line = move |(start, end): (usize, usize)| &text[start..end];
    let last = line_at(end);
    let queue = queue_line(line(last), true);
    // Line starts from the bottom: the queue line, then up to two provider lines.
    let mut starts = if queue { vec![last.0] } else { Vec::new() };
    let mut next = if queue { above(last) } else { Some(last) };
    while starts.len() < usize::from(queue) + 2 {
        let Some(row) = next.filter(|row| provider_line(line(*row), true)) else {
            break;
        };
        starts.push(row.0);
        next = above(row);
    }
    let header = next.filter(|row| {
        row.0 > 0
            && STRIP_HEADERS
                .iter()
                .any(|header| starts_with_ascii(line(*row), header, true))
    });
    let first = match header {
        Some(row) => row.0,
        None if queue && ends_with_ascii(line(last), "help:/help", true) => {
            starts.into_iter().rev().find(|start| *start > 0)?
        }
        None => return None,
    };
    let mut start = first - 1;
    while start > 0 && is_space(text[start - 1]) {
        start -= 1;
    }
    Some(start)
}

/// `(?:codex|claude)\b` at the line start.
fn provider_line(line: &[u16], ignore_case: bool) -> bool {
    ["codex", "claude"].iter().any(|name| {
        starts_with_ascii(line, name, ignore_case)
            && line.get(name.len()).is_none_or(|unit| {
                !(*unit < 0x80 && ((*unit as u8).is_ascii_alphanumeric() || *unit == b'_' as u16))
            })
    })
}

/// `(?:q|queue):` at the line start.
fn queue_line(line: &[u16], ignore_case: bool) -> bool {
    starts_with_ascii(line, "q:", ignore_case) || starts_with_ascii(line, "queue:", ignore_case)
}

fn starts_with_ascii(line: &[u16], pattern: &str, ignore_case: bool) -> bool {
    let pattern = utf16(pattern);
    line.len() >= pattern.len() && eq_ascii(&line[..pattern.len()], &pattern, ignore_case)
}

fn ends_with_ascii(line: &[u16], pattern: &str, ignore_case: bool) -> bool {
    let pattern = utf16(pattern);
    line.len() >= pattern.len()
        && eq_ascii(&line[line.len() - pattern.len()..], &pattern, ignore_case)
}

fn eq_ascii(left: &[u16], right: &[u16], ignore_case: bool) -> bool {
    let fold = |unit: u16| match unit {
        0x41..=0x5a if ignore_case => unit + 0x20,
        _ => unit,
    };
    left.iter().zip(right).all(|(a, b)| fold(*a) == fold(*b))
}

/// `oneLine`: line breaks as spaces, trimmed, the first 120 code units.
fn one_line(value: &str) -> String {
    let flat: String = value
        .chars()
        .map(|ch| if ch == '\r' || ch == '\n' { ' ' } else { ch })
        .collect();
    let units = utf16(trim_js(&flat));
    string(&units[..units.len().min(120)])
}

/// `postAuthorKind(...) === 'operator'`: the exported author, else the post label.
fn operator_post(name: &str, post_author: &str) -> bool {
    let author = trim_js(post_author).to_lowercase();
    if !author.is_empty() {
        return author == "operator";
    }
    matches!(name.to_lowercase().as_str(), "operator" | "system")
}

fn is_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => *byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

/// JS `Number(text)` for an already trimmed, non-empty string; `None` is NaN.
pub(crate) fn js_number(text: &str) -> Option<f64> {
    let bytes = text.as_bytes();
    if bytes.len() >= 2 && bytes[0] == b'0' {
        let radix = match bytes[1] {
            b'x' | b'X' => 16,
            b'o' | b'O' => 8,
            b'b' | b'B' => 2,
            _ => 0,
        };
        if radix != 0 {
            let digits = &text[2..];
            if digits.is_empty() {
                return None;
            }
            return digits.chars().try_fold(0.0_f64, |value, ch| {
                ch.to_digit(radix)
                    .map(|digit| value * radix as f64 + digit as f64)
            });
        }
    }
    let (negative, unsigned) = match bytes[0] {
        b'+' => (false, &text[1..]),
        b'-' => (true, &text[1..]),
        _ => (false, text),
    };
    if unsigned == "Infinity" {
        return Some(if negative {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        });
    }
    let (mantissa, exponent) = match unsigned.find(['e', 'E']) {
        Some(at) => (&unsigned[..at], Some(&unsigned[at + 1..])),
        None => (unsigned, None),
    };
    let (integer, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
    let exponent_ok = exponent.is_none_or(|exponent| {
        let exponent = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
        !exponent.is_empty() && digits(exponent)
    });
    if integer.is_empty() && fraction.is_empty()
        || !digits(integer)
        || !digits(fraction)
        || !exponent_ok
    {
        return None;
    }
    text.parse().ok()
}

/// JS `toLowerCase().startsWith(prefix.toLowerCase())`.
fn starts_with_lower(text: &[u16], prefix: &[u16]) -> bool {
    string(text)
        .to_lowercase()
        .starts_with(&string(prefix).to_lowercase())
}

/// JS `lastIndexOf(needle, from)`.
fn last_index_of(text: &[u16], needle: &[u16], from: usize) -> Option<usize> {
    let last = text.len().checked_sub(needle.len())?;
    (0..=from.min(last))
        .rev()
        .find(|&at| text[at..at + needle.len()] == *needle)
}

/// JS whitespace (`\s`, `trim()`): WhiteSpace and LineTerminator, U+FEFF
/// included, U+0085 not.
fn is_space_char(ch: char) -> bool {
    matches!(
        ch,
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

fn is_space(unit: u16) -> bool {
    char::from_u32(unit.into()).is_some_and(is_space_char)
}

fn trim(text: &[u16]) -> &[u16] {
    trim_end(trim_start(text))
}

fn trim_start(text: &[u16]) -> &[u16] {
    let start = text
        .iter()
        .position(|unit| !is_space(*unit))
        .unwrap_or(text.len());
    &text[start..]
}

fn trim_end(text: &[u16]) -> &[u16] {
    let end = text
        .iter()
        .rposition(|unit| !is_space(*unit))
        .map_or(0, |at| at + 1);
    &text[..end]
}

fn utf16(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

/// UTF-16 to a Rust string; a lone surrogate (only from a JS-style cut) becomes U+FFFD.
fn string(units: &[u16]) -> String {
    String::from_utf16_lossy(units)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    /// The part size of the pinned JS.
    const PINNED_PART: usize = 4_000;
    const FIXTURE: &str =
        include_str!("../../../../../checks/tests/contracts/whatsapp/v1/egress/relay.json");

    /// A fixture text: a literal, a list of parts, or `{"repeat": spec, "times": n}`.
    fn expand(spec: &Value) -> String {
        match spec {
            Value::String(text) => text.clone(),
            Value::Array(items) => items.iter().map(expand).collect(),
            Value::Object(rule) => {
                expand(&rule["repeat"]).repeat(rule["times"].as_u64().unwrap() as usize)
            }
            other => panic!("bad text spec {other}"),
        }
    }

    fn optional(value: &Value) -> Option<String> {
        (!value.is_null()).then(|| expand(value))
    }

    /// Long strings are compared by SHA-256, length and their ends, like the generator stores them.
    fn encode(text: &str) -> Value {
        let len = text.encode_utf16().count();
        if len <= 2000 {
            return Value::String(text.to_owned());
        }
        let digest: String = Sha256::digest(text.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let chars: Vec<char> = text.chars().collect();
        json!({
            "sha256": digest,
            "len": len,
            "head": chars[..40].iter().collect::<String>(),
            "tail": chars[chars.len() - 40..].iter().collect::<String>(),
        })
    }

    fn encode_entries(entries: &[Entry]) -> Value {
        Value::Array(
            entries
                .iter()
                .map(|entry| match entry {
                    Entry::Text(text) => encode(text),
                    Entry::Document { filename, mimetype, text } => {
                        json!({"document": {"filename": filename, "mimetype": mimetype, "text": encode(text)}})
                    }
                })
                .collect(),
        )
    }

    fn delivery(name: &str) -> Delivery {
        match name {
            "final" => Delivery::Final,
            "timer_reply" => Delivery::TimerReply,
            "progress" => Delivery::Progress,
            "router_update" => Delivery::RouterUpdate,
            other => panic!("unknown delivery {other}"),
        }
    }

    /// Chunks plus the Needs-you part index, as the generator records them.
    fn run_chunks(
        case: &Value,
        text: &str,
        delivery: Delivery,
        needs_you_text: &str,
    ) -> (Value, Value) {
        let limit = reply_limit(case["maxReplyChars"].as_str(), case["env"].as_str());
        let footer = optional(&case["footer"]);
        let message_id = case["messageId"].as_str();
        let reply_prefix = expand(&case["replyPrefix"]);
        let input = ChunkInput {
            text,
            delivery,
            reply_prefix: &reply_prefix,
            limit,
            strip_footer: case["formatter"].as_bool().unwrap(),
            footer: footer.as_deref(),
            message_id,
        };
        match chunks_of(&input, PINNED_PART) {
            Ok(entries) => {
                let part = match needs_you_part(&entries, needs_you_text) {
                    None => Value::Null,
                    Some(None) => json!(-1),
                    Some(Some(index)) => json!(index),
                };
                (encode_entries(&entries), part)
            }
            Err(error) => (json!({"error": error.to_string()}), Value::Null),
        }
    }

    fn actual(case: &Value) -> Value {
        match case["fn"].as_str().unwrap() {
            "limit" => json!(reply_limit(case["config"].as_str(), case["env"].as_str())),
            "header" => json!(header(
                &expand(&case["label"]),
                case["timerId"].as_str().unwrap()
            )),
            "delivery" => json!(delivery_type(
                &expand(&case["label"]),
                case["timerId"].as_str().unwrap(),
                case["postAuthor"].as_str().unwrap(),
            )
            .as_str()),
            "preview" => encode(&preview(
                &expand(&case["text"]),
                case["limit"].as_u64().unwrap() as usize,
            )),
            "parts" => match parts(
                &expand(&case["text"]),
                case["size"].as_u64().unwrap() as usize,
                case["prefix"].as_str().unwrap(),
            ) {
                Some(parts) => Value::Array(parts.iter().map(|part| encode(part)).collect()),
                None => Value::Null,
            },
            "document_name" => json!(document_name(case["seed"].as_str().unwrap())),
            "strip" => encode(&strip_debug_footer(&expand(&case["text"]))),
            "chunks" => {
                let text = expand(&case["text"]);
                let (entries, part) = run_chunks(
                    case,
                    &text,
                    delivery(case["deliveryType"].as_str().unwrap()),
                    &text,
                );
                json!({"entries": entries, "needsYouPart": part})
            }
            "timer" => {
                let parent = expand(&case["parentText"]);
                let answer = expand(&case["answerText"]);
                let label = timer_label(&parent);
                let timer_id = case["timerId"].as_str().unwrap();
                let header = header(label, timer_id);
                let delivery = delivery_type(label, timer_id, case["postAuthor"].as_str().unwrap());
                let text = timer_text(&header, &answer);
                let (entries, part) = run_chunks(case, &text, delivery, &answer);
                json!({
                    "label": encode(label),
                    "header": header,
                    "deliveryType": delivery.as_str(),
                    "text": encode(&text),
                    "entries": entries,
                    "needsYouPart": part,
                })
            }
            other => panic!("unknown case fn {other}"),
        }
    }

    #[test]
    fn matches_pinned_v1_relay_text_stage() {
        let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
        let cases = fixture["cases"].as_array().unwrap();
        assert!(cases.len() >= 80, "fixture has {} cases", cases.len());
        let failures: Vec<String> = cases
            .iter()
            .filter_map(|case| {
                let actual = actual(case);
                (actual != case["expect"]).then(|| {
                    format!(
                        "{}:\n  expected {}\n  actual   {}",
                        case["name"], case["expect"], actual
                    )
                })
            })
            .collect();
        assert!(
            failures.is_empty(),
            "{} of {} cases differ:\n{}",
            failures.len(),
            cases.len(),
            failures.join("\n")
        );
    }

    /// Every character of a reply arrives: in one message, or above the limit
    /// in the document.
    #[test]
    fn a_reply_is_one_message_or_a_document() {
        let send = |text: &str| {
            chunks(&ChunkInput {
                text,
                delivery: Delivery::Final,
                reply_prefix: "",
                limit: reply_limit(None, None),
                strip_footer: true,
                footer: Some("dbg: fixture"),
                message_id: None,
            })
            .unwrap()
        };
        let one = |text: &str| vec![Entry::Text(format!("{text}\n\ndbg: fixture"))];
        // One, two and more UTF-16 units, and a sign of several characters.
        for sign in ["x", "ü", "語", "🧠", "👨‍👩‍👧‍👦"] {
            let units = sign.encode_utf16().count();
            let fits = sign.repeat(PART_CHARS / units);
            for text in [sign, &sign.repeat(4_001 / units), &fits] {
                assert_eq!(send(text), one(text), "{sign}");
            }
            let long = format!("{fits}{sign}");
            let entries = send(&long);
            let [Entry::Text(first), Entry::Document { text, .. }] = &entries[..] else {
                panic!("{sign}: {} entries", entries.len());
            };
            assert_eq!(text, &long);
            let end = format!("\n\n{ATTACHED_MARKER}\n\ndbg: fixture");
            let shown = first.strip_suffix(&end).unwrap();
            assert!(shown.encode_utf16().count() <= PREVIEW_CHARS);
            assert_eq!(shown.len() % sign.len(), 0, "{sign} was cut");
            assert!(long.starts_with(shown));
        }
    }

    #[test]
    fn delivery_strings_and_footer_error() {
        assert_eq!(Delivery::RouterUpdate.as_str(), "router_update");
        assert_eq!(FooterTooLarge.to_string(), "group_footer_too_large");
        assert_eq!(timer_label("Scheduled timer: \n Digest"), "Digest");
    }
}
