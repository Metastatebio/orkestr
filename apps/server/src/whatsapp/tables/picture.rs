//! Draw a table as one or more PNG pictures.
//!
//! A picture is at most [`MAX_WIDTH`] by about [`MAX_HEIGHT`] pixels, the size
//! WhatsApp shows without shrinking it. More rows continue in a further
//! picture under the same header; columns that do not fit continue there too,
//! next to the first column.

use super::font::{Font, Glyph, FONT};
use super::markdown::{Align, Table};
use super::number::Columns;
use std::io::Write;

const MARGIN: i32 = 20;
const PAD_X: i32 = 16;
const PAD_Y: i32 = 10;
/// Width of the columns together: preferred, then at most.
const WIDTH: i32 = 1_160;
const MAX_WIDTH: i32 = 1_520;
const MAX_HEIGHT: i32 = 1_560;
/// A column never asks for more than this, nor insists on more than `WORD`.
const WIDE: i32 = 900;
const WORD: i32 = 340;
/// Lines of one row at most; a longer cell reads better in Excel.
const ROW_LINES: usize = 30;

// Palette: three grounds with sixteen steps each from ground to ink, the
// line colour, then the emoji.
const PLAIN: u8 = 0;
const HEADER: u8 = 16;
const STRIPE: u8 = 32;
const LINE: u8 = 48;
const PICTURES: u8 = 49;
const INK: [u8; 3] = [0x1b, 0x24, 0x30];
const GROUNDS: [[u8; 3]; 3] = [[0xff; 3], [0xe3, 0xea, 0xf2], [0xf6, 0xf8, 0xfa]];
const LINE_COLOUR: [u8; 3] = [0xcf, 0xd7, 0xe0];

type Lines = Vec<Vec<Glyph>>;

/// One picture before it is drawn: its columns and rows.
struct Page<'a> {
    layout: &'a Layout,
    rows: std::ops::Range<usize>,
}

/// Some columns of the table with their widths and wrapped cells.
struct Layout {
    widths: Vec<i32>,
    columns: Vec<usize>,
    header: Vec<Lines>,
    rows: Vec<Vec<Lines>>,
}

/// The pictures of `table`, or `None` when they would be more than `most`, a
/// row is too tall or too many characters have no glyph.
pub fn draw(
    table: &Table,
    columns: &Columns,
    title: Option<&str>,
    most: usize,
) -> Option<Vec<Vec<u8>>> {
    let font = FONT.as_ref()?;
    let layouts = layouts(font, table, columns)?;
    let mut pages = Vec::new();
    for layout in &layouts {
        let head = MARGIN * 3 + font.line_height() * 2 + height(font, &layout.header);
        let mut start = 0;
        while start < layout.rows.len() {
            let mut used = head;
            let mut end = start;
            while end < layout.rows.len() {
                if layout.rows[end].iter().any(|lines| lines.len() > ROW_LINES) {
                    return None;
                }
                used += height(font, &layout.rows[end]);
                if used > MAX_HEIGHT && end > start {
                    break;
                }
                end += 1;
            }
            pages.push(Page {
                layout,
                rows: start..end,
            });
            start = end;
            if pages.len() > most {
                return None;
            }
        }
    }
    let count = pages.len();
    let pictures = pages.iter().enumerate().map(|(index, page)| {
        let title = match (title, count) {
            (title, 1) => title.map(str::to_owned),
            (Some(title), _) => Some(format!("({}/{count}) {title}", index + 1)),
            (None, _) => Some(format!("({}/{count})", index + 1)),
        };
        paint(font, table, columns, page, title.as_deref())
    });
    pictures.collect()
}

fn height(font: &Font, cells: &[Lines]) -> i32 {
    let lines = cells.iter().map(Vec::len).max().unwrap_or(1).max(1);
    lines as i32 * font.line_height() + 2 * PAD_Y + 1
}

/// Split the columns into groups that fit a picture and wrap their cells.
fn layouts(font: &Font, table: &Table, columns: &Columns) -> Option<Vec<Layout>> {
    let width = table.header.len();
    let (mut wants, mut needs) = (vec![24; width], vec![24; width]);
    let (mut shown, mut missing) = (0usize, 0usize);
    for (index, row) in std::iter::once(&table.header)
        .chain(&table.rows)
        .enumerate()
    {
        for (column, cell) in row.iter().enumerate() {
            for line in cell.text.split('\n') {
                let glyphs = font.glyphs(line, index == 0);
                shown += glyphs.iter().filter(|g| !matches!(g, Glyph::Space)).count();
                missing += glyphs
                    .iter()
                    .filter(|g| matches!(g, Glyph::Missing))
                    .count();
                wants[column] = wants[column].max(font.width(&glyphs));
                for word in glyphs.split(|glyph| matches!(glyph, Glyph::Space)) {
                    needs[column] = needs[column].max(font.width(word));
                }
            }
        }
    }
    if missing * 10 > shown {
        return None;
    }
    for column in 0..width {
        // A number stays on one line.
        if columns.numeric[column] {
            needs[column] = wants[column];
        }
        wants[column] = wants[column].min(WIDE) + 2 * PAD_X;
        needs[column] = needs[column].min(WORD) + 2 * PAD_X;
    }
    let mut groups: Vec<Vec<usize>> = Vec::new();
    if needs.iter().sum::<i32>() <= MAX_WIDTH {
        groups.push((0..width).collect());
    } else {
        // Room to breathe: a column in a split table gets up to 420 pixels.
        let share = |column: usize| wants[column].min(needs[column].max(420));
        let mut group = vec![0];
        let mut used = share(0);
        for column in 1..width {
            if used + share(column) > MAX_WIDTH && group.len() > 1 {
                groups.push(std::mem::replace(&mut group, vec![0]));
                used = share(0);
            }
            group.push(column);
            used += share(column);
        }
        groups.push(group);
    }
    let wrapped = |columns: Vec<usize>| {
        let widths = widths(&columns, &wants, &needs);
        let wrap_row = |row: &[super::markdown::Cell], bold: bool| -> Vec<Lines> {
            columns
                .iter()
                .zip(&widths)
                .map(|(column, width)| wrap(font, &row[*column].text, bold, width - 2 * PAD_X))
                .collect()
        };
        Layout {
            header: wrap_row(&table.header, true),
            rows: table.rows.iter().map(|row| wrap_row(row, false)).collect(),
            widths,
            columns,
        }
    };
    Some(groups.into_iter().map(wrapped).collect())
}

/// Column widths: what every column wants when that fits, else the needed
/// width plus a share of the rest.
fn widths(columns: &[usize], wants: &[i32], needs: &[i32]) -> Vec<i32> {
    let want: i32 = columns.iter().map(|c| wants[*c]).sum();
    if want <= WIDTH {
        return columns.iter().map(|c| wants[*c]).collect();
    }
    let need: i32 = columns.iter().map(|c| needs[*c]).sum();
    // Texts next to many narrow columns get some room of their own.
    let spare = WIDTH.max(MAX_WIDTH.min(need + 300)).min(want) - need;
    let open = (want - need).max(1);
    columns
        .iter()
        .map(|c| {
            needs[*c]
                + (i64::from(wants[*c] - needs[*c]) * i64::from(spare) / i64::from(open)) as i32
        })
        .collect()
}

/// `text` in lines of at most `width`: cut at spaces, else after a mark of a
/// long address, else anywhere.
fn wrap(font: &Font, text: &str, bold: bool, width: i32) -> Lines {
    let marks: Vec<Glyph> = font.glyphs("/-_.,:?&=", bold);
    let mark = |glyph: &Glyph| {
        let Glyph::Letter(at) = glyph else {
            return false;
        };
        marks
            .iter()
            .any(|m| matches!(m, Glyph::Letter(other) if other == at))
    };
    let mut lines = Vec::new();
    for paragraph in text.split('\n') {
        let glyphs = font.glyphs(paragraph, bold);
        let mut rest = &glyphs[..];
        loop {
            let mut used = 0;
            let mut fits = 0;
            for glyph in rest {
                used += font.advance(*glyph);
                if used > width && fits > 0 {
                    break;
                }
                fits += 1;
            }
            if fits == rest.len() {
                lines.push(rest.to_vec());
                break;
            }
            let space = rest[..=fits]
                .iter()
                .rposition(|g| matches!(g, Glyph::Space));
            let cut = space
                .filter(|at| *at > 0)
                .or_else(|| rest[..fits].iter().rposition(mark).map(|at| at + 1))
                .unwrap_or(fits);
            lines.push(rest[..cut].to_vec());
            rest = &rest[cut..];
            while let Some((Glyph::Space, tail)) = rest.split_first() {
                rest = tail;
            }
            if rest.is_empty() {
                break;
            }
        }
    }
    lines
}

struct Canvas {
    width: i32,
    height: i32,
    pixels: Vec<u8>,
}

impl Canvas {
    fn fill(&mut self, x: i32, y: i32, width: i32, height: i32, colour: u8) {
        for row in y.max(0)..(y + height).min(self.height) {
            let start = (row * self.width + x.max(0)) as usize;
            let end = (row * self.width + (x + width).min(self.width)) as usize;
            self.pixels[start..end].fill(colour);
        }
    }

    fn text(&mut self, font: &Font, glyphs: &[Glyph], mut x: i32, baseline: i32) {
        for glyph in glyphs {
            let emoji = matches!(glyph, Glyph::Emoji(_));
            font.draw(*glyph, x, baseline, |x, y, value| {
                if x < 0 || y < 0 || x >= self.width || y >= self.height {
                    return;
                }
                let pixel = &mut self.pixels[(y * self.width + x) as usize];
                if emoji {
                    *pixel = PICTURES - 1 + value;
                } else if *pixel < LINE {
                    *pixel = (*pixel & 0xf0) | (*pixel & 15).max(value);
                }
            });
            x += font.advance(*glyph);
        }
    }
}

fn paint(
    font: &Font,
    table: &Table,
    columns: &Columns,
    page: &Page<'_>,
    title: Option<&str>,
) -> Option<Vec<u8>> {
    let layout = page.layout;
    let inner: i32 = layout.widths.iter().sum::<i32>() + 1;
    let title = title.map(|title| {
        let mut lines = wrap(font, title, true, inner.max(420));
        lines.truncate(2);
        lines
    });
    let title_width = title.iter().flatten().map(|line| font.width(line)).max();
    let title_height = title.as_ref().map_or(0, |lines| {
        lines.len() as i32 * font.line_height() + MARGIN / 2
    });
    let rows = &layout.rows[page.rows.clone()];
    let body: i32 = std::iter::once(&layout.header)
        .chain(rows)
        .map(|row| height(font, row))
        .sum();
    let (width, height_) = (
        inner.max(title_width.unwrap_or(0)) + 2 * MARGIN,
        2 * MARGIN + title_height + body + 1,
    );
    let mut canvas = Canvas {
        width,
        height: height_,
        pixels: vec![PLAIN; usize::try_from(width * height_).ok()?],
    };
    for (index, line) in title.iter().flatten().enumerate() {
        let baseline = MARGIN + index as i32 * font.line_height() + font.ascent;
        canvas.text(font, line, MARGIN, baseline);
    }
    let top = MARGIN + title_height;
    let mut y = top;
    canvas.fill(MARGIN, y, inner, 1, LINE);
    for (index, row) in std::iter::once(&layout.header).chain(rows).enumerate() {
        let tall = height(font, row);
        let ground = match index {
            0 => HEADER,
            // Stripes go on across pictures.
            n if (n + page.rows.start).is_multiple_of(2) => STRIPE,
            _ => PLAIN,
        };
        canvas.fill(MARGIN, y + 1, inner, tall - 1, ground);
        canvas.fill(MARGIN, y + tall, inner, 1, LINE);
        let mut x = MARGIN;
        for ((column, width), lines) in layout.columns.iter().zip(&layout.widths).zip(row) {
            let align = table.align[*column].unwrap_or(if columns.numeric[*column] {
                Align::Right
            } else {
                Align::Left
            });
            for (at, line) in lines.iter().enumerate() {
                let room = width - 2 * PAD_X - font.width(line);
                let indent = match align {
                    Align::Left => 0,
                    Align::Center => room / 2,
                    Align::Right => room,
                };
                let baseline = y + 1 + PAD_Y + at as i32 * font.line_height() + font.ascent;
                canvas.text(font, line, x + PAD_X + indent.max(0), baseline);
            }
            x += width;
        }
        y += tall;
    }
    let mut x = MARGIN;
    for width in std::iter::once(&0).chain(&layout.widths) {
        x += width;
        canvas.fill(x, top, 1, y - top + 1, LINE);
    }
    png(font, &canvas)
}

fn palette(font: &Font) -> Vec<u8> {
    let mut out = Vec::with_capacity(3 * 256);
    for ground in GROUNDS {
        for step in 0..16u32 {
            for (from, to) in ground.iter().zip(INK) {
                out.push(((u32::from(*from) * (15 - step) + u32::from(to) * step + 7) / 15) as u8);
            }
        }
    }
    out.extend(LINE_COLOUR);
    out.extend(&font.palette);
    out
}

/// An 8-bit palette PNG.
fn png(font: &Font, canvas: &Canvas) -> Option<Vec<u8>> {
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut chunk = |name: &[u8; 4], data: &[u8]| {
        let mut crc = flate2::Crc::new();
        crc.update(name);
        crc.update(data);
        out.extend((data.len() as u32).to_be_bytes());
        out.extend(name);
        out.extend(data);
        out.extend(crc.sum().to_be_bytes());
    };
    let mut head = Vec::with_capacity(13);
    head.extend((canvas.width as u32).to_be_bytes());
    head.extend((canvas.height as u32).to_be_bytes());
    head.extend([8, 3, 0, 0, 0]);
    chunk(b"IHDR", &head);
    chunk(b"PLTE", &palette(font));
    let mut packed = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(6));
    for row in canvas.pixels.chunks_exact(canvas.width as usize) {
        packed.write_all(&[0]).ok()?;
        packed.write_all(row).ok()?;
    }
    chunk(b"IDAT", &packed.finish().ok()?);
    chunk(b"IEND", &[]);
    Some(out)
}
