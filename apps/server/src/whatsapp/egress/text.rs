//! Python `str` operations the adapter's text rules depend on.
//!
//! Python counts and slices code points and treats `str.isspace()`
//! characters as whitespace, which adds U+001C..U+001F to Rust's
//! `char::is_whitespace`.

/// `str.isspace()` for one character.
pub fn py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

pub fn py_strip(text: &str) -> &str {
    text.trim_matches(py_space)
}

pub fn py_rstrip(text: &str) -> &str {
    text.trim_end_matches(py_space)
}

/// `text[:limit]` by code points.
pub fn take_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// `" ".join(text.split())`.
pub fn py_join_split(text: &str) -> String {
    text.split(py_space)
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// `str.splitlines()` without line ends.
pub fn py_splitlines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        let boundary = matches!(
            c,
            '\n' | '\r'
                | '\u{0b}'
                | '\u{0c}'
                | '\u{1c}'
                | '\u{1d}'
                | '\u{1e}'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        );
        if !boundary {
            continue;
        }
        lines.push(&text[start..at]);
        let mut end = at + c.len_utf8();
        if c == '\r' {
            if let Some((next, '\n')) = chars.peek().copied() {
                chars.next();
                end = next + 1;
            }
        }
        start = end;
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_whitespace_and_lines() {
        assert_eq!(py_join_split(" a\u{1c}b\u{a0} c\n"), "a b c");
        assert_eq!(
            py_splitlines("a\r\nb\rc\u{2028}d\n"),
            vec!["a", "b", "c", "d"]
        );
        assert_eq!(py_splitlines(""), Vec::<&str>::new());
        assert_eq!(take_chars("äöü", 2), "äö");
        assert_eq!(py_rstrip("x \u{1f}"), "x");
    }
}
