//! Reads every awaited answer shares: the journal page, the runs of one
//! source tuple, the canonical accepted result of a run, its payload, the
//! reply settings, the Needs-you footer and reply-file markers.

use super::super::super::adapter_exports::{ExportIdentity, NeedsYouFooter};
use super::super::super::text::py_strip;
use super::super::view::{identity_of, matching_run_ids};
use super::super::{CoreView, ObserverError};
use fancy_regex::Regex;
use serde_json::{Map, Value};
use std::sync::LazyLock;

/// `worker.OBSERVE_PAGES` of `journal.PAGE` events.
pub const OBSERVE_PAGES: usize = 20;
pub const EVENT_PAGE: u16 = 100;
/// `worker.DEEP_TERMINAL_PHASES`.
pub const DEEP_TERMINAL_PHASES: [&str; 6] = [
    "failed",
    "lost",
    "cancelled",
    "blocked",
    "stopped",
    "interrupted",
];
/// Runs one source tuple may match before it is refused.
pub const MAX_RUNS: usize = 128;

pub fn refused(code: &str) -> ObserverError {
    ObserverError::Refused(code.to_owned())
}

/// `ledger.no_reply`.
pub fn no_reply(text: &str) -> bool {
    py_strip(text) == "NO_REPLY"
}

pub fn sequence(event: &Value) -> i64 {
    event.get("sequence").and_then(Value::as_i64).unwrap_or(0)
}

/// `Journal.page`: read forward from `after` until a read comes back empty
/// (caught up) or `OBSERVE_PAGES` pages were read.
pub async fn page<V: CoreView>(view: &V, after: i64) -> Result<(Vec<Value>, bool), ObserverError> {
    let mut events = Vec::new();
    let mut cursor = after;
    for _ in 0..OBSERVE_PAGES {
        let batch = view.events(cursor, EVENT_PAGE).await?;
        let Some(last) = batch.last() else {
            return Ok((events, true));
        };
        cursor = sequence(last);
        events.extend(batch);
    }
    Ok((events, false))
}

/// Add the runs of `(message_id, event_id)` found in `events` to `runs`
/// (sorted, at most [`MAX_RUNS`]) and advance `cursor`.
pub fn note_runs(
    events: &[Value],
    (message_id, event_id): (&str, &str),
    runs: &mut Vec<String>,
    cursor: &mut i64,
) -> Result<(), ObserverError> {
    for chunk in events.chunks(usize::from(EVENT_PAGE)) {
        runs.extend(matching_run_ids(chunk, message_id, event_id));
    }
    runs.sort();
    runs.dedup();
    if runs.len() > MAX_RUNS {
        return Err(refused("too_many_runs"));
    }
    *cursor = events.iter().map(sequence).fold(*cursor, i64::max);
    Ok(())
}

/// The Deep status of each run Core knows (`GET /execution?run_id=`).
pub async fn deep_statuses<V: CoreView>(
    view: &V,
    runs: &[String],
) -> Result<Vec<Value>, ObserverError> {
    let mut deep = Vec::new();
    for run in runs {
        if let Some(status) = view.execution(run, false).await? {
            if status.get("run_id").and_then(Value::as_str) == Some(run.as_str()) {
                deep.push(status);
            }
        }
    }
    Ok(deep)
}

pub fn phase(status: &Value) -> Option<&str> {
    status.get("phase").and_then(Value::as_str)
}

pub fn run_id(status: &Value) -> &str {
    status
        .get("run_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// The accepted results of `run` after `after` (`Worker.web_answer` and
/// `adopt_acceptance`: up to ten pages of fifty).
pub async fn accepted_rows<V: CoreView>(
    view: &V,
    mut after: i64,
    run: &str,
) -> Result<Vec<Value>, ObserverError> {
    let mut rows = Vec::new();
    for _ in 0..10 {
        let history = view.accepted_results(after, 50).await?;
        let results = history.get("results").and_then(Value::as_array);
        rows.extend(
            results
                .into_iter()
                .flatten()
                .filter(|row| row.get("run_id").and_then(Value::as_str) == Some(run))
                .cloned(),
        );
        let cursor = history.get("next_after_sequence").filter(|c| !c.is_null());
        let Some(cursor) = cursor else { break };
        if !rows.is_empty() {
            break;
        }
        match cursor
            .as_i64()
            .filter(|_| cursor.is_i64() || cursor.is_u64())
        {
            Some(next) if next > after => after = next,
            _ => return Err(refused("history_cursor")),
        }
    }
    Ok(rows)
}

/// The one canonical accepted answer of `run`: its row and payload text.
pub async fn accepted_text<V: CoreView>(
    view: &V,
    after: i64,
    run: &str,
) -> Result<String, ObserverError> {
    let rows = accepted_rows(view, after, run).await?;
    let payload_id = rows
        .first()
        .and_then(|row| row.get("payload_id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    let removed = rows.first().and_then(|row| row.get("payload_removed"));
    let (1, Some(payload_id), Some(Value::Bool(false))) = (rows.len(), payload_id, removed) else {
        // Completed without one canonical acceptance (for example rejected).
        return Err(refused("not_accepted"));
    };
    let payload = view.payload(payload_id).await?;
    match (
        payload.get("run_id").and_then(Value::as_str),
        payload.get("text").and_then(Value::as_str),
    ) {
        (Some(id), Some(text)) if id == run => Ok(text.to_owned()),
        _ => Err(refused("payload_mismatch")),
    }
}

/// `Worker.render_final`: the conversation's reply settings, `None` when
/// silent. A view without the route keeps the `NO_REPLY` rule only.
pub async fn render_final<V: CoreView>(
    view: &V,
    text: &str,
) -> Result<Option<String>, ObserverError> {
    let value = match view.render_reply(text).await {
        Ok(value) => value,
        Err(error) if error.status == Some(404) => {
            let silent = no_reply(text) || py_strip(text).is_empty();
            return Ok((!silent).then(|| text.to_owned()));
        }
        Err(error) => return Err(error.into()),
    };
    let outcome = value.get("outcome").and_then(Value::as_str);
    let reason = value.get("reason").and_then(Value::as_str);
    if outcome == Some("suppressed") && matches!(reason, Some("no_reply" | "empty")) {
        return Ok(None);
    }
    match value.get("text").and_then(Value::as_str) {
        Some(text)
            if outcome == Some("deliver") && !py_strip(text).is_empty() && !no_reply(text) =>
        {
            Ok(Some(text.to_owned()))
        }
        _ => Err(refused("render_shape")),
    }
}

/// `needs_you.prepare`: the footer decision for a final, `None` when the
/// read fails or the decision is malformed.
pub async fn needs_you<V: CoreView>(view: &V, text: &str) -> Option<NeedsYouFooter> {
    if text.is_empty() || no_reply(text) {
        return None;
    }
    let value = view.whatsapp_footer(text).await.ok()?;
    let footer = value.get("footer")?.as_object()?;
    let text = footer.get("text")?.as_str()?;
    footer.get("items")?.as_array()?;
    Some(NeedsYouFooter {
        text: Some(text.to_owned()),
        work: footer
            .get("work")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

/// The export identity fields of an observed identity
/// (`layer_identity.IDENTITY_FIELDS`, empty values left out).
pub fn export_identity(map: &Map<String, Value>) -> ExportIdentity {
    let field = |key: &str| {
        map.get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    ExportIdentity {
        provider: field("provider"),
        model: field("model"),
        observed_reasoning_effort: field("observedReasoningEffort"),
        layer: field("layer"),
        identity_source: field("identitySource"),
    }
}

/// `Worker.provider_identity` for an exact run (or none).
pub async fn provider_identity<V: CoreView>(
    view: &V,
    run: Option<&str>,
    status: Option<&Value>,
) -> ExportIdentity {
    let map = match (run, status) {
        (Some(run), None) => {
            super::super::view::observed_identity(view, Some(run), None, false).await
        }
        (run, status) => identity_of(run, status, false),
    };
    export_identity(&map)
}

static MARKER: LazyLock<Regex> = LazyLock::new(|| {
    let id = "[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}";
    Regex::new(&format!(
        r"^[ \t]*\[orkestr-attachment manifest=({id}) reference=({id})( [^\]\n]*)?\][ \t\r]*$"
    ))
    .expect("marker pattern")
});
static NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"name="([^"\n]{1,120})""#).expect("name pattern"));
const NIL: &str = "00000000-0000-0000-0000-000000000000";

/// One marked file: manifest, reference and the marker's name.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Marked {
    pub manifest: String,
    pub reference: String,
    pub name: Option<String>,
}

/// `reply_files.split`: the text without marker lines (blank runs folded,
/// stripped) and the marked files in order without repeats. A text without
/// markers comes back unchanged.
pub fn split_markers(text: &str) -> (String, Vec<Marked>) {
    if !text.contains("[orkestr-attachment ") {
        return (text.to_owned(), Vec::new());
    }
    let mut kept = Vec::new();
    let mut found: Vec<Marked> = Vec::new();
    for line in text.split('\n') {
        let Ok(Some(captures)) = MARKER.captures(line) else {
            kept.push(line);
            continue;
        };
        let manifest = captures[1].to_lowercase();
        let reference = captures[2].to_lowercase();
        let name = captures
            .get(3)
            .and_then(|rest| NAME.captures(rest.as_str()).ok().flatten())
            .map(|c| c[1].to_owned());
        if manifest != NIL
            && reference != NIL
            && !found
                .iter()
                .any(|f| f.manifest == manifest && f.reference == reference)
        {
            found.push(Marked {
                manifest,
                reference,
                name,
            });
        }
    }
    if found.is_empty() {
        return (text.to_owned(), Vec::new());
    }
    let joined = kept.join("\n");
    let mut folded = String::with_capacity(joined.len());
    let mut newlines = 0;
    for c in joined.chars() {
        if c == '\n' {
            newlines += 1;
            if newlines <= 2 {
                folded.push(c);
            }
        } else {
            newlines = 0;
            folded.push(c);
        }
    }
    (py_strip(&folded).to_owned(), found)
}

/// `reply_files.NOT_SENT`.
pub fn not_sent(name: Option<&str>, reason: &str) -> String {
    let name = name
        .filter(|name| !py_strip(name).is_empty())
        .unwrap_or("file");
    format!("Not sent on WhatsApp: {name} ({reason}). It is in the Orkestr app.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markers_split_like_reply_files() {
        let text = "Here.\n\n\n[orkestr-attachment manifest=0B0B0B0B-0000-4000-8000-000000000001 \
                    reference=0b0b0b0b-0000-4000-8000-000000000002 name=\"a b.txt\"]\n\n\nDone.  ";
        let (clean, found) = split_markers(text);
        assert_eq!(clean, "Here.\n\nDone.");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].manifest, "0b0b0b0b-0000-4000-8000-000000000001");
        assert_eq!(found[0].name.as_deref(), Some("a b.txt"));
        assert_eq!(split_markers("plain\n\n\n").0, "plain\n\n\n");
        assert_eq!(
            not_sent(None, "this chat takes no files"),
            "Not sent on WhatsApp: file (this chat takes no files). It is in the Orkestr app."
        );
    }
}
