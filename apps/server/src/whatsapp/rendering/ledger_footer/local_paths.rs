//! Apply the compatibility adapter's local file and folder rewrites.

use fancy_regex::{Captures, Regex};
use percent_encoding::percent_decode_str;
use std::sync::LazyLock;

const ROOTS: &str = r"(?:home|var|tmp|root|srv|opt|mnt|etc|usr|workspace|private|Users)";
const FOLDER_ROOTS: &str = r"(?:home|var|opt|srv|tmp|etc|root)";
const EXT: &str = r"\.(?=[A-Za-z0-9]{0,7}[A-Za-z])[A-Za-z0-9]{1,8}";
const SEGMENT: &str = r#"[^\s<>()\[\]`'"/]+"#;

static FILE_LINK: LazyLock<Regex> = LazyLock::new(|| {
    pattern(&format!(
        r"!?\[([^\]\n]*)\]\(\s*(?:<((?:file://)?/{ROOTS}/[^\n<>]*?{EXT})>|((?:file://)?/{ROOTS}/(?:[^\n<>()]|\([^\n<>()]*\))*?{EXT}))\s*\)"
    ))
});
static FOLDER_LINK: LazyLock<Regex> = LazyLock::new(|| {
    pattern(&format!(
        r"!?\[([^\]\n]*)\]\(\s*<?((?:file://)?/{FOLDER_ROOTS}/[^\s<>()]+?)>?\s*\)"
    ))
});
static BARE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(&format!(
        r"(?<![\w/:.~-])((?:file://)?/{ROOTS}/(?:{SEGMENT}/)*{SEGMENT}/?)(?![\w/])"
    ))
});
static FILE_NAME: LazyLock<Regex> = LazyLock::new(|| pattern(&format!(r"[^/]{EXT}$")));
static FOLDER_PATH: LazyLock<Regex> =
    LazyLock::new(|| pattern(&format!(r"^(?:file://)?/{FOLDER_ROOTS}/")));
static HTTP_VERB: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"\b(?:GET|POST|PUT|PATCH|DELETE|HEAD|OPTIONS)\s+$"));
static CODE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?s)(^|\n)[ \t]*(`{3,}|~{3,})[^\n]*\n.*?(?:\n[ \t]*\2[^\n]*(?=\n|$)|$)|(?<!`)(`+)(?!`).*?(?<!`)\3(?!`)",
    )
});

fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("valid local path pattern")
}

/// An exhausted match budget omits the affected footer instead of exporting it
/// with its original paths.
pub(super) fn rewrite(text: &str, shared: bool) -> Option<String> {
    if !text.contains('/') {
        return Some(text.to_owned());
    }
    let mut rewritten = String::new();
    let mut at = 0;
    for code in CODE.find_iter(text) {
        let code = code.ok()?;
        rewritten.push_str(&prose(&text[at..code.start()], shared)?);
        rewritten.push_str(code.as_str());
        at = code.end();
    }
    rewritten.push_str(&prose(&text[at..], shared)?);
    Some(rewritten)
}

fn prose(text: &str, shared: bool) -> Option<String> {
    let files = replace(&FILE_LINK, text, |captures| {
        let label = captures[1].trim();
        let target = captures.get(2).or_else(|| captures.get(3))?.as_str().trim();
        let name = basename(target);
        Some(if label.is_empty() || label == name || label == target {
            format!("{name} (not attached)")
        } else {
            format!("{label}: {name} (not attached)")
        })
    })?;
    let folders = replace(&FOLDER_LINK, &files, |captures| {
        let label = captures[1].trim();
        let target = captures[2].trim();
        let folder = format!("the server folder {}", basename(target));
        Some(if preceded_by_verb(&files, captures)? {
            captures[0].to_owned()
        } else if label.is_empty() || label == target {
            folder
        } else {
            format!("{label} ({folder})")
        })
    })?;
    if shared {
        replace(&BARE, &folders, |captures| {
            let path = captures[1].trim_end_matches(['.', ',', ';', ':', '!', '?']);
            let trailing = &captures[1][path.len()..];
            Some(if preceded_by_verb(&folders, captures)? {
                captures[0].to_owned()
            } else if !path.ends_with('/') && FILE_NAME.is_match(path).ok()? {
                format!("{} (not attached){trailing}", basename(path))
            } else if FOLDER_PATH.is_match(path).ok()? {
                format!("the server folder {}{trailing}", basename(path))
            } else {
                captures[0].to_owned()
            })
        })
    } else {
        Some(folders)
    }
}

fn replace(
    pattern: &Regex,
    text: &str,
    replacement: impl Fn(&Captures<'_>) -> Option<String>,
) -> Option<String> {
    let mut rewritten = String::new();
    let mut at = 0;
    for captures in pattern.captures_iter(text) {
        let captures = captures.ok()?;
        let matched = captures.get(0)?;
        rewritten.push_str(&text[at..matched.start()]);
        rewritten.push_str(&replacement(&captures)?);
        at = matched.end();
    }
    rewritten.push_str(&text[at..]);
    Some(rewritten)
}

fn basename(path: &str) -> String {
    let name = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    let decoded = percent_decode_str(name).decode_utf8_lossy();
    let name = decoded.trim();
    if name.is_empty() { "file" } else { name }.to_owned()
}

fn preceded_by_verb(text: &str, captures: &Captures<'_>) -> Option<bool> {
    HTTP_VERB.is_match(&text[..captures.get(0)?.start()]).ok()
}
