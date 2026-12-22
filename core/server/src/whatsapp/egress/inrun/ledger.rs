//! The chat's outputs as the in-run rules see them, and the reads and
//! retirements they make over that list.
//!
//! One [`Record`] stands for one output of the chat, in the order the outputs
//! were made: its identity, the input it belongs to, what it is, its text,
//! when it was made and what the sender reported. The functions here are the
//! exact reads of `activity.py` and `deep_updates.py` (quiet-spell evidence,
//! the chat's status slot, answers in transit) and the retirements a final
//! causes. Callers build the list from the egress store; the contract test
//! builds it from the replayed adapter ledger.

/// A transport outcome the sender reported for an output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Delivered,
    Suppressed,
    NoReply,
    Failed,
    Uncertain,
    /// Retired before it was sent.
    Superseded,
}

impl Outcome {
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "delivered" => Self::Delivered,
            "suppressed" => Self::Suppressed,
            "no_reply" => Self::NoReply,
            "failed" => Self::Failed,
            "uncertain" => Self::Uncertain,
            "superseded" => Self::Superseded,
            _ => return None,
        })
    }

    /// `ledger.TERMINAL`: an outcome that settles a final.
    pub fn terminal(self) -> bool {
        matches!(
            self,
            Self::Delivered | Self::Suppressed | Self::NoReply | Self::Failed
        )
    }
}

/// What one output is.
#[derive(Clone, Debug, PartialEq)]
pub enum RecordKind {
    /// The final (answer or closing notice) of a chat input: a person's
    /// WhatsApp input or a locally made request.
    ChatFinal,
    /// The final of a timer or other non-chat input.
    OtherFinal,
    /// A progress note of the input (`progress:` source key).
    ProgressNote,
    /// An `Update:` line of the input (`update:` source key).
    Update,
    /// Any other progress-kind output of the input (continuation notices).
    OtherProgress,
    /// A status line on its own `Status` parent (heartbeat, activity notice,
    /// work notice). `heartbeat` marks lines a person's answer withdraws;
    /// `until` is the evidence deadline of a work notice.
    Status { heartbeat: bool, until: Option<f64> },
    /// The group copy of the `Update:` line with export ID `update`.
    UpdateCopy { update: String },
    /// A question post of payload `payload`.
    Question { payload: String },
    /// A web progress note or any other pseudo output.
    Other,
}

impl RecordKind {
    /// Exported as kind `progress` under the input itself.
    pub fn progress(&self) -> bool {
        matches!(
            self,
            Self::ProgressNote | Self::Update | Self::OtherProgress
        )
    }
}

/// The sender's report on an output.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ack {
    /// `activity.delivered_at`: when a definite delivery receipt says it was
    /// delivered, else `None`.
    pub delivered_at: Option<f64>,
}

/// One output of the chat.
#[derive(Clone, Debug, PartialEq)]
pub struct Record {
    pub export_id: String,
    pub source_key: String,
    /// The input the output is listed under: the person's input for route
    /// outputs, the pseudo parent for status lines, copies and questions.
    pub input: String,
    /// The input a status line, group copy or question reports on.
    pub reports_on: Option<String>,
    pub kind: RecordKind,
    /// The exported text; `None` once pruned.
    pub text: Option<String>,
    pub created_at: f64,
    pub outcome: Option<Outcome>,
    pub ack: Option<Ack>,
    /// The output's input is settled (its final reported, or it was retired).
    pub settled: bool,
}

/// `activity.NOTICE_PREFIXES`.
const NOTICE_PREFIXES: [&str; 3] = ["stalled:", "heartbeat:", "continued:"];
/// `activity.CHAT_FINAL_ROWS`.
pub const CHAT_FINAL_ROWS: usize = 16;

/// `activity.delivered_times`: when the chat saw a message for `input` (its
/// own outputs and its question posts, never a status line), up to `now`.
pub fn delivered_times(
    records: &[Record],
    input: &str,
    questions: &[String],
    now: f64,
) -> Vec<f64> {
    records
        .iter()
        .filter(|record| {
            if NOTICE_PREFIXES
                .iter()
                .any(|prefix| record.source_key.starts_with(prefix))
            {
                return false;
            }
            record.input == input
                || matches!(&record.kind, RecordKind::Question { payload } if questions.contains(payload))
        })
        .filter_map(|record| record.ack.and_then(|ack| ack.delivered_at))
        .filter(|at| *at <= now)
        .collect()
}

fn final_export(kind: &RecordKind) -> bool {
    !kind.progress()
}

/// The final-export half of `activity.has_final`.
pub fn has_final_export(records: &[Record], input: &str) -> bool {
    records
        .iter()
        .any(|record| record.input == input && final_export(&record.kind))
}

/// `activity.chat_answers`: delivery times of the chat's recent answers in
/// `[since, now]`, and whether one is still unreported.
pub fn chat_answers(records: &[Record], since: f64, now: f64) -> (Vec<f64>, bool) {
    let mut times = Vec::new();
    let mut pending = false;
    for record in records
        .iter()
        .rev()
        .filter(|record| record.kind == RecordKind::ChatFinal)
        .take(CHAT_FINAL_ROWS)
    {
        if record.outcome.is_none() {
            pending = true;
            continue;
        }
        if let Some(at) = record.ack.and_then(|ack| ack.delivered_at) {
            if since <= at && at <= now {
                times.push(at);
            }
        }
    }
    (times, pending)
}

/// `deep_updates.pending`: an `Update:` line of `input` is not reported yet.
pub fn update_pending(records: &[Record], input: &str) -> bool {
    records.iter().any(|record| {
        record.input == input && record.kind == RecordKind::Update && record.outcome.is_none()
    })
}

/// `activity.status_slot_free`: at most one status line per chat per
/// `spacing`, none within `spacing` of a delivered work notice
/// (`work_delivered`), and one unresolved status line per binding.
pub fn status_slot_free(
    records: &[Record],
    work_delivered: Option<f64>,
    now: f64,
    spacing: f64,
) -> bool {
    let last = records
        .iter()
        .rev()
        .find(|record| matches!(record.kind, RecordKind::Status { .. }));
    if last.is_some_and(|record| now - record.created_at < spacing) {
        return false;
    }
    if work_delivered.is_some_and(|stamp| 0.0 <= now - stamp && now - stamp < spacing) {
        return false;
    }
    !records.iter().any(|record| {
        let until = match record.kind {
            RecordKind::Status { until, .. } => until,
            _ if record.source_key.starts_with("heartbeat:")
                || record.source_key.starts_with("stalled:") =>
            {
                None
            }
            _ => return false,
        };
        matches!(record.outcome, None | Some(Outcome::Uncertain))
            && until.unwrap_or(now + 1.0) > now
    })
}

/// `Ledger.add_progress`'s count: progress notes exported for `input`.
pub fn progress_notes(records: &[Record], input: &str) -> usize {
    records
        .iter()
        .filter(|record| {
            record.input == input
                && record.kind.progress()
                && !["stalled:", "heartbeat:", "continued:", "update:"]
                    .iter()
                    .any(|prefix| record.source_key.starts_with(prefix))
        })
        .count()
}

/// The texts of `input`'s progress-kind outputs (`deep_updates._sent_before`).
pub fn progress_texts<'a>(
    records: &'a [Record],
    input: &str,
) -> impl Iterator<Item = &'a str> + 'a {
    let input = input.to_owned();
    records
        .iter()
        .filter(move |record| record.input == input && record.kind.progress())
        .filter_map(|record| record.text.as_deref())
}

/// The question post of `payload` exists.
pub fn question_exported(records: &[Record], payload: &str) -> bool {
    records
        .iter()
        .any(|record| matches!(&record.kind, RecordKind::Question { payload: p } if p == payload))
}

fn retire(record: &mut Record) -> Option<String> {
    if record.outcome.is_none() && record.ack.is_none() {
        record.outcome = Some(Outcome::Superseded);
        Some(record.source_key.clone())
    } else {
        None
    }
}

/// `activity.withdraw_heartbeats`: an answer final of a chat input was just
/// exported, so every heartbeat line not reported yet is retired. Returns
/// the retired source keys.
pub fn withdraw_heartbeats(records: &mut [Record]) -> Vec<String> {
    let mut retired = Vec::new();
    for record in records.iter_mut() {
        if matches!(
            record.kind,
            RecordKind::Status {
                heartbeat: true,
                ..
            }
        ) && !record.settled
        {
            if let Some(key) = retire(record) {
                record.settled = true;
                retired.push(key);
            }
        }
    }
    retired
}

/// `deep_updates.withdraw`: a final of `input` was just exported, so its
/// unreported `Update:` lines and their unreported group copies are retired.
pub fn withdraw_updates(records: &mut [Record], input: &str) -> Vec<String> {
    let updates: Vec<String> = records
        .iter()
        .filter(|record| record.input == input && record.kind == RecordKind::Update)
        .map(|record| record.export_id.clone())
        .collect();
    let mut retired = Vec::new();
    for update in updates {
        if let Some(record) = records.iter_mut().find(|record| record.export_id == update) {
            retired.extend(retire(record));
        }
        if let Some(copy) = records.iter_mut().find(
            |record| matches!(&record.kind, RecordKind::UpdateCopy { update: u } if *u == update),
        ) {
            if let Some(key) = retire(copy) {
                copy.settled = true;
                retired.push(key);
            }
        }
    }
    retired
}

/// `Ledger._settle`'s retirement: the final of `input` has a terminal
/// outcome, so its progress outputs not reported yet (or uncertain) are
/// retired. Returns the retired source keys.
pub fn settle(records: &mut [Record], input: &str) -> Vec<String> {
    let mut retired = Vec::new();
    for record in records.iter_mut() {
        if record.input == input {
            if record.kind.progress() && matches!(record.outcome, None | Some(Outcome::Uncertain)) {
                record.outcome = Some(Outcome::Superseded);
                retired.push(record.source_key.clone());
            }
            // The settled input's texts are pruned.
            record.text = None;
            record.settled = true;
        }
    }
    retired
}
