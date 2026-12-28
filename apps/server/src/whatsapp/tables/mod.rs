//! Tables of a reply as pictures and an Excel file.
//!
//! WhatsApp cannot show a Markdown table. [`convert`] takes every table
//! outside code blocks out of a reply and draws it ([`picture`]); all tables
//! go into one workbook ([`workbook`]). It is plain computation: no model, network
//! or browser, and the same text gives the same bytes. When it gives up, the
//! caller sends the text unchanged.

mod font;
mod markdown;
mod number;
mod picture;
mod workbook;

use markdown::{Link, Table};
use std::time::{Duration, Instant};

pub const PNG: &str = "image/png";
pub const XLSX: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";
/// Pictures of one reply at most.
const PICTURES: usize = 6;
/// Links listed under one table at most.
const LINKS: usize = 10;
const NAME_CHARS: usize = 50;
/// A reply waits no longer than this for its tables.
pub const TIME: Duration = Duration::from_secs(3);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct File {
    pub filename: String,
    pub media_type: &'static str,
    pub bytes: Vec<u8>,
}

/// The reply without its tables, and the files that carry them: the pictures
/// in reading order, then the workbook.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Converted {
    pub text: String,
    pub files: Vec<File>,
    /// The tables as they were written.
    pub source: String,
}

/// Convert the tables of `text` into at most `room` files; `scrub` is the
/// chat's text scrub. `None` without a table, without room, or after `time`.
pub fn convert(
    text: &str,
    room: usize,
    time: Duration,
    scrub: &dyn Fn(&str) -> String,
) -> Option<Converted> {
    let deadline = Instant::now() + time;
    if room == 0 || !text.contains('|') {
        return None;
    }
    let tables = markdown::tables(text, scrub);
    if tables.is_empty() || Instant::now() > deadline {
        return None;
    }
    let tables: Vec<_> = tables
        .into_iter()
        .map(|table| {
            let headers: Vec<&str> = table.header.iter().map(|cell| &*cell.text).collect();
            let columns =
                number::columns(&headers, table.rows.len(), headers.len(), |row, column| {
                    &table.rows[row][column].text
                });
            (table, columns)
        })
        .collect();
    let mut files: Vec<File> = Vec::new();
    let mut drawn = Vec::with_capacity(tables.len());
    for (table, columns) in &tables {
        let left = PICTURES.min(room - 1) - files.len();
        let pictures = (left > 0)
            .then(|| picture::draw(table, columns, table.title.as_deref(), left))
            .flatten();
        if Instant::now() > deadline {
            return None;
        }
        drawn.push(pictures.is_some());
        for bytes in pictures.into_iter().flatten() {
            let filename = filename(table.title.as_deref(), "png", &files);
            files.push(File {
                filename,
                media_type: PNG,
                bytes,
            });
        }
    }
    let title = tables.iter().find_map(|(table, _)| table.title.as_deref());
    files.push(File {
        filename: filename(title, "xlsx", &files),
        media_type: XLSX,
        bytes: workbook::write(&tables)?,
    });
    if Instant::now() > deadline {
        return None;
    }
    let tables: Vec<Table> = tables.into_iter().map(|(table, _)| table).collect();
    let lines: Vec<&str> = text.split('\n').collect();
    let source: Vec<String> = tables
        .iter()
        .map(|table| lines[table.start..table.end].join("\n"))
        .collect();
    Some(Converted {
        text: replaced(text, &tables, &drawn),
        files,
        source: source.join("\n\n"),
    })
}

/// `<title>.<extension>`, numbered when `files` has that name.
fn filename(title: Option<&str>, extension: &str, files: &[File]) -> String {
    let words: String = title
        .unwrap_or_default()
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*' | '[' | ']' => ' ',
            c if c.is_control() || matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}') => ' ',
            c => c,
        })
        .collect();
    let words = words.split_whitespace().collect::<Vec<_>>().join(" ");
    let words: String = words
        .trim_matches(['.', ' '])
        .chars()
        .take(NAME_CHARS)
        .collect();
    let base = match words.trim_end_matches(['.', ' ']) {
        "" => "Table",
        words => words,
    };
    let mut name = format!("{base}.{extension}");
    let mut copy = 2;
    while files.iter().any(|file| file.filename == name) {
        name = format!("{base} {copy}.{extension}");
        copy += 1;
    }
    name
}

/// `text` with each table replaced by a line that names its files, and its links.
fn replaced(text: &str, tables: &[Table], drawn: &[bool]) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out: Vec<String> = Vec::new();
    let mut at = 0;
    for (index, (table, drawn)) in tables.iter().zip(drawn).enumerate() {
        out.extend(lines[at..table.start].iter().map(|line| (*line).to_owned()));
        if !table.lead.is_empty() {
            out.push(table.lead.clone());
        }
        let number = match tables.len() {
            1 => String::new(),
            _ => format!(" {}", index + 1),
        };
        out.push(if *drawn {
            format!("📊 Table{number}: picture and Excel file")
        } else {
            format!("📊 Table{number}: Excel file only, no picture (too large or not drawable)")
        });
        out.extend(links(table));
        at = table.end;
        if lines.get(at).is_some_and(|line| !line.trim().is_empty()) {
            out.push(String::new());
        }
    }
    out.extend(lines[at..].iter().map(|line| (*line).to_owned()));
    out.join("\n")
}

/// A link in a picture cannot be tapped, so the text lists them.
fn links(table: &Table) -> Vec<String> {
    let mut found: Vec<(String, &str)> = Vec::new();
    for row in std::iter::once(&table.header).chain(&table.rows) {
        let first = row.first().map_or("", |cell| cell.text.as_str());
        for (column, Link { label, url }) in row
            .iter()
            .enumerate()
            .flat_map(|(column, cell)| cell.links.iter().map(move |link| (column, link)))
        {
            if found.iter().any(|(_, known)| known == url) {
                continue;
            }
            let bare = label == url;
            let name = match (column > 0 && !first.is_empty(), bare) {
                (true, true) => short(first),
                (true, false) => format!("{} · {}", short(first), short(label)),
                (false, true) => String::new(),
                (false, false) => short(label),
            };
            found.push((name, url));
        }
    }
    let more = found.len().saturating_sub(LINKS);
    let mut lines: Vec<String> = found
        .into_iter()
        .take(LINKS)
        .map(|(name, url)| match name.is_empty() {
            true => format!("• {url}"),
            false => format!("• {name}: {url}"),
        })
        .collect();
    if more > 0 {
        lines.push(format!("• {more} more links in the Excel file"));
    }
    lines
}

fn short(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(60) {
        Some((end, _)) => format!("{}…", line[..end].trim_end()),
        None => line,
    }
}

#[cfg(test)]
mod tests;
