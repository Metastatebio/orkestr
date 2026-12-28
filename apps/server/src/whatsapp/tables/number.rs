//! Which table cells are numbers, and what Excel gets for them.
//!
//! A cell becomes a number only when its value is clear. "1.234" is 1234 in
//! German and 1.234 in English: it is read the way the other cells of its
//! column write numbers. Cells of other columns can only show that it is 1234.
//! Without such evidence it stays text. Dates, times, phone numbers, leading zeros and more than 15 digits stay
//! text, and so does everything that begins with a plus sign.

const UNITS: [&str; 13] = [
    "€", "$", "£", "₺", "¥", "₹", "EUR", "USD", "GBP", "TRY", "TL", "CHF", "%",
];
/// Excel keeps 15 digits.
const MAX_DIGITS: usize = 15;
/// Words of a header whose column holds no quantities.
const TEXT_COLUMNS: [&str; 30] = [
    "date", "datum", "tarih", "tarihi", "day", "tag", "gün", "time", "uhrzeit", "zeit", "saat",
    "phone", "telefon", "tel", "mobile", "handy", "plz", "zip", "postcode", "iban", "version",
    "sürüm", "id", "sku", "ean", "isbn", "ip", "deadline", "frist", "termin",
];

/// A number as Excel stores and shows it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Number {
    /// Plain decimal notation, exact.
    pub value: String,
    /// Excel number format code; `General` for a plain integer.
    pub format: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Unit {
    None,
    Before(&'static str),
    After(&'static str),
}

/// A cell that reads as a number, before its separators are decided.
#[derive(Debug)]
struct Shape {
    negative: bool,
    digits: String,
    /// Decimal places when clear; `Err(separator)` for "1.234" or "1,234".
    places: Result<usize, char>,
    grouped: bool,
    /// The decimal separator this cell proves for its neighbours.
    proves: Option<char>,
    unit: Unit,
}

fn split_unit(text: &str) -> (Unit, &str) {
    for unit in UNITS {
        if let Some(rest) = text.strip_suffix(unit) {
            return (Unit::After(unit), rest.trim_end());
        }
        if unit != "%" {
            if let Some(rest) = text.strip_prefix(unit) {
                return (Unit::Before(unit), rest.trim_start());
            }
        }
    }
    (Unit::None, text)
}

fn other(separator: char) -> char {
    if separator == '.' {
        ','
    } else {
        '.'
    }
}

/// The digits of `text` when `separator` cuts it into groups of three.
fn grouped(text: &str, separator: char) -> Option<String> {
    let mut groups = text.split(separator);
    let first = groups.next()?;
    if !(1..=3).contains(&first.len()) {
        return None;
    }
    let mut digits = first.to_owned();
    for group in groups {
        if group.len() != 3 {
            return None;
        }
        digits.push_str(group);
    }
    Some(digits)
}

fn sign(text: &str) -> (bool, &str) {
    match text.strip_prefix(['-', '\u{2212}']) {
        Some(rest) => (true, rest.trim_start()),
        None => (false, text),
    }
}

fn shape(text: &str) -> Option<Shape> {
    let text = text.trim();
    if text.len() > 40 {
        return None;
    }
    let (first, text) = sign(text);
    let (unit, text) = split_unit(text);
    let (second, text) = sign(text);
    if first && second {
        return None;
    }
    let mut body: String = text
        .chars()
        .map(|c| match c {
            '\u{a0}' | '\u{202f}' | '\u{2009}' | '’' | '\'' => ' ',
            c => c,
        })
        .collect();
    if !body.starts_with(|c: char| c.is_ascii_digit())
        || !body.ends_with(|c: char| c.is_ascii_digit())
        || !body
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '.' | ',' | ' '))
    {
        return None;
    }
    let mut spaced = false;
    if body.contains(' ') {
        let end = body.find(['.', ',']).unwrap_or(body.len());
        if body[end..].contains(' ') {
            return None;
        }
        let whole = grouped(&body[..end], ' ')?;
        body = format!("{whole}{}", &body[end..]);
        spaced = true;
    }
    let dots = body.matches('.').count();
    let commas = body.matches(',').count();
    let (digits, places, is_grouped, proves) = match (dots, commas) {
        (0, 0) => (body, Ok(0), spaced, None),
        (_, _) if dots > 0 && commas > 0 => {
            let decimal = if body.rfind('.') > body.rfind(',') {
                '.'
            } else {
                ','
            };
            let (whole, fraction) = body.rsplit_once(decimal)?;
            if whole.contains(decimal) || spaced {
                return None;
            }
            let whole = grouped(whole, other(decimal))?;
            let digits = format!("{whole}{fraction}");
            (digits, Ok(fraction.len()), true, Some(decimal))
        }
        _ => {
            let separator = if dots > 0 { '.' } else { ',' };
            if dots + commas > 1 {
                let digits = grouped(&body, separator)?;
                (digits, Ok(0), true, Some(other(separator)))
            } else {
                let (whole, fraction) = body.split_once(separator)?;
                let digits = format!("{whole}{fraction}");
                if fraction.len() == 3 && whole.len() <= 3 && whole != "0" && !spaced {
                    (digits, Err(separator), false, None)
                } else {
                    (digits, Ok(fraction.len()), spaced, Some(separator))
                }
            }
        }
    };
    let whole = digits.len() - places.unwrap_or(0);
    if digits.len() > MAX_DIGITS || (whole > 1 && digits.starts_with('0')) || whole == 0 {
        return None;
    }
    Some(Shape {
        negative: first || second,
        digits,
        places,
        grouped: is_grouped,
        proves,
        unit,
    })
}

/// `digits` with `places` decimals in plain notation.
fn decimal(negative: bool, digits: &str, places: usize) -> String {
    let padded = format!("{digits:0>width$}", width = places + 1);
    let (whole, fraction) = padded.split_at(padded.len() - places);
    let whole = whole.trim_start_matches('0');
    let whole = if whole.is_empty() { "0" } else { whole };
    let fraction = fraction.trim_end_matches('0');
    let sign = if negative && digits.bytes().any(|b| b != b'0') {
        "-"
    } else {
        ""
    };
    if fraction.is_empty() {
        format!("{sign}{whole}")
    } else {
        format!("{sign}{whole}.{fraction}")
    }
}

impl Shape {
    fn number(&self, evidence: Option<char>) -> Option<Number> {
        let (places, grouped) = match (self.places, evidence) {
            (Ok(places), _) => (places, self.grouped),
            (Err(separator), Some(decimal)) if separator == decimal => (3, false),
            (Err(_), Some(_)) => (0, true),
            (Err(_), None) => return None,
        };
        let percent = self.unit == Unit::After("%");
        let value = decimal(
            self.negative,
            &self.digits,
            places + if percent { 2 } else { 0 },
        );
        let mut format = String::from(if grouped { "#,##0" } else { "0" });
        if places > 0 {
            format.push('.');
            format.push_str(&"0".repeat(places));
        }
        let format = match self.unit {
            Unit::None if format == "0" => "General".to_owned(),
            Unit::None => format,
            Unit::After("%") => format!("{format}%"),
            Unit::After(unit) => format!("{format} \"{unit}\""),
            Unit::Before(unit) if unit.len() == 3 && unit.is_ascii() => {
                format!("\"{unit}\" {format}")
            }
            Unit::Before(unit) => format!("\"{unit}\"{format}"),
        };
        Some(Number { value, format })
    }
}

/// The one decimal separator `shapes` prove, if they agree.
fn evidence<'a>(shapes: impl Iterator<Item = &'a Shape>) -> Result<Option<char>, ()> {
    let mut found = None;
    for proves in shapes.filter_map(|shape| shape.proves) {
        if found.is_some_and(|known| known != proves) {
            return Err(());
        }
        found = Some(proves);
    }
    Ok(found)
}

/// What the columns of a table hold.
pub struct Columns {
    /// Every filled cell of the column reads as a number: align it right.
    pub numeric: Vec<bool>,
    /// The Excel numbers by row and column.
    pub numbers: Vec<Vec<Option<Number>>>,
}

fn text_column(header: &str) -> bool {
    header
        .replace('İ', "i")
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| TEXT_COLUMNS.contains(&word))
}

/// Read the cells of a table with `width` columns; `cell` gives the text of a
/// row and column.
pub fn columns<'a>(
    headers: &[&str],
    rows: usize,
    width: usize,
    cell: impl Fn(usize, usize) -> &'a str,
) -> Columns {
    let shapes: Vec<Vec<Option<Shape>>> = (0..width)
        .map(|column| {
            let text = headers.get(column).is_some_and(|h| text_column(h));
            (0..rows)
                .map(|row| (!text).then(|| shape(cell(row, column))).flatten())
                .collect()
        })
        .collect();
    let table = evidence(shapes.iter().flatten().flatten()).unwrap_or(None);
    let mut numbers = vec![vec![None; width]; rows];
    let mut numeric = Vec::with_capacity(width);
    for (column, shapes) in shapes.iter().enumerate() {
        let own = evidence(shapes.iter().flatten());
        let mut filled = 0;
        let mut all = true;
        for (row, shape) in shapes.iter().enumerate() {
            let text = cell(row, column).trim();
            if matches!(text, "" | "-" | "–" | "—" | "n/a" | "N/A") {
                continue;
            }
            filled += 1;
            all &= shape.is_some();
            numbers[row][column] = shape.as_ref().and_then(|shape| {
                let decimal = match own {
                    Ok(None) => table.filter(|decimal| shape.places != Err(*decimal)),
                    own => own.unwrap_or(None),
                };
                shape.number(decimal)
            });
        }
        numeric.push(all && filled > 0);
    }
    Columns { numeric, numbers }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(header: &str, cells: &[&str]) -> Vec<Option<(String, String)>> {
        columns(&[header], cells.len(), 1, |row, _| cells[row])
            .numbers
            .into_iter()
            .map(|mut row| row.remove(0).map(|n| (n.value, n.format)))
            .collect()
    }

    fn number(value: &str, format: &str) -> Option<(String, String)> {
        Some((value.to_owned(), format.to_owned()))
    }

    #[test]
    fn clear_numbers_keep_their_exact_value_and_look() {
        assert_eq!(
            column(
                "Value",
                &[
                    "1234", "-5", "−7", "0", "0.10", "1,234.56", "12.5%", "$1,200", "3 €", "-€2.50"
                ]
            ),
            vec![
                number("1234", "General"),
                number("-5", "General"),
                number("-7", "General"),
                number("0", "General"),
                number("0.1", "0.00"),
                number("1234.56", "#,##0.00"),
                number("0.125", "0.0%"),
                number("1200", "\"$\"#,##0"),
                number("3", "0 \"€\""),
                number("-2.5", "\"€\"0.00"),
            ]
        );
        assert_eq!(
            column("Preis", &["1.234,56 €", "7 %", "1 234 567", "0,5"]),
            vec![
                number("1234.56", "#,##0.00 \"€\""),
                number("0.07", "0%"),
                number("1234567", "#,##0"),
                number("0.5", "0.0"),
            ]
        );
    }

    #[test]
    fn an_unclear_separator_needs_evidence() {
        assert_eq!(column("Value", &["1.234", "1,234"]), vec![None, None]);
        assert_eq!(
            column("Value", &["1.234", "2,5"])[0],
            number("1234", "#,##0")
        );
        assert_eq!(
            column("Value", &["1.234", "2.5"])[0],
            number("1.234", "0.000")
        );
        // Two styles in one column prove nothing.
        assert_eq!(column("Value", &["1.234", "2.5", "2,5"])[0], None);
        // Another column of the table can prove it.
        let cells = [["1.234", "2,5"]];
        let read = columns(&["a", "b"], 1, 2, |row, column| cells[row][column]);
        assert_eq!(read.numbers[0][0].as_ref().unwrap().value, "1234");
        assert_eq!(read.numeric, vec![true, true]);
        // It never makes a small number of what may be a large one.
        let cells = [["1.234", "2.5"]];
        let read = columns(&["DE total", "US total"], 1, 2, |row, column| {
            cells[row][column]
        });
        assert_eq!(read.numbers[0][0], None);
    }

    #[test]
    fn everything_else_stays_text() {
        let cells = [
            "007",
            "+49 151 0000000",
            "+5",
            "1234567890123456",
            "12.03.2026",
            "2026-03-12",
            "14:30",
            "1.2.3",
            "=1+1",
            "-A1",
            "@x",
            "5 kg",
            "1.2 3",
            "1 234.5 6",
            "--5",
            "1,23,456",
            "",
            "٣",
        ];
        assert_eq!(column("Value", &cells), vec![None; cells.len()]);
        assert_eq!(column("Datum", &["12.03", "13.03"]), vec![None, None]);
        assert_eq!(column("TARİH", &["12.03"]), vec![None]);
        assert_eq!(column("Order ID", &["1234"]), vec![None]);
    }
}
