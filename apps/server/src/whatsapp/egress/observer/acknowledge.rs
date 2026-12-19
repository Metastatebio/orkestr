//! The relay's working acknowledgement as an observer slice.
//!
//! The slice follows the owner's WhatsApp inputs Core admitted for the
//! binding, reads their text once and their turn's state on every pass, and
//! runs [`Acknowledgements`]: twenty seconds after an owner input that
//! nothing covers it queues the plain acknowledgement once. The policy is
//! the binding's `acknowledgement` value ([`policy`]).

use super::super::acknowledgement::{
    self, Acknowledgements, Activity, Evidence, Group, Input, InputState, Policy,
};
use super::super::identity::{self, uuid5};
use super::view::{matching_run_ids, CoreView};
use super::{Action, ObserverError, Pass};
use serde_json::Value;
use std::collections::BTreeMap;

/// Inputs read per pass.
pub const INPUT_PAGE: u16 = 50;
/// Journal events read per page, and pages per pass.
pub const EVENT_PAGE: u16 = 100;
pub const EVENT_PAGES: usize = 20;

/// The binding's `acknowledgement` value: `{"text", "queuedText"?,
/// "language"?, "since" (RFC 3339) or "sinceMs", "forwardProgressUpdates"?,
/// "group": {"deterministicAcknowledgement", "forwardProgressUpdates"?,
/// "language"?}}`. `None` when absent or malformed (no acknowledgement).
pub fn policy(value: Option<&Value>) -> Option<(Policy, Group)> {
    let value = value?.as_object()?;
    let since_ms = match (value.get("sinceMs"), value.get("since")) {
        (Some(ms), _) => ms.as_i64()?,
        (None, Some(Value::String(since))) => parse_rfc3339_ms(since)?,
        _ => return None,
    };
    let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
    let policy = Policy {
        since_ms,
        text: text("text")?,
        queued_text: text("queuedText"),
        language: text("language"),
        forward_progress_updates: value.get("forwardProgressUpdates") != Some(&Value::Bool(false)),
    };
    acknowledgement::validate(&policy).ok()?;
    let group = value.get("group").and_then(Value::as_object);
    let group = Group {
        deterministic: group
            .and_then(|g| g.get("deterministicAcknowledgement"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        forward_progress_updates: group
            .and_then(|g| g.get("forwardProgressUpdates"))
            .and_then(Value::as_bool),
        language: group
            .and_then(|g| g.get("language"))
            .and_then(Value::as_str)
            .map(str::to_owned),
    };
    Some((policy, group))
}

/// `YYYY-MM-DDTHH:MM:SS[.fff]` with `Z` or `±HH:MM`, in milliseconds.
pub fn parse_rfc3339_ms(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    let number = |range: std::ops::Range<usize>| -> Option<i64> {
        let part = text.get(range)?;
        part.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| part.parse().ok())?
    };
    if bytes.len() < 20 || bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b'T' {
        return None;
    }
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    let (hour, minute, second) = (number(11..13)?, number(14..16)?, number(17..19)?);
    if bytes[13] != b':'
        || bytes[16] != b':'
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let mut rest = &text[19..];
    let mut millis = 0;
    if let Some(fraction) = rest.strip_prefix('.') {
        let digits = fraction.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        let padded = format!("{:0<3}", &fraction[..digits.min(3)]);
        millis = padded.parse::<i64>().ok()?;
        rest = &fraction[digits..];
    }
    let offset = match rest {
        "Z" => 0,
        _ if rest.len() == 6
            && matches!(rest.as_bytes()[0], b'+' | b'-')
            && rest.as_bytes()[3] == b':' =>
        {
            let sign = if rest.starts_with('-') { -1 } else { 1 };
            sign * (rest[1..3].parse::<i64>().ok()? * 60 + rest[4..6].parse::<i64>().ok()?)
        }
        _ => return None,
    };
    // Days from the civil date (proleptic Gregorian).
    let (y, m) = if month <= 2 {
        (year - 1, month + 9)
    } else {
        (year, month - 3)
    };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 86_400 + hour * 3600 + minute * 60 + second - offset * 60) * 1000) + millis)
}

/// One followed input.
#[derive(Clone, Debug)]
struct Followed {
    input: Input,
    event_id: String,
    runs: Vec<String>,
}

/// The slice's rebuildable state.
#[derive(Debug, Default)]
pub struct State {
    acknowledgements: Acknowledgements,
    input_cursor: i64,
    event_cursor: i64,
    followed: BTreeMap<String, Followed>,
}

/// Core evidence for one pass, read before the scheduler runs.
struct PassEvidence<'a, V> {
    pass: &'a Pass<'a, V>,
    states: BTreeMap<String, InputState>,
}

impl<V> Evidence for PassEvidence<'_, V> {
    fn covered(&mut self, input: &Input) -> bool {
        let ledger = self.pass.ledger;
        ledger.complete(&format!(
            "whatsapp-egress:reply_final:{}",
            uuid5(identity::CORE_FINAL, &input.id),
        )) || ledger.contains(
            "refusal_notice",
            &uuid5(identity::NOTICE, &input.id).to_string(),
        )
    }

    fn acknowledged(&mut self, input: &Input) -> bool {
        self.pass.ledger.contains(
            "relay_working_ack",
            &acknowledgement::identity(&input.id).to_string(),
        )
    }

    fn activity(&mut self, input: &Input) -> Activity {
        acknowledgement::activity(self.states.get(&input.id).copied().unwrap_or_default())
    }
}

/// The input's state from its matched runs: no run yet is queued.
async fn input_state<V: CoreView>(
    view: &V,
    followed: &Followed,
) -> Result<InputState, ObserverError> {
    let Some(run) = followed.runs.last() else {
        return Ok(InputState {
            queued: true,
            ..InputState::default()
        });
    };
    let status = view.execution(run, false).await?;
    let phase = status
        .as_ref()
        .and_then(|status| status.get("phase"))
        .and_then(Value::as_str)
        .unwrap_or("");
    Ok(match phase {
        "running" => InputState {
            running: true,
            ..InputState::default()
        },
        "awaiting_acceptance" | "completed" => InputState {
            answer_ready: true,
            ..InputState::default()
        },
        "" | "queued" | "starting" => InputState::default(),
        _ => InputState {
            closed: true,
            ..InputState::default()
        },
    })
}

/// One pass of the acknowledgement slice.
pub async fn step<V: CoreView>(
    pass: &Pass<'_, V>,
    state: &mut State,
) -> Result<Vec<Action>, ObserverError> {
    let Some((policy, group)) = policy(pass.binding.policy.acknowledgement.as_ref()) else {
        return Ok(Vec::new());
    };
    let now = pass.now_ms;
    state.input_cursor = state
        .input_cursor
        .max(pass.binding.policy.switched_sequence);
    let page = pass
        .view
        .whatsapp_inputs(state.input_cursor, INPUT_PAGE)
        .await?;
    for item in page["inputs"].as_array().into_iter().flatten() {
        let sequence = item["sequence"].as_i64().unwrap_or(state.input_cursor);
        state.input_cursor = state.input_cursor.max(sequence);
        let (Some(id), Some(event_id), Some(at)) = (
            item["message_id"].as_str(),
            item["event_id"].as_str(),
            item["observed_at_ms"].as_i64(),
        ) else {
            continue;
        };
        if now - at > acknowledgement::WINDOW_MS {
            continue;
        }
        let snapshot = pass.view.snapshot(Some(sequence - 1), 1).await?;
        let body = snapshot["messages"]
            .as_array()
            .and_then(|messages| messages.iter().find(|m| m["message_id"] == id))
            .and_then(|message| message["text"].as_str())
            .unwrap_or_default()
            .to_owned();
        state.followed.insert(
            id.to_owned(),
            Followed {
                input: Input {
                    id: id.to_owned(),
                    created_ms: at,
                    body,
                    owner_authored: item["author_role"] == "owner",
                },
                event_id: event_id.to_owned(),
                runs: Vec::new(),
            },
        );
    }
    state
        .followed
        .retain(|_, followed| now - followed.input.created_ms <= acknowledgement::WINDOW_MS);
    if state.followed.is_empty() {
        return Ok(Vec::new());
    }
    for _ in 0..EVENT_PAGES {
        let events = pass.view.events(state.event_cursor, EVENT_PAGE).await?;
        for followed in state.followed.values_mut() {
            for run in matching_run_ids(&events, &followed.input.id, &followed.event_id) {
                if !followed.runs.contains(&run) {
                    followed.runs.push(run);
                }
            }
        }
        if let Some(last) = events.last().and_then(|event| event["sequence"].as_i64()) {
            state.event_cursor = state.event_cursor.max(last);
        }
        if events.len() < usize::from(EVENT_PAGE) {
            break;
        }
    }
    let mut states = BTreeMap::new();
    for (id, followed) in &state.followed {
        states.insert(id.clone(), input_state(pass.view, followed).await?);
    }
    let inputs: Vec<(Input, Group)> = state
        .followed
        .values()
        .map(|followed| (followed.input.clone(), group.clone()))
        .collect();
    let mut evidence = PassEvidence { pass, states };
    state
        .acknowledgements
        .schedule(now, &inputs, &policy, &mut evidence);
    let mut actions = Vec::new();
    while let Some((id, _)) = state.acknowledgements.next_due(now) {
        let Some((input, group)) = inputs.iter().find(|(input, _)| input.id == id) else {
            state.acknowledgements.mark(&id);
            continue;
        };
        if let Some(ack) = state
            .acknowledgements
            .fire(now, input, group, &policy, &mut evidence)
        {
            actions.push(Action::queue(ack.output()));
        }
    }
    Ok(actions)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339_matches_date_parse() {
        // node -e 'console.log(Date.parse("2026-12-19T09:00:00Z"))'
        assert_eq!(
            parse_rfc3339_ms("2026-12-19T09:00:00Z"),
            Some(1_797_670_800_000)
        );
        assert_eq!(
            parse_rfc3339_ms("2026-12-19T10:00:00.5+01:00"),
            Some(1_797_670_800_500)
        );
        assert_eq!(parse_rfc3339_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339_ms("2026-13-01T00:00:00Z"), None);
        let value = serde_json::json!({"text": "Got it", "since": "2026-12-19T09:00:00Z",
            "group": {"deterministicAcknowledgement": true}});
        let (policy, group) = policy(Some(&value)).unwrap();
        assert!(group.deterministic && policy.forward_progress_updates);
        assert_eq!(policy.since_ms, 1_797_670_800_000);
        assert!(super::policy(Some(&serde_json::json!({"text": " "}))).is_none());
    }
}
