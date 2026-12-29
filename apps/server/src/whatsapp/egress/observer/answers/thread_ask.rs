//! Returned thread-ask answers (`thread_ask_relay.discover`, `_adopt`).
//!
//! When another thread answers this binding's request after the asking turn
//! ended, Core admits a follow-up input; its accepted Deep answer is sent
//! once, labelled with the answering thread's name. The watch is the web
//! watch keyed by the Core message ID.

use super::super::super::adapter_exports;
use super::super::{CoreView, ObserverError, Pass};
use super::{Emit, State, Watch};
use serde_json::Value;

/// `thread_ask_relay.PAGE`.
pub const PAGE: u16 = 20;

fn canonical(row: &Value, key: &str) -> bool {
    row.get(key)
        .and_then(Value::as_str)
        .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
}

/// `thread_ask_relay._valid`.
fn valid(row: &Value, after: i64) -> bool {
    let sequence = row
        .get("sequence")
        .filter(|s| s.is_i64() || s.is_u64())
        .and_then(Value::as_i64);
    sequence.is_some_and(|s| s > after)
        && ["message_id", "event_id", "ask_id"]
            .iter()
            .all(|key| canonical(row, key))
        && row.get("target_name").is_some_and(Value::is_string)
        && matches!(
            row.get("state").and_then(Value::as_str),
            Some("answered" | "failed")
        )
}

/// One bounded scan; adopts each returned answer's input once.
pub async fn discover<V: CoreView>(
    pass: &Pass<'_, V>,
    state: &mut State,
) -> Result<Vec<Emit>, ObserverError> {
    if !pass.binding.policy.web_mirror {
        return Ok(Vec::new());
    }
    let cursor = state.start(
        state.thread_ask_cursor,
        pass.binding.policy.switched_sequence,
    );
    let value = match pass.view.thread_ask_inputs(cursor, PAGE).await {
        Ok(value) => value,
        Err(error) if error.status == Some(404) => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let rows = value.get("inputs").and_then(Value::as_array);
    let last = value
        .get("last_sequence")
        .filter(|s| s.is_i64() || s.is_u64());
    let (Some(rows), Some(_)) = (rows.filter(|r| r.len() <= usize::from(PAGE)), last) else {
        return Ok(Vec::new());
    };
    let mut after = cursor;
    for row in rows {
        if !valid(row, after) {
            break;
        }
        let message_id = row["message_id"].as_str().unwrap_or_default();
        let sequence = row["sequence"].as_i64().unwrap_or_default();
        let target = row["target_name"].as_str().unwrap_or_default();
        let labels = adapter_exports::Watch::thread_ask(message_id, target);
        let watch = Watch {
            message_id: message_id.to_owned(),
            sequence,
            event_id: row["event_id"].as_str().map(str::to_owned),
            cursor: sequence,
            since_ms: pass.now_ms,
            runs: Vec::new(),
            excerpt: labels.excerpt,
            operator_note: None,
            thread_ask: row["ask_id"].as_str().map(str::to_owned),
            thread_name: labels.thread_name,
            internal_context: false,
            host_result: false,
            connected_app: None,
            progress: None,
        };
        let known = state
            .watches
            .iter()
            .any(|w| w.message_id == watch.message_id);
        if !known && !super::web::answered(pass, &watch) {
            state.watches.push(watch);
        }
        after = sequence;
    }
    if after != cursor {
        state.thread_ask_cursor = Some(after);
    } else {
        state.thread_ask_cursor = Some(cursor);
    }
    Ok(Vec::new())
}
