//! Timer occurrences and task ledger system continuations Core admitted in
//! the conversation (`Worker.discover_timers`, `timer_inputs`,
//! `Ledger.enqueue_timer`). Each is awaited like a person's input and its
//! accepted answer goes out on the timer path.
//!
//! The adapter adopted a held occurrence only when a release cut held it,
//! to keep its serial queue moving. Core keeps no queue here: every listed
//! occurrence is awaited, and only a canonical acceptance produces output.

use super::super::{CoreView, ObserverError, Pass};
use super::accepted::refused;
use super::inputs::{drive_all, InputWatch, Origin};
use super::{Emit, State};
use serde_json::Value;

/// `worker.TIMER_PAGE`.
pub const TIMER_PAGE: u16 = 50;
const TIMER_KEYS: [&str; 4] = ["message_id", "event_id", "namespace", "claim_id"];
const LEDGER_KEYS: [&str; 4] = ["message_id", "event_id", "continuation_id", "task_ref"];

/// `Worker.timer_inputs`: the listed rows after `after`, shape-checked.
pub async fn timer_inputs<V: CoreView>(
    view: &V,
    after: i64,
    limit: u16,
) -> Result<Vec<Value>, ObserverError> {
    let value = view.timer_inputs(after, limit, true).await?;
    let rows = value
        .get("inputs")
        .and_then(Value::as_array)
        .filter(|rows| rows.len() <= usize::from(limit))
        .ok_or_else(|| refused("timer_inputs_shape"))?;
    let mut previous = after;
    for row in rows {
        let ledger = row.get("origin").and_then(Value::as_str) == Some("ledger");
        let (prefix, keys) = if ledger {
            ("ledger-system:", LEDGER_KEYS)
        } else {
            ("timer:", TIMER_KEYS)
        };
        let sequence = row.get("sequence").filter(|s| s.is_i64() || s.is_u64());
        let key_ok = row
            .get("request_key")
            .and_then(Value::as_str)
            // Or Core's continuation of its cut turn.
            .is_some_and(|key| key.starts_with(prefix) || key.starts_with("release-continue:"));
        let ids_ok = keys.iter().all(|key| {
            row.get(*key)
                .and_then(Value::as_str)
                .is_some_and(|value| !value.is_empty())
        });
        match sequence.and_then(Value::as_i64) {
            Some(sequence) if sequence > previous && key_ok && ids_ok => previous = sequence,
            _ => return Err(refused("timer_inputs_shape")),
        }
    }
    Ok(rows.clone())
}

fn watch(row: &Value, since_ms: i64) -> InputWatch {
    let text = |key: &str| row.get(key).and_then(Value::as_str).unwrap_or_default();
    let label = row
        .get("label")
        .and_then(Value::as_str)
        .filter(|l| !l.is_empty());
    let origin = if text("origin") == "ledger" {
        Origin::Ledger {
            label: super::super::super::text::take_chars(
                label.unwrap_or("Automatic continuation"),
                super::super::super::adapter_exports::TIMER_TEXT_LIMIT,
            ),
        }
    } else {
        Origin::Timer {
            claim_id: text("claim_id").to_owned(),
            source_timer_id: text("source_timer_id").to_owned(),
            label: label.unwrap_or("Scheduled task").to_owned(),
        }
    };
    InputWatch::new(
        text("message_id"),
        text("event_id"),
        row.get("sequence")
            .and_then(Value::as_i64)
            .unwrap_or_default(),
        since_ms,
        origin,
    )
}

/// Adopt rows listed after the cursor (the switch sequence at first).
pub async fn discover<V: CoreView>(
    pass: &Pass<'_, V>,
    state: &mut State,
) -> Result<Vec<Emit>, ObserverError> {
    let mut start = state.start(state.timer_cursor, pass.binding.policy.switched_sequence);
    loop {
        let rows = timer_inputs(pass.view, start, TIMER_PAGE).await?;
        for row in &rows {
            let adopted = watch(row, pass.now_ms);
            if !state
                .timers
                .iter()
                .any(|known| known.message_id == adopted.message_id)
            {
                state.timers.push(adopted);
            }
            start = row.get("sequence").and_then(Value::as_i64).unwrap_or(start);
        }
        state.timer_cursor = Some(start);
        if rows.len() < usize::from(TIMER_PAGE) {
            break;
        }
    }
    Ok(Vec::new())
}

/// Drive every awaited timer-shaped input.
pub async fn drive<V: CoreView>(
    pass: &Pass<'_, V>,
    state: &mut State,
) -> Result<Vec<Emit>, ObserverError> {
    drive_all(pass, &mut state.timers).await
}
