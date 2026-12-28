//! Write the tables of a reply as one Excel workbook, one sheet per table.

use super::markdown::{Link, Table};
use super::number::{Columns, Number};
use std::fmt::Write as _;
use std::io::Write as _;

/// Excel's limit, in UTF-16 units.
const CELL_UNITS: usize = 32_767;
const HEAD: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n";
const MAIN: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const RELATIONS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const PACKAGE: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
const TYPES: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml";
/// The cell formats every workbook has: text, header, text that a formula
/// could begin with, and link. Number formats follow.
const STYLES: usize = 4;

pub fn write(tables: &[(Table, Columns)]) -> Option<Vec<u8>> {
    let mut cells = tables
        .iter()
        .flat_map(|(table, _)| table.rows.iter().chain([&table.header]).flatten());
    if !cells.all(|cell| fits(&cell.text)) {
        return None;
    }
    let names = names(tables);
    let mut formats: Vec<&str> = Vec::new();
    for number in tables
        .iter()
        .flat_map(|(_, columns)| columns.numbers.iter().flatten().flatten())
    {
        if !formats.contains(&number.format.as_str()) {
            formats.push(&number.format);
        }
    }
    let mut parts: Vec<(String, String)> = Vec::new();
    let mut types = format!(
        "{HEAD}<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\
         <Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>\
         <Default Extension=\"xml\" ContentType=\"application/xml\"/>\
         <Override PartName=\"/xl/workbook.xml\" ContentType=\"{TYPES}.sheet.main+xml\"/>\
         <Override PartName=\"/xl/styles.xml\" ContentType=\"{TYPES}.styles+xml\"/>"
    );
    let mut sheets = String::new();
    let mut relations = String::new();
    for (index, name) in names.iter().enumerate() {
        let n = index + 1;
        let _ = write!(
            types,
            "<Override PartName=\"/xl/worksheets/sheet{n}.xml\" ContentType=\"{TYPES}.worksheet+xml\"/>"
        );
        let _ = write!(
            sheets,
            "<sheet name=\"{}\" sheetId=\"{n}\" r:id=\"rId{n}\"/>",
            escape(name)
        );
        let _ = write!(
            relations,
            "<Relationship Id=\"rId{n}\" Type=\"{RELATIONS}/worksheet\" Target=\"worksheets/sheet{n}.xml\"/>"
        );
    }
    types.push_str("</Types>");
    let styles_id = names.len() + 1;
    parts.push(("[Content_Types].xml".into(), types));
    parts.push((
        "_rels/.rels".into(),
        format!(
            "{HEAD}<Relationships xmlns=\"{PACKAGE}\"><Relationship Id=\"rId1\" \
             Type=\"{RELATIONS}/officeDocument\" Target=\"xl/workbook.xml\"/></Relationships>"
        ),
    ));
    parts.push((
        "xl/workbook.xml".into(),
        format!(
            "{HEAD}<workbook xmlns=\"{MAIN}\" xmlns:r=\"{RELATIONS}\"><sheets>{sheets}</sheets></workbook>"
        ),
    ));
    parts.push((
        "xl/_rels/workbook.xml.rels".into(),
        format!(
            "{HEAD}<Relationships xmlns=\"{PACKAGE}\">{relations}<Relationship Id=\"rId{styles_id}\" \
             Type=\"{RELATIONS}/styles\" Target=\"styles.xml\"/></Relationships>"
        ),
    ));
    parts.push(("xl/styles.xml".into(), styles(&formats)));
    for (index, (table, columns)) in tables.iter().enumerate() {
        let (sheet, links) = sheet(table, columns, &formats);
        parts.push((format!("xl/worksheets/sheet{}.xml", index + 1), sheet));
        if let Some(links) = links {
            parts.push((
                format!("xl/worksheets/_rels/sheet{}.xml.rels", index + 1),
                links,
            ));
        }
    }
    zip(&parts)
}

/// `text` for XML: escaped, without characters XML refuses, and with Excel's
/// own `_x0041_` notation taken literally.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (at, c) in text.char_indices() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\n' | '\t' => out.push(c),
            c if c.is_control() || matches!(c, '\u{fffe}' | '\u{ffff}') => {}
            '_' if coded(&text.as_bytes()[at..]) => out.push_str("_x005F_"),
            c => out.push(c),
        }
    }
    out
}

fn coded(rest: &[u8]) -> bool {
    rest.len() >= 7
        && rest[1] == b'x'
        && rest[6] == b'_'
        && rest[2..6].iter().all(u8::is_ascii_hexdigit)
}

/// Sheet names: at most 31 UTF-16 units, no `[]:*?/\`, all different.
fn names(tables: &[(Table, Columns)]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for (index, (table, _)) in tables.iter().enumerate() {
        let title = table.title.as_deref().unwrap_or_default();
        let mut base: String = title
            .chars()
            .map(|c| match c {
                '[' | ']' | ':' | '*' | '?' | '/' | '\\' => ' ',
                '\u{fffe}' | '\u{ffff}' => ' ',
                c if c.is_control() => ' ',
                c => c,
            })
            .collect();
        base = base.split_whitespace().collect::<Vec<_>>().join(" ");
        base = base.trim_matches('\'').to_owned();
        if base.is_empty() || base.eq_ignore_ascii_case("history") {
            base = format!("Table {}", index + 1);
        }
        let mut name = cut(&base, 31);
        let mut copy = 2;
        while names
            .iter()
            .any(|n| n.to_lowercase() == name.to_lowercase())
        {
            name = format!("{} {copy}", cut(&base, 27));
            copy += 1;
        }
        names.push(name);
    }
    names
}

fn cut(text: &str, units: usize) -> String {
    let mut used = 0;
    let kept: String = text
        .chars()
        .take_while(|c| {
            used += c.len_utf16();
            used <= units
        })
        .collect();
    kept.trim_end().trim_end_matches('\'').to_owned()
}

fn styles(formats: &[&str]) -> String {
    let mut codes = String::new();
    let mut cells = String::new();
    for (index, format) in formats.iter().enumerate() {
        let id = if *format == "General" { 0 } else { 164 + index };
        let _ = write!(
            codes,
            "<numFmt numFmtId=\"{}\" formatCode=\"{}\"/>",
            164 + index,
            escape(format)
        );
        let _ = write!(
            cells,
            "<xf numFmtId=\"{id}\" fontId=\"0\" fillId=\"0\" borderId=\"0\" xfId=\"0\" \
             applyNumberFormat=\"1\" applyAlignment=\"1\"><alignment vertical=\"top\"/></xf>"
        );
    }
    let codes = if formats.is_empty() {
        String::new()
    } else {
        format!("<numFmts count=\"{}\">{codes}</numFmts>", formats.len())
    };
    let font =
        "<sz val=\"11\"/><color rgb=\"FF000000\"/><name val=\"Calibri\"/><family val=\"2\"/>";
    let text = "applyAlignment=\"1\"><alignment vertical=\"top\" wrapText=\"1\"/></xf>";
    format!(
        "{HEAD}<styleSheet xmlns=\"{MAIN}\">{codes}\
         <fonts count=\"3\"><font>{font}</font><font><b/>{font}</font>\
         <font><u/><sz val=\"11\"/><color rgb=\"FF0563C1\"/><name val=\"Calibri\"/><family val=\"2\"/></font></fonts>\
         <fills count=\"3\"><fill><patternFill patternType=\"none\"/></fill>\
         <fill><patternFill patternType=\"gray125\"/></fill>\
         <fill><patternFill patternType=\"solid\"><fgColor rgb=\"FFE3EAF2\"/><bgColor indexed=\"64\"/></patternFill></fill></fills>\
         <borders count=\"1\"><border><left/><right/><top/><bottom/><diagonal/></border></borders>\
         <cellStyleXfs count=\"1\"><xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\"/></cellStyleXfs>\
         <cellXfs count=\"{}\">\
         <xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\" xfId=\"0\" {text}\
         <xf numFmtId=\"0\" fontId=\"1\" fillId=\"2\" borderId=\"0\" xfId=\"0\" applyFont=\"1\" applyFill=\"1\" {text}\
         <xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\" xfId=\"0\" quotePrefix=\"1\" {text}\
         <xf numFmtId=\"0\" fontId=\"2\" fillId=\"0\" borderId=\"0\" xfId=\"0\" applyFont=\"1\" {text}\
         {cells}</cellXfs>\
         <cellStyles count=\"1\"><cellStyle name=\"Normal\" xfId=\"0\" builtinId=\"0\"/></cellStyles></styleSheet>",
        STYLES + formats.len()
    )
}

fn column_name(mut column: usize) -> String {
    let mut name = String::new();
    loop {
        name.insert(0, char::from(b'A' + (column % 26) as u8));
        if column < 26 {
            return name;
        }
        column = column / 26 - 1;
    }
}

fn fits(text: &str) -> bool {
    text.encode_utf16().count() <= CELL_UNITS
}

/// The text of a cell: with several links, their addresses follow it if they fit.
fn cell_text(text: &str, links: &[Link]) -> String {
    let mut long = text.to_owned();
    if links.len() > 1 {
        for link in links.iter().filter(|link| link.label != link.url) {
            let _ = write!(long, "\n{}: {}", link.label, link.url);
        }
    }
    if fits(&long) {
        long
    } else {
        text.to_owned()
    }
}

fn sheet(table: &Table, columns: &Columns, formats: &[&str]) -> (String, Option<String>) {
    let width = table.header.len();
    let mut widest = vec![8usize; width];
    let mut data = String::new();
    let mut hyperlinks = String::new();
    let mut relations = String::new();
    let mut count = 0;
    for (index, row) in std::iter::once(&table.header)
        .chain(&table.rows)
        .enumerate()
    {
        let _ = write!(data, "<row r=\"{}\">", index + 1);
        for (column, cell) in row.iter().enumerate() {
            let at = format!("{}{}", column_name(column), index + 1);
            let longest = cell.text.split('\n').map(|line| line.chars().count()).max();
            widest[column] = widest[column].max(longest.unwrap_or(0) + 2);
            let number: Option<&Number> = index
                .checked_sub(1)
                .and_then(|row| columns.numbers[row][column].as_ref());
            if let Some(number) = number {
                let format = formats.iter().position(|f| *f == number.format);
                let style = STYLES + format.unwrap_or(0);
                let _ = write!(
                    data,
                    "<c r=\"{at}\" s=\"{style}\"><v>{}</v></c>",
                    number.value
                );
                continue;
            }
            if cell.text.is_empty() && index > 0 {
                continue;
            }
            let link = match cell.links.as_slice() {
                [link] if link.url.len() <= 2_000 => Some(link),
                _ => None,
            };
            let style = match (index, link) {
                (0, _) => 1,
                (_, Some(_)) => 3,
                _ if cell.text.starts_with(['=', '+', '-', '@']) => 2,
                _ => 0,
            };
            let _ = write!(
                data,
                "<c r=\"{at}\" s=\"{style}\" t=\"inlineStr\"><is><t xml:space=\"preserve\">{}</t></is></c>",
                escape(&cell_text(&cell.text, &cell.links))
            );
            if let Some(link) = link {
                count += 1;
                let _ = write!(hyperlinks, "<hyperlink ref=\"{at}\" r:id=\"rId{count}\"/>");
                let _ = write!(
                    relations,
                    "<Relationship Id=\"rId{count}\" Type=\"{RELATIONS}/hyperlink\" \
                     Target=\"{}\" TargetMode=\"External\"/>",
                    escape(&address(&link.url))
                );
            }
        }
        data.push_str("</row>");
    }
    let mut cols = String::new();
    for (index, widest) in widest.iter().enumerate() {
        let n = index + 1;
        let wide = (*widest).min(60);
        let _ = write!(
            cols,
            "<col min=\"{n}\" max=\"{n}\" width=\"{wide}\" customWidth=\"1\"/>"
        );
    }
    if !hyperlinks.is_empty() {
        hyperlinks = format!("<hyperlinks>{hyperlinks}</hyperlinks>");
    }
    let sheet = format!(
        "{HEAD}<worksheet xmlns=\"{MAIN}\" xmlns:r=\"{RELATIONS}\"><sheetViews><sheetView workbookViewId=\"0\">\
         <pane ySplit=\"1\" topLeftCell=\"A2\" activePane=\"bottomLeft\" state=\"frozen\"/></sheetView></sheetViews>\
         <cols>{cols}</cols><sheetData>{data}</sheetData>{hyperlinks}</worksheet>"
    );
    let relations = (count > 0)
        .then(|| format!("{HEAD}<Relationships xmlns=\"{PACKAGE}\">{relations}</Relationships>"));
    (sheet, relations)
}

/// `url` as a relation target: only characters a URI allows, others encoded.
/// Excel reports a damaged file for anything else.
fn address(url: &str) -> String {
    let mut out = String::with_capacity(url.len());
    let bytes = url.as_bytes();
    for (at, byte) in bytes.iter().enumerate() {
        let escaped = *byte == b'%'
            && bytes
                .get(at + 1..at + 3)
                .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit));
        if byte.is_ascii_alphanumeric() || b"-._~:/?#@!$&'()*+,;=".contains(byte) || escaped {
            out.push(char::from(*byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// A ZIP archive with fixed dates: the same parts give the same bytes.
fn zip(parts: &[(String, String)]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut directory = Vec::new();
    for (name, text) in parts {
        let mut crc = flate2::Crc::new();
        crc.update(text.as_bytes());
        let mut packed =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::new(6));
        packed.write_all(text.as_bytes()).ok()?;
        let packed = packed.finish().ok()?;
        // Version 2.0, UTF-8 names, deflate, 1980-01-01 00:00.
        let mut shared = Vec::with_capacity(26);
        for value in [20u16, 1 << 11, 8, 0, 0x21] {
            shared.extend(value.to_le_bytes());
        }
        shared.extend(crc.sum().to_le_bytes());
        shared.extend(u32::try_from(packed.len()).ok()?.to_le_bytes());
        shared.extend(u32::try_from(text.len()).ok()?.to_le_bytes());
        shared.extend(u16::try_from(name.len()).ok()?.to_le_bytes());
        shared.extend([0; 2]);
        let offset = u32::try_from(out.len()).ok()?;
        out.extend(b"PK\x03\x04");
        out.extend(&shared);
        out.extend(name.as_bytes());
        out.extend(packed);
        directory.extend(b"PK\x01\x02");
        directory.extend(20u16.to_le_bytes());
        directory.extend(&shared);
        directory.extend([0; 10]);
        directory.extend(offset.to_le_bytes());
        directory.extend(name.as_bytes());
    }
    let start = u32::try_from(out.len()).ok()?;
    let count = u16::try_from(parts.len()).ok()?.to_le_bytes();
    out.extend(&directory);
    out.extend(b"PK\x05\x06\0\0\0\0");
    out.extend(count);
    out.extend(count);
    out.extend(u32::try_from(directory.len()).ok()?.to_le_bytes());
    out.extend(start.to_le_bytes());
    out.extend([0; 2]);
    Some(out)
}
