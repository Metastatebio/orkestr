//! What Core already produced for a binding, rebuilt from the egress store.
//!
//! The adapter kept its exports in a private ledger. Core derives the same
//! facts from `whatsapp_sends` by the deterministic output identity: which
//! outputs exist, when each was queued and what the sender proved about it.
//! The view is an in-memory cache; [`EgressLedger::refresh`] reads only new
//! sends and parts whose state may still change, and a fresh view rebuilds
//! everything after a restart.

use super::super::{identity, inrun::progress};
use super::Binding;
use orkestr_v2_application::runtime::Result;
use orkestr_v2_store_sqlite::whatsapp_egress::{EgressRecord, MAX_EFFECTS, MAX_LEDGER_PAGE};
use std::collections::BTreeMap;

/// One output (all parts of one effect) as the sender sees it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EgressOutput {
    pub effect: String,
    pub kind: String,
    pub identity: String,
    /// When the first part was queued.
    pub created_ms: i64,
    /// Part states in part order.
    pub states: Vec<String>,
    /// Every part was refused before any attempt (withdrawn).
    pub withdrawn: bool,
    /// Any part has a sender attempt.
    pub attempted: bool,
    /// Earliest provider acceptance of any part.
    pub accepted_ms: Option<i64>,
    /// Earliest delivered or read receipt of any part.
    pub delivered_ms: Option<i64>,
}

impl EgressOutput {
    /// Nothing more can happen to this output.
    pub fn settled(&self) -> bool {
        self.states.iter().all(|state| {
            matches!(
                state.as_str(),
                "delivered" | "read" | "marked_read" | "refused"
            )
        })
    }
}

impl EgressOutput {
    /// No part left Core yet and none was given up.
    pub fn unsent(&self) -> bool {
        !self.attempted && !self.settled()
    }

    /// When the chat got it, or when it was queued, in seconds.
    pub fn shown_at(&self) -> f64 {
        let at = self.accepted_ms.or(self.delivered_ms);
        at.unwrap_or(self.created_ms) as f64 / 1000.0
    }
}

/// Take the progress notes the send rows hold into the rhythm: every payload
/// of `fresh` that has a row counts as sent (a restart lost it), and the last
/// note counts from when the chat got it. Returns the notes that did not
/// leave Core yet: the next one replaces them.
pub(super) fn recall_progress(
    seen: &mut Vec<String>,
    at: &mut Option<f64>,
    fresh: impl IntoIterator<Item = String>,
    output: impl Fn(&str) -> Option<EgressOutput>,
) -> Vec<String> {
    for payload in fresh {
        if !seen.contains(&payload) && output(&payload).is_some() {
            seen.push(payload);
        }
    }
    let mut unsent = Vec::new();
    for sent in seen.iter().filter_map(|payload| output(payload)) {
        *at = Some(at.unwrap_or(f64::NEG_INFINITY).max(sent.shown_at()));
        if sent.unsent() {
            unsent.push(sent.effect);
        }
    }
    unsent
}

/// The binding's outputs keyed by effect ID.
#[derive(Clone, Debug, Default)]
pub struct EgressLedger {
    records: BTreeMap<String, Vec<EgressRecord>>,
    last_sequence: i64,
}

fn open_state(record: &EgressRecord) -> bool {
    !matches!(
        record.state.as_str(),
        "delivered" | "read" | "marked_read" | "refused"
    )
}

impl EgressLedger {
    /// Build from records (tests and replays).
    pub fn from_records(records: impl IntoIterator<Item = EgressRecord>) -> Self {
        let mut ledger = Self::default();
        ledger.absorb(records);
        ledger
    }

    fn absorb(&mut self, records: impl IntoIterator<Item = EgressRecord>) {
        for record in records {
            self.last_sequence = self.last_sequence.max(record.sequence);
            let parts = self.records.entry(record.effect.clone()).or_default();
            match parts.iter_mut().find(|part| part.send_id == record.send_id) {
                Some(part) => *part = record,
                None => {
                    parts.push(record);
                    parts.sort_by_key(|part| part.part_index);
                }
            }
        }
    }

    /// Whether any queued part is still waiting for its delivery state.
    pub fn has_unsettled(&self) -> bool {
        self.records.values().flatten().any(open_state)
    }

    /// Read new sends and the parts whose state may still change.
    pub async fn refresh(&mut self, binding: &Binding<'_>) -> Result<()> {
        loop {
            let page = binding
                .producer_store
                .whatsapp_egress_ledger(
                    binding.credential,
                    binding.producer,
                    &binding.scope,
                    self.last_sequence,
                    MAX_LEDGER_PAGE,
                )
                .await?;
            let full = page.len() == usize::from(MAX_LEDGER_PAGE);
            self.absorb(page);
            if !full {
                break;
            }
        }
        let open: Vec<String> = self
            .records
            .iter()
            .filter(|(_, parts)| {
                parts.iter().any(open_state)
                    || (parts.len() == super::super::producer::PARTS_PER_INPUT
                        && parts[0].output_parts.is_none())
            })
            .map(|(effect, _)| effect.clone())
            .collect();
        for chunk in open.chunks(MAX_EFFECTS) {
            let records = binding
                .producer_store
                .whatsapp_egress_outputs(
                    binding.credential,
                    binding.producer,
                    &binding.scope,
                    chunk,
                )
                .await?;
            self.absorb(records);
        }
        Ok(())
    }

    /// The output queued under `effect`.
    pub fn output(&self, effect: &str) -> Option<EgressOutput> {
        let parts = self.records.get(effect)?;
        let first = parts.first()?;
        Some(EgressOutput {
            effect: effect.to_owned(),
            kind: first.kind.clone().unwrap_or_default(),
            identity: first.identity.clone().unwrap_or_default(),
            created_ms: parts.iter().map(|p| p.created_ms).min().unwrap_or_default(),
            states: parts.iter().map(|p| p.state.clone()).collect(),
            withdrawn: parts.iter().all(|p| p.state == "refused" && !p.attempted),
            attempted: parts.iter().any(|p| p.attempted),
            accepted_ms: parts.iter().filter_map(|p| p.accepted_ms).min(),
            delivered_ms: parts.iter().filter_map(|p| p.delivered_ms).min(),
        })
    }

    /// The relay outcome of an input's progress payload. The outer option
    /// distinguishes a payload that never exported from an outstanding send.
    pub(super) fn progress_outcome(
        &self,
        input: &str,
        payload: &str,
    ) -> Option<Option<&'static str>> {
        let output = self.progress_output(input, payload)?;
        Some(if output.accepted_ms.or(output.delivered_ms).is_some() {
            Some("delivered")
        } else if output.withdrawn {
            Some("superseded")
        } else if output
            .states
            .iter()
            .any(|state| state == "terminal_unknown")
        {
            Some("uncertain")
        } else if output.settled() {
            Some("failed")
        } else {
            None
        })
    }

    /// The progress note of `payload` for an awaited web answer.
    pub(super) fn web_progress_output(
        &self,
        watch: &super::super::adapter_exports::Watch,
        payload: &str,
    ) -> Option<EgressOutput> {
        let id = super::super::adapter_exports::web_progress_id(watch, payload);
        self.output(&format!("whatsapp-egress:web_progress:{id}"))
    }

    pub(super) fn progress_output(&self, input: &str, payload: &str) -> Option<EgressOutput> {
        let key = progress::input_source_key(input, payload);
        let id = identity::uuid5(identity::NOTICE, &key);
        self.output(&format!("whatsapp-egress:progress_note:{id}"))
    }

    /// Whether all parts of an output of `kind` and `identity` were queued.
    pub fn contains(&self, kind: &str, identity: &str) -> bool {
        self.complete(&format!("whatsapp-egress:{kind}:{identity}"))
    }

    /// All parts of a logical output were queued, including numbered groups.
    pub fn complete(&self, effect: &str) -> bool {
        use super::super::producer::PARTS_PER_INPUT;
        let Some(first) = self.records.get(effect) else {
            return false;
        };
        let Some(total) = first[0].output_parts else {
            // Before grouped receipts, a full first group could have a tail.
            return first.len() < PARTS_PER_INPUT;
        };
        let Ok(total) = usize::try_from(total) else {
            return false;
        };
        total != 0
            && (0..total.div_ceil(PARTS_PER_INPUT)).all(|group| {
                let count = (total - group * PARTS_PER_INPUT).min(PARTS_PER_INPUT);
                let records = if group == 0 {
                    Some(first)
                } else {
                    self.records.get(&format!("{effect}#{group}"))
                };
                records.is_some_and(|records| {
                    records.len() == count
                        && records
                            .iter()
                            .enumerate()
                            .all(|(index, record)| record.part_index == index as i64)
                })
            })
    }

    /// Every output of `kind`, oldest first.
    pub fn outputs_of<'a>(&'a self, kind: &'a str) -> impl Iterator<Item = EgressOutput> + 'a {
        let mut outputs: Vec<EgressOutput> = self
            .records
            .iter()
            .filter(|(_, parts)| parts.first().and_then(|p| p.kind.as_deref()) == Some(kind))
            .filter_map(|(effect, _)| self.output(effect))
            .collect();
        outputs.sort_by_key(|output| output.created_ms);
        outputs.into_iter()
    }

    /// The highest send sequence seen.
    pub fn last_sequence(&self) -> i64 {
        self.last_sequence
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(send: &str, effect: &str, part: i64, sequence: i64, state: &str) -> EgressRecord {
        let (kind, identity) = orkestr_v2_store_sqlite::whatsapp_egress::parse_effect(effect)
            .map(|(k, i)| (Some(k.to_owned()), Some(i.to_owned())))
            .unwrap_or((None, None));
        EgressRecord {
            send_id: send.into(),
            sequence,
            effect: effect.into(),
            kind,
            identity,
            source_namespace: "ns".into(),
            source_identity: "id".into(),
            part_index: part,
            output_parts: None,
            state: state.into(),
            created_ms: 100 + sequence,
            updated_ms: 100 + sequence,
            attempted: state != "queued" && state != "refused",
            accepted_ms: None,
            delivered_ms: (state == "delivered").then_some(500),
        }
    }

    #[test]
    fn progress_receipts_distinguish_delivered_outstanding_and_unexported() {
        let effect = |payload| {
            let key = progress::input_source_key("input", payload);
            format!(
                "whatsapp-egress:progress_note:{}",
                identity::uuid5(identity::NOTICE, &key)
            )
        };
        let mut accepted = record("a", &effect("accepted"), 0, 1, "provider_accepted");
        accepted.accepted_ms = Some(500);
        let ledger = EgressLedger::from_records([
            accepted,
            record("b", &effect("delivered"), 0, 2, "delivered"),
            record("c", &effect("waiting"), 0, 3, "queued"),
            record("d", &effect("uncertain"), 0, 4, "terminal_unknown"),
        ]);
        assert_eq!(
            ledger.progress_outcome("input", "accepted"),
            Some(Some("delivered"))
        );
        assert_eq!(
            ledger.progress_outcome("input", "delivered"),
            Some(Some("delivered"))
        );
        assert_eq!(ledger.progress_outcome("input", "waiting"), Some(None));
        assert_eq!(
            ledger.progress_outcome("input", "uncertain"),
            Some(Some("uncertain"))
        );
        assert_eq!(ledger.progress_outcome("input", "unknown"), None);
    }

    #[test]
    fn complete_final_requires_every_record_even_after_a_ledger_rebuild() {
        let effect = "whatsapp-egress:reply_final:fixture";
        let tail = format!("{effect}#1");
        let records = (0..10)
            .map(|part| {
                let mut item = record(
                    &format!("send-{part}"),
                    if part < 9 { effect } else { &tail },
                    part % 9,
                    part + 1,
                    "queued",
                );
                item.output_parts = (part < 9).then_some(10);
                item
            })
            .collect::<Vec<_>>();
        for count in 0..=records.len() {
            let ledger = EgressLedger::from_records(records[..count].iter().cloned());
            assert_eq!(
                ledger.contains("reply_final", "fixture"),
                count == records.len()
            );
        }
    }

    #[test]
    fn outputs_group_parts_by_effect() {
        let ledger = EgressLedger::from_records([
            record("a", "whatsapp-egress:heartbeat:h1", 0, 1, "refused"),
            record("b", "whatsapp-egress:web_answer:w1", 1, 3, "queued"),
            record("c", "whatsapp-egress:web_answer:w1", 0, 2, "delivered"),
        ]);
        assert!(ledger.contains("heartbeat", "h1"));
        let heartbeat = ledger.output("whatsapp-egress:heartbeat:h1").unwrap();
        assert!(heartbeat.withdrawn && heartbeat.settled());
        let answer = ledger.output("whatsapp-egress:web_answer:w1").unwrap();
        assert_eq!(answer.states, vec!["delivered", "queued"]);
        assert_eq!((answer.created_ms, answer.delivered_ms), (102, Some(500)));
        assert!(!answer.settled() && answer.attempted && !answer.withdrawn);
        assert_eq!(ledger.outputs_of("web_answer").count(), 1);
        assert_eq!(ledger.last_sequence(), 3);
    }
}
