//! The prebuilt glyphs of table pictures (`glyphs/README.md`).

use std::io::Read;
use std::sync::LazyLock;

static DATA: &[u8] = include_bytes!("glyphs/glyphs.bin");
const RECORD: usize = 12;
const REGULAR: u8 = 0;
const BOLD: u8 = 1;
const EMOJI: u8 = 2;
/// Width of the box drawn for a character without a glyph.
const BOX: i32 = 18;

/// Characters below U+1F000 that are emoji without a selector.
const EMOJI_DEFAULT: &str = "⌚⌛⏩⏪⏫⏬⏰⏳◽◾☔☕♈♉♊♋♌♍♎♏♐♑♒♓♿⚓⚡⚪⚫⚽⚾⛄⛅⛎⛔⛪⛲⛳⛵⛺⛽✅✊✋✨❌❎❓❔❕❗➕➖➗➰➿⬛⬜⭐⭕";

pub struct Font {
    /// Baseline below the top of a line, and the space below the baseline.
    pub ascent: i32,
    pub descent: i32,
    /// RGB triples of the emoji colours; pixel value 1 is the first.
    pub palette: Vec<u8>,
    records: Vec<Record>,
    pixels: Vec<u8>,
}

#[derive(Clone, Copy)]
struct Record {
    key: (u32, u8),
    left: i8,
    top: i8,
    width: u8,
    height: u8,
    advance: u8,
    offset: usize,
}

/// One character ready to draw.
#[derive(Clone, Copy)]
pub enum Glyph {
    Space,
    /// No glyph: drawn as an empty box.
    Missing,
    Letter(usize),
    Emoji(usize),
}

pub static FONT: LazyLock<Option<Font>> = LazyLock::new(|| {
    let font = load(DATA);
    if font.is_none() {
        eprintln!("ALERT whatsapp_table_glyphs_unreadable");
    }
    font
});

fn load(data: &[u8]) -> Option<Font> {
    let mut raw = Vec::new();
    flate2::read::ZlibDecoder::new(data)
        .read_to_end(&mut raw)
        .ok()?;
    let half = |at: usize| Some(u16::from_le_bytes(raw.get(at..at + 2)?.try_into().ok()?));
    let word = |at: usize| Some(u32::from_le_bytes(raw.get(at..at + 4)?.try_into().ok()?));
    if raw.get(..4)? != b"OWG1" {
        return None;
    }
    let (count, colours) = (word(8)? as usize, word(12)? as usize);
    let start = 16 + 3 * colours;
    let mut offset = start + RECORD * count;
    let mut records = Vec::with_capacity(count);
    for bytes in raw.get(start..offset)?.as_chunks::<RECORD>().0 {
        let record = Record {
            key: (u32::from_le_bytes(bytes[..4].try_into().ok()?), bytes[4]),
            left: bytes[5] as i8,
            top: bytes[6] as i8,
            width: bytes[7],
            height: bytes[8],
            advance: bytes[9],
            offset,
        };
        let area = usize::from(record.width) * usize::from(record.height);
        offset += if record.key.1 == EMOJI {
            area
        } else {
            area.div_ceil(2)
        };
        records.push(record);
    }
    (offset == raw.len()).then_some(Font {
        ascent: half(4)?.into(),
        descent: half(6)?.into(),
        palette: raw[16..start].to_vec(),
        records,
        pixels: raw,
    })
}

impl Font {
    pub fn line_height(&self) -> i32 {
        self.ascent + self.descent
    }

    fn find(&self, code: u32, face: u8) -> Option<usize> {
        self.records
            .binary_search_by_key(&(code, face), |record| record.key)
            .ok()
    }

    /// The glyphs of one line of `text`. Joiners, skin tones and direction
    /// marks have none; a joined emoji shows its first part.
    pub fn glyphs(&self, text: &str, bold: bool) -> Vec<Glyph> {
        let mut out = Vec::with_capacity(text.len());
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            let code = c as u32;
            match code {
                0x200b..=0x200f
                | 0x202a..=0x202e
                | 0x2060..=0x2069
                | 0xfe00..=0xfe0f
                | 0xfeff
                | 0xad
                | 0x20e3
                | 0x1f3fb..=0x1f3ff => {
                    if code == 0x200d && matches!(out.last(), Some(Glyph::Emoji(_))) {
                        chars.next();
                    }
                    continue;
                }
                _ => {}
            }
            if c.is_whitespace() {
                out.push(Glyph::Space);
                continue;
            }
            if c.is_control() {
                continue;
            }
            if let (Some(first), Some(second)) = (letter(c), chars.peek().and_then(|c| letter(*c)))
            {
                if let Some(flag) = self.find(0xf0000 + 26 * first + second, EMOJI) {
                    chars.next();
                    out.push(Glyph::Emoji(flag));
                    continue;
                }
            }
            let picture =
                code >= 0x1f000 || chars.peek() == Some(&'\u{fe0f}') || EMOJI_DEFAULT.contains(c);
            let emoji = || self.find(code, EMOJI).map(Glyph::Emoji);
            let text = || {
                (bold.then(|| self.find(code, BOLD)).flatten())
                    .or_else(|| self.find(code, REGULAR))
                    .map(Glyph::Letter)
            };
            let glyph = if picture {
                emoji().or_else(text)
            } else {
                text().or_else(emoji)
            };
            out.push(glyph.unwrap_or(Glyph::Missing));
        }
        out
    }

    pub fn advance(&self, glyph: Glyph) -> i32 {
        match glyph {
            Glyph::Space => 7,
            Glyph::Missing => BOX,
            Glyph::Letter(at) | Glyph::Emoji(at) => self.records[at].advance.into(),
        }
    }

    pub fn width(&self, glyphs: &[Glyph]) -> i32 {
        glyphs.iter().map(|glyph| self.advance(*glyph)).sum()
    }

    /// Call `put(x, y, value)` for every inked pixel of `glyph` at `x` on the
    /// baseline `y`: coverage 1 to 15 for a letter, a palette number for an
    /// emoji.
    pub fn draw(&self, glyph: Glyph, x: i32, y: i32, mut put: impl FnMut(i32, i32, u8)) {
        let (Glyph::Letter(at) | Glyph::Emoji(at)) = glyph else {
            if matches!(glyph, Glyph::Missing) {
                for step in 0..BOX - 4 {
                    put(x + 2 + step, y - 20, 10);
                    put(x + 2 + step, y, 10);
                }
                for step in 0..21 {
                    put(x + 2, y - 20 + step, 10);
                    put(x + BOX - 3, y - 20 + step, 10);
                }
            }
            return;
        };
        let record = &self.records[at];
        let width = usize::from(record.width);
        for index in 0..width * usize::from(record.height) {
            let value = if record.key.1 == EMOJI {
                self.pixels[record.offset + index]
            } else {
                let pair = self.pixels[record.offset + index / 2];
                if index % 2 == 0 {
                    pair >> 4
                } else {
                    pair & 15
                }
            };
            if value > 0 {
                let (column, row) = ((index % width) as i32, (index / width) as i32);
                put(
                    x + i32::from(record.left) + column,
                    y + i32::from(record.top) + row,
                    value,
                );
            }
        }
    }
}

/// 0 for a regional indicator A to 25 for Z.
fn letter(c: char) -> Option<u32> {
    (c as u32).checked_sub(0x1f1e6).filter(|index| *index < 26)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(text: &str) -> String {
        let font = FONT.as_ref().unwrap();
        font.glyphs(text, true)
            .iter()
            .map(|glyph| match glyph {
                Glyph::Space => ' ',
                Glyph::Missing => '?',
                Glyph::Letter(_) => 'a',
                Glyph::Emoji(_) => 'e',
            })
            .collect()
    }

    #[test]
    fn covers_the_letters_and_symbols_of_our_chats() {
        let text = "ÄÖÜäöüßẞÇĞİÖŞÜçğıöşüâîûéñ€₺£$§°±×÷≤≥≠→←↑↓✓✔✗•…–—„“”’‘‚½²³µ™©®";
        assert_eq!(kinds(text), "a".repeat(text.chars().count()));
    }

    #[test]
    fn emoji_flags_and_sequences_are_one_picture() {
        assert_eq!(kinds("✅❌⚠️🟢🔴🟡📊"), "eeeeeee");
        assert_eq!(kinds("🇹🇷🇩🇪"), "ee");
        assert_eq!(kinds("👍🏽 👨‍👩‍👧 1️⃣"), "e e a");
        assert_eq!(kinds("⚠"), "a");
    }

    #[test]
    fn an_unknown_character_is_a_box() {
        assert_eq!(kinds("a\u{4e2d}\u{200b}\u{7}b"), "a?a");
    }

    #[test]
    fn damaged_data_is_refused() {
        assert!(load(b"no zlib").is_none());
        assert!(load(&DATA[..DATA.len() / 2]).is_none());
    }
}
