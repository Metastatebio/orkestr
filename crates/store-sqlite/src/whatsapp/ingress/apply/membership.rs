//! Member requests to change chat membership or access require owner authority.
//!
//! The patterns are the WhatsApp adapter's `participants.MEMBERSHIP`. Python's
//! `re` sees the text after `strip()` with every whitespace run collapsed to
//! one space; [`python_text`] prepares the same text and maps the characters
//! whose word class or case folding differs between Python and this regex
//! engine to stand-ins with the Python meaning, so the decision is Python's.
use regex::{Regex, RegexSet, RegexSetBuilder};
use std::sync::LazyLock;

static ACCESS_CHANGES: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSetBuilder::new(
        PATTERNS
            .iter()
            .map(|pattern| pattern.replace('\u{131}', "i")),
    )
    .case_insensitive(true)
    .build()
    .expect("static WhatsApp member access patterns")
});
static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\w$").expect("static word class"));

pub(super) fn requests_access_change(text: &str) -> bool {
    ACCESS_CHANGES.is_match(&python_text(text))
}

/// The text as these patterns see it under Python's `re.I`.
fn python_text(text: &str) -> String {
    let space = crate::whatsapp_ingress::command::py_space;
    let mut out = String::with_capacity(text.len());
    let mut gap = false;
    for c in text.trim_matches(space).chars() {
        if space(c) {
            gap = true;
            continue;
        }
        if gap {
            out.push(' ');
            gap = false;
        }
        out.push(stand_in(c));
    }
    out
}

/// Python folds dotted and dotless i onto `i`; a word character for only
/// one engine becomes a letter without case (Python word) or a control
/// (Python non-word).
fn stand_in(c: char) -> char {
    if c.is_ascii() {
        return c;
    }
    if matches!(c, '\u{130}' | '\u{131}') {
        return 'i';
    }
    let mut buffer = [0; 4];
    let c_text = &*c.encode_utf8(&mut buffer);
    match (super::python_word::is_word(c), WORD.is_match(c_text)) {
        (true, false) => '\u{1c2}',
        (false, true) => '\u{1}',
        _ => c,
    }
}

const PATTERNS: &[&str] = &[
    r"\b(?:add|re-?add|invite|remove|kick|ban|unban)\b[^.?!\n]{0,60}\b(?:to|from|into|in|out of)\s+(?:the\s+|this\s+|our\s+|that\s+|my\s+)?(?:whatsapp\s+)?(?:group|chat|thread|conversation)\b",
    r"\b(?:add|invite|remove|kick|ban)\b[^.?!\n]{0,60}\bas\s+(?:an?\s+)?(?:admin|admins|administrator|owner|moderator|member|participant)\b",
    r"\b(?:make|promote|demote)\b[^.?!\n]{0,60}\b(?:an?\s+)?(?:admin|administrator|owner|moderator)s?\b",
    r"\b(?:change|update|edit|modify|set|reset|disable|enable|turn\s+on|turn\s+off)\b[^.?!\n]{0,60}\b(?:(?:group|thread|chat|binding|orkestr|bot|conversation|whatsapp)\s+(?:acls?|roles?|permissions?|access|members?|participants?)|acls?|bindings?|roles|permissions|allow-?list|whitelist)\b",
    r"\b(?:grant|give|allow|authori[sz]e|permit)\b[^.?!\n]{0,60}\b(?:access|permissions?|admin|rights|role|roles)\b",
    r"\b(?:approve|accept)\b[^.?!\n]{0,60}\b(?:join\s+requests?|invite|invitation|participant|member)s?\b",
    r"\b(?:grup|gruba|gruptan|grubu|sohbet|sohbete|sohbetten)\b[^.?!\n]{0,60}\b(?:ekle|davet|çıkar|cikar|at|yönetici|yonetici|admin)\w*",
    r"\b(?:ekle|davet\s+et|çıkar|cikar)\w*[^.?!\n]{0,60}\b(?:grup|gruba|gruptan|sohbet|sohbete)\b",
    r"\b(?:yönetici|yonetici|admin)\w*\s+(?:yap|et)\w*",
    r"\b(?:yetki|izin|erişim|erisim)\w*\s+(?:ver|tanı|tani|aç|ac)\w*",
    r"\b(?:füge|fuege|hinzufügen|hinzufuegen|lade|einladen|entferne|entfernen|wirf|rauswerfen)\b[^.?!\n]{0,60}\b(?:gruppe|chat|thread)\b",
    r"\b(?:gruppe|chat)\b[^.?!\n]{0,60}\b(?:hinzufügen|hinzufuegen|einladen|entfernen)\b",
    r"\b(?:zum|zur|als)\s+(?:admin|administrator|besitzer|moderator)\b",
    r"\b(?:berechtigung|berechtigungen|zugriff|rechte)\b[^.?!\n]{0,60}\b(?:ändern|aendern|geben|erteilen|gewähren)\b",
];

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    const FIXTURE: &str =
        include_str!("../../../../../../checks/tests/contracts/whatsapp/v1/egress/ingress.json");

    #[test]
    fn member_access_decisions_match_the_python_adapter() {
        let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
        let cases = fixture["membership"].as_array().unwrap();
        assert!(cases.len() >= 80);
        let failures: Vec<String> = cases
            .iter()
            .filter(|case| {
                requests_access_change(case["text"].as_str().unwrap())
                    != case["member_not_permitted"].as_bool().unwrap()
            })
            .map(|case| format!("{case}"))
            .collect();
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn python_word_table_matches_python() {
        let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
        assert_eq!(fixture["unidata_version"], "15.0.0");
        let ranges: Vec<(u32, u32)> = fixture["python_word_ranges"]
            .as_array()
            .unwrap()
            .iter()
            .map(|pair| {
                (
                    pair[0].as_u64().unwrap() as u32,
                    pair[1].as_u64().unwrap() as u32,
                )
            })
            .collect();
        assert_eq!(super::super::python_word::RANGES, ranges.as_slice());
        assert!(super::super::python_word::is_word('_'));
        assert!(super::super::python_word::is_word('\u{b2}'));
        assert!(!super::super::python_word::is_word('\u{301}'));
    }
}
