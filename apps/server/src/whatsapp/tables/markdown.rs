//! Find the Markdown tables of a reply and read their cells.
//!
//! The rules follow the web chat (`apps/ui/src/messages/rich_text.rs`): a line with a
//! pipe above a separator line starts a table, which ends at the first line
//! without a pipe or at the start of another block. A table between code
//! fences is code.

/// Characters within which emphasis and link labels must close.
const SPAN: usize = 1_000;
const TITLE_CHARS: usize = 80;
/// Cells of one table at most, the empty ones that fill short rows included:
/// more than any even table in the largest reply has.
const CELLS: usize = 20_000;
/// Tables of one reply at most.
const TABLES: usize = 100;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Align {
    Left,
    Center,
    Right,
}

/// A web address in a cell and the words shown for it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Link {
    pub label: String,
    pub url: String,
}

/// A cell without its Markdown; `<br>` is a line break.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Cell {
    pub text: String,
    pub links: Vec<Link>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Table {
    /// The lines of the reply it takes, end exclusive.
    pub start: usize,
    pub end: usize,
    /// Text before the header on the same line: the reply prefix when the
    /// reply begins with a table.
    pub lead: String,
    /// The heading, bold line or "…:" line above it.
    pub title: Option<String>,
    /// As wide as its widest row, so no cell is lost.
    pub header: Vec<Cell>,
    pub rows: Vec<Vec<Cell>>,
    pub align: Vec<Option<Align>>,
}

/// The tables of `text`; `scrub` is the chat's text scrub, applied to every
/// cell and title. No tables when one is too large or there are too many.
pub fn tables(text: &str, scrub: &dyn Fn(&str) -> String) -> Vec<Table> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut tables = Vec::new();
    let mut fence: Option<String> = None;
    let mut heading: Option<String> = None;
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index].trim();
        if let Some(open) = &fence {
            let mark = open.chars().next().unwrap_or('`');
            if line.len() >= open.len() && line.chars().all(|c| c == mark) {
                fence = None;
            }
            index += 1;
            continue;
        }
        // The reply prefix can stand before the first line's fence.
        let code = if index == 0 { line.find("```") } else { None };
        fence = fence_open(&line[code.unwrap_or(0)..]);
        if fence.is_none() {
            if let Some(table) = table(&lines, index, scrub) {
                let Some(mut table) = table else {
                    return Vec::new();
                };
                table.title = title_above(&lines[..index])
                    .map(|title| plain(&title, scrub))
                    .or_else(|| heading.clone())
                    .filter(|title| !title.is_empty());
                index = table.end;
                tables.push(table);
                if tables.len() > TABLES {
                    return Vec::new();
                }
                continue;
            }
            if let Some(title) = heading_text(line) {
                heading = Some(plain(title, scrub));
            }
        }
        index += 1;
    }
    tables
}

/// The marks that close the code block `line` opens.
fn fence_open(line: &str) -> Option<String> {
    let mark = line.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let run: String = line.chars().take_while(|c| *c == mark).collect();
    (run.len() >= 3 && !line[run.len()..].contains(&run)).then_some(run)
}

/// Whether `line` starts a quote, code block, heading or list, which ends a table.
fn other_block(line: &str) -> bool {
    let line = line.trim();
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    line.starts_with('>')
        || fence_open(line).is_some()
        || heading_text(line).is_some()
        || ["- ", "* ", "+ "].iter().any(|mark| line.starts_with(mark))
        || digits > 0 && [". ", ") "].iter().any(|m| line[digits..].starts_with(m))
}

/// The table whose header is line `start`; `Some(None)` when it is too large.
fn table(lines: &[&str], start: usize, scrub: &dyn Fn(&str) -> String) -> Option<Option<Table>> {
    let head = lines[start].trim();
    if !head.contains('|') || head.starts_with('>') {
        return None;
    }
    let separator = lines.get(start + 1)?.trim();
    let mut align = separator_cells(separator)?;
    let mut lead = String::new();
    let mut header = cells(head);
    if !head.starts_with('|') && separator.starts_with('|') && header.len() == align.len() + 1 {
        lead = header.remove(0);
    }
    if header.len().abs_diff(align.len()) > 1 {
        return None;
    }
    let mut end = start + 2;
    let mut rows = Vec::new();
    while end < lines.len() && lines[end].contains('|') && !other_block(lines[end]) {
        rows.push(cells(lines[end]));
        end += 1;
    }
    let width = rows.iter().map(Vec::len).max()?.max(header.len());
    if width * (rows.len() + 1) > CELLS {
        return Some(None);
    }
    let read = |row: Vec<String>| -> Vec<Cell> {
        let mut row: Vec<Cell> = row.iter().map(|raw| cell(raw, scrub)).collect();
        row.resize(width, Cell::default());
        row
    };
    align.resize(width, None);
    Some(Some(Table {
        start,
        end,
        lead,
        title: None,
        header: read(header),
        rows: rows.into_iter().map(read).collect(),
        align,
    }))
}

fn cells(row: &str) -> Vec<String> {
    let row = row.trim();
    let row = row.strip_prefix('|').unwrap_or(row);
    let row = match row.strip_suffix('|') {
        Some(rest) if !rest.ends_with('\\') => rest,
        _ => row,
    };
    let mut out = vec![String::new()];
    let mut chars = row.chars().peekable();
    // A lone backtick opens no code span.
    let mut ticks = row.matches('`').count();
    let mut code = false;
    while let Some(c) = chars.next() {
        let last = out.last_mut().expect("one cell");
        match c {
            '\\' if chars.peek() == Some(&'|') => {
                last.push('|');
                chars.next();
            }
            '\\' if !code && chars.peek() == Some(&'`') => {
                last.push_str("\\`");
                chars.next();
                ticks -= 1;
            }
            '`' => {
                ticks -= 1;
                code = !code && ticks > 0;
                last.push(c);
            }
            '|' if !code => out.push(String::new()),
            c => last.push(c),
        }
    }
    out.into_iter().map(|cell| cell.trim().to_owned()).collect()
}

fn separator_cells(line: &str) -> Option<Vec<Option<Align>>> {
    if !line.contains('|') || !line.chars().all(|c| "|:- \t".contains(c)) {
        return None;
    }
    cells(line)
        .iter()
        .map(|cell| {
            let dashes = cell.strip_prefix(':').unwrap_or(cell);
            let dashes = dashes.strip_suffix(':').unwrap_or(dashes);
            if dashes.is_empty() || dashes.chars().any(|c| c != '-') {
                return None;
            }
            Some(match (cell.starts_with(':'), cell.ends_with(':')) {
                (true, true) => Some(Align::Center),
                (true, false) => Some(Align::Left),
                (false, true) => Some(Align::Right),
                (false, false) => None,
            })
        })
        .collect()
}

fn heading_text(line: &str) -> Option<&str> {
    let level = line.bytes().take_while(|b| *b == b'#').count();
    let rest = line[level..].strip_prefix(' ')?;
    (1..=6)
        .contains(&level)
        .then(|| rest.trim().trim_end_matches('#').trim_end())
}

/// The title in the last filled line above a table: a heading, a bold line
/// or a short line that ends with a colon.
fn title_above(above: &[&str]) -> Option<String> {
    let line = above
        .iter()
        .rev()
        .map(|line| line.trim())
        .find(|line| !line.is_empty())?;
    if line.contains('|') || line.chars().count() > 2 * TITLE_CHARS {
        return None;
    }
    if let Some(title) = heading_text(line) {
        return Some(title.to_owned());
    }
    let bare = line.trim_end_matches(':');
    for mark in ["**", "__", "*"] {
        let inner = bare
            .strip_prefix(mark)
            .and_then(|rest| rest.strip_suffix(mark));
        if let Some(inner) = inner.filter(|inner| !inner.is_empty() && !inner.contains(mark)) {
            return Some(inner.trim_end_matches(':').to_owned());
        }
    }
    (line.ends_with(':') && line.chars().count() <= TITLE_CHARS).then(|| bare.to_owned())
}

/// A title's words on one line.
fn plain(raw: &str, scrub: &dyn Fn(&str) -> String) -> String {
    let text = cell(raw, scrub).text;
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The text of a reply is scrubbed more than once on its way, and Markdown can
/// hide what the scrub looks for: the raw cell is scrubbed until it stays the same, then
/// what is shown.
fn cell(raw: &str, scrub: &dyn Fn(&str) -> String) -> Cell {
    let mut raw = raw.to_owned();
    for _ in 0..4 {
        let next = scrub(&raw);
        if next == raw {
            break;
        }
        raw = next;
    }
    let mut out = Cell::default();
    inline(&raw, 0, &mut out);
    out.text = scrub(&out.text);
    for link in &mut out.links {
        link.label = scrub(&link.label);
        link.url = scrub(&link.url);
    }
    out.text = out
        .text
        .split('\n')
        .map(str::trim)
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned();
    out
}

fn web(url: &str) -> bool {
    ["https://", "http://", "mailto:"].iter().any(|scheme| {
        url.len() > scheme.len()
            && url.is_char_boundary(scheme.len())
            && url[..scheme.len()].eq_ignore_ascii_case(scheme)
    })
}

/// Append `raw` without its Markdown to `out`.
fn inline(raw: &str, depth: usize, out: &mut Cell) {
    let mut rest = raw;
    let mut before = ' ';
    while let Some(c) = rest.chars().next() {
        let taken = match c {
            '\\' => rest[1..]
                .chars()
                .next()
                .filter(char::is_ascii_punctuation)
                .map(|escaped| {
                    out.text.push(escaped);
                    2
                }),
            '`' => code_span(rest, out),
            '[' | '!' => link(rest, depth, out),
            '<' => angle(rest, out),
            '&' => entity(rest, out),
            '*' | '_' | '~' if depth < 4 => emphasis(rest, before, depth, out),
            'h' | 'H' if !before.is_alphanumeric() => bare_url(rest, out),
            _ => None,
        };
        let taken = taken.unwrap_or_else(|| {
            out.text.push(c);
            c.len_utf8()
        });
        before = rest[..taken].chars().next_back().unwrap_or(c);
        rest = &rest[taken..];
    }
}

fn code_span(rest: &str, out: &mut Cell) -> Option<usize> {
    let run = rest.bytes().take_while(|b| *b == b'`').count();
    let marks = &rest[..run];
    let Some(end) = rest[run..].find(marks) else {
        out.text.push_str(marks);
        return Some(run);
    };
    out.text.push_str(rest[run..run + end].trim());
    Some(run + end + run)
}

/// The first [`SPAN`] characters: how far a closing mark is looked for.
fn near(text: &str) -> &str {
    let end = text.char_indices().nth(SPAN);
    &text[..end.map_or(text.len(), |(at, _)| at)]
}

/// `[label](target)` and `![label](target)`.
fn link(rest: &str, depth: usize, out: &mut Cell) -> Option<usize> {
    let open = if rest.starts_with("![") { 2 } else { 1 };
    if open == 1 && !rest.starts_with('[') {
        return None;
    }
    let middle = near(rest).find("](")?;
    let label = rest.get(open..middle)?;
    if label.contains(['[', ']']) || depth > 4 {
        return None;
    }
    let mut level = 0usize;
    let close = rest[middle + 2..]
        .char_indices()
        .take(4_096)
        .find_map(|(at, c)| {
            match c {
                '(' => level += 1,
                ')' if level == 0 => return Some(at),
                ')' => level -= 1,
                _ => {}
            }
            None
        })?;
    let target = rest[middle + 2..middle + 2 + close].trim();
    let url = match target.strip_prefix('<') {
        Some(inner) => inner.split('>').next()?,
        None => target.split_whitespace().next().unwrap_or(""),
    };
    let mut words = Cell::default();
    inline(label, depth + 1, &mut words);
    let words = words.text.trim();
    let shown = if words.is_empty() { url } else { words };
    out.text.push_str(shown);
    if web(url) {
        out.links.push(Link {
            label: shown.to_owned(),
            url: url.to_owned(),
        });
    }
    Some(middle + 2 + close + 1)
}

/// `<br>` and `<https://…>`.
fn angle(rest: &str, out: &mut Cell) -> Option<usize> {
    let end = rest.find('>')?;
    let inner = &rest[1..end];
    if inner
        .trim_end_matches('/')
        .trim()
        .eq_ignore_ascii_case("br")
    {
        out.text.push('\n');
        return Some(end + 1);
    }
    if !web(inner) || inner.contains(char::is_whitespace) {
        return None;
    }
    push_url(inner, out);
    Some(end + 1)
}

fn push_url(url: &str, out: &mut Cell) {
    out.text.push_str(url);
    out.links.push(Link {
        label: url.to_owned(),
        url: url.to_owned(),
    });
}

fn bare_url(rest: &str, out: &mut Cell) -> Option<usize> {
    if !web(rest) || !rest[..4].eq_ignore_ascii_case("http") {
        return None;
    }
    let end = rest
        .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '`' | '*'))
        .unwrap_or(rest.len());
    let mut url = rest[..end].trim_end_matches(['.', ',', ';', ':', '!', '?', '\'']);
    if url.ends_with(')') && !url.contains('(') {
        url = url.trim_end_matches(')');
    }
    if !web(url) {
        return None;
    }
    push_url(url, out);
    Some(url.len())
}

fn entity(rest: &str, out: &mut Cell) -> Option<usize> {
    const ENTITIES: [(&str, &str); 7] = [
        ("&amp;", "&"),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&quot;", "\""),
        ("&#39;", "'"),
        ("&nbsp;", " "),
        ("&#124;", "|"),
    ];
    let (name, value) = ENTITIES.iter().find(|(name, _)| rest.starts_with(name))?;
    out.text.push_str(value);
    Some(name.len())
}

/// `**bold**`, `__bold__`, `~~struck~~`, `*bold*`, `_italic_` and `~struck~`,
/// never inside a word.
fn emphasis(rest: &str, before: char, depth: usize, out: &mut Cell) -> Option<usize> {
    let mark = rest.chars().next()?;
    let double = rest[1..].starts_with(mark);
    let run = if double { 2 } else { 1 };
    let body = &rest[run..];
    let outside = |c: char| !c.is_alphanumeric();
    if (mark == '_' || !double) && !outside(before)
        || body.starts_with(char::is_whitespace)
        || body.starts_with(mark)
    {
        return None;
    }
    let marks = &rest[..run];
    let end = near(body)
        .match_indices(marks)
        .map(|(at, _)| at)
        .find(|&at| {
            at > 0
                && !body[..at].ends_with(char::is_whitespace)
                && (double && mark != '_' || body[at + run..].chars().next().is_none_or(outside))
        })?;
    inline(&body[..end], depth + 1, out);
    Some(run + end + run)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Vec<Table> {
        tables(text, &|text| text.to_owned())
    }

    fn texts(row: &[Cell]) -> Vec<&str> {
        row.iter().map(|cell| cell.text.as_str()).collect()
    }

    #[test]
    fn reads_a_table_with_its_title_and_alignment() {
        let text = "## Fruit prices\n\n| Name | Price |\n|:-----|------:|\n| Äpfel | 1,50 |\n| Kirsch\\|e | 2 | extra |\n\nDone.";
        let found = read(text);
        assert_eq!(found.len(), 1);
        let table = &found[0];
        assert_eq!((table.start, table.end), (2, 6));
        assert_eq!(table.title.as_deref(), Some("Fruit prices"));
        assert_eq!(texts(&table.header), ["Name", "Price", ""]);
        assert_eq!(texts(&table.rows[1]), ["Kirsch|e", "2", "extra"]);
        assert_eq!(table.align, [Some(Align::Left), Some(Align::Right), None]);
    }

    #[test]
    fn titles_come_from_bold_and_colon_lines_and_the_last_heading() {
        let table = "\n| a | b |\n|---|---|\n| 1 | 2 |\n";
        for (above, title) in [
            ("**Open orders**", Some("Open orders")),
            ("*Open orders:*", Some("Open orders")),
            ("**Open orders**:", Some("Open orders")),
            ("Open `orders`:", Some("Open orders")),
            ("# Orders\nA sentence about them.", Some("Orders")),
            ("A sentence about them.", None),
            ("", None),
        ] {
            assert_eq!(
                read(&format!("{above}\n{table}"))[0].title.as_deref(),
                title,
                "{above}"
            );
        }
    }

    #[test]
    fn code_blocks_and_other_pipes_are_no_tables() {
        let table = "| a | b |\n|---|---|\n| 1 | 2 |";
        for text in [
            format!("```\n{table}\n```"),
            format!("```text\n{table}\n```\nafter"),
            format!("~~~\n{table}\n~~~"),
            format!("````\n```\n{table}\n```\n````"),
            format!("```\n{table}"),
            format!("Bot: ```markdown\n{table}\n```"),
            format!("```\nlast words```\n{table}\n```"),
            "a | b\n---\nc | d".to_owned(),
            "run a | b\nthen c | d".to_owned(),
            "| a | b |\n|---|---|\nno rows".to_owned(),
            "| a | b | c | d |\n|---|\n| 1 | 2 |".to_owned(),
            format!("> {}", table.replace('\n', "\n> ")),
        ] {
            assert_eq!(read(&text), vec![], "{text}");
        }
        assert_eq!(read(&format!("```\ncode\n```\n{table}")).len(), 1);
    }

    #[test]
    fn a_table_ends_where_another_block_begins() {
        for next in [
            "> keep | this",
            "- a | b",
            "1. a | b",
            "## a | b",
            "```",
            "end",
        ] {
            let text = format!("| a | b |\n|---|---|\n| 1 | 2 |\n{next}");
            assert_eq!(read(&text)[0].end, 3, "{next}");
        }
        assert_eq!(read("a | b\n---|---\n1 | 2\n- keep | this")[0].end, 3);
        let ticks = read("| a | b |\n|---|---|\n| \\`x | y\\` |");
        assert_eq!(texts(&ticks[0].rows[0]), ["`x", "y`"]);
        assert_eq!(read(&"|a|\n|-|\n|x|\n\n".repeat(1_400)), vec![]);
    }

    #[test]
    fn a_table_that_padding_would_blow_up_stays_text() {
        let text = format!("|a|b\n|-|-\n{}{}", "|x\n".repeat(5_000), "|".repeat(17_000));
        assert_eq!(read(&text), vec![]);
    }

    #[test]
    fn a_reply_prefix_before_the_header_is_kept_as_text() {
        let found = read("Bot: | a | b |\n|---|---|\n| 1 | 2 |");
        assert_eq!(found[0].lead, "Bot:");
        assert_eq!(texts(&found[0].header), ["a", "b"]);
        assert_eq!(read("a | b\n---|---\n1 | 2")[0].lead, "");
    }

    #[test]
    fn cells_lose_their_markdown_and_keep_their_links() {
        for (raw, text) in [
            ("**bold** and *it* _x_ ~~no~~", "bold and it x no"),
            ("snake_case_name 2*3*4", "snake_case_name 2*3*4"),
            ("`a*b*c`", "a*b*c"),
            ("one<br>two<br/>three", "one\ntwo\nthree"),
            ("\\*star\\* &amp; &lt;x&gt;", "*star* & <x>"),
            ("a ** b", "a ** b"),
            ("***", "***"),
            ("**Straße** İzmir", "Straße İzmir"),
            ("[x](notes.md)", "x"),
            (
                "Vorsicht!é ![Bild](https://example.org/b.png)",
                "Vorsicht!é Bild",
            ),
        ] {
            assert_eq!(cell(raw, &str::to_owned).text, text, "{raw}");
        }
        let linked = cell(
            "See [**Docs**](https://example.org/a_(b)) or https://example.org/c.",
            &str::to_owned,
        );
        assert_eq!(linked.text, "See Docs or https://example.org/c.");
        assert_eq!(
            linked.links,
            [
                Link {
                    label: "Docs".into(),
                    url: "https://example.org/a_(b)".into()
                },
                Link {
                    label: "https://example.org/c".into(),
                    url: "https://example.org/c".into()
                },
            ]
        );
    }

    #[test]
    fn hostile_text_stays_fast() {
        let started = std::time::Instant::now();
        for piece in [
            "*", "_a ", "[", "`", "<", "| ", "**a ", "[a](", "~a", "` `` ",
        ] {
            let cell = piece.repeat(32 * 1024 / piece.len());
            read(&format!("| a | b |\n|---|---|\n| {cell} | x |"));
        }
        assert!(started.elapsed().as_secs() < 20);
    }
}
