//! One-way thread work notices and the work-status admission.
//!
//! Every [`POLL_S`] the observer reads the conversation's work activity
//! (`/ledger/whatsapp-activity`) and compares each task's state signature with
//! its baseline: a started, finished, decision, blocked or waiting task gets
//! one line, a running task again every [`INTERVAL_S`]. Lines go out at most
//! [`MAX_LINES`] per message, one status message per chat every
//! [`SPACING_S`], never while an answer is in transit. A non-running
//! transition speaks only while the baseline is fresh, so a first adoption or
//! a long outage never announces a backlog.
//!
//! A queued notice is sent only after [`WorkNotices::admit`] binds it to
//! unchanged evidence within its deadline (at most [`INTERVAL_S`] after it was
//! issued); changed or expired evidence withdraws it. Delivery receipts move
//! the per-task cursor; an unresolved send fences the same transition. A
//! coordinator background post (`codex-coordinator-background-<ts>-<hex>`)
//! carries the same deadline and is admitted by [`admit_background_post`].
//!
//! The baseline, receipts and fences are a cache a restart drops: the next
//! pass is a first adoption, and a notice queued before the restart is never
//! admitted and expires.

use super::kinds;
use super::producer::Output;
use super::text::py_strip;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::LazyLock;
use uuid::Uuid;

pub const POLL_S: f64 = 60.0;
pub const INTERVAL_S: f64 = 300.0;
pub const SPACING_S: f64 = 30.0;
pub const MAX_LINES: usize = 5;
pub const MAX_ROWS: usize = 32;
/// Reported states, in the order their lines are sent.
pub const STATES: [&str; 5] = ["decision", "blocked", "verified", "waiting", "running"];
/// Request key prefix of a coordinator background post.
pub const BACKGROUND_PREFIX: &str = "codex-coordinator-background-";

/// One validated activity row.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Row {
    pub task: String,
    pub state: String,
    pub title: String,
    pub actor: Option<String>,
    pub detail: Option<String>,
    pub result: Option<String>,
    pub progress_ms: Option<i64>,
    pub expires_ms: Option<i64>,
}

/// The activity page could not be trusted; nothing is inferred from it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InvalidPage;

/// `str.isprintable()`: no character of category Other or Separator except
/// the ASCII space.
static PRINTABLE: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
    fancy_regex::Regex::new(r"^(?:[^\p{C}\p{Z}]| )*$").expect("valid printable pattern")
});

fn text_field(value: &Value, required: bool) -> Result<Option<String>, InvalidPage> {
    match value {
        Value::Null if !required => Ok(None),
        Value::String(text)
            if !py_strip(text).is_empty()
                && text.chars().count() <= 160
                && PRINTABLE.is_match(text).unwrap_or(false) =>
        {
            Ok(Some(text.clone()))
        }
        _ => Err(InvalidPage),
    }
}

/// A JSON integer that Python reads as `int` (not a bool, not a float).
fn int_field(value: &Value) -> Result<Option<i64>, InvalidPage> {
    match value {
        Value::Null => Ok(None),
        Value::Number(number) => number.as_i64().map(Some).ok_or(InvalidPage),
        _ => Err(InvalidPage),
    }
}

/// `work_notices._validate`: the page's rows that have not expired, `None`
/// when the page reports no rows (disabled or unenrolled), or an error for
/// any malformed page.
pub fn validate(
    page: &Value,
    conversation: &str,
    now: f64,
) -> Result<Option<Vec<Row>>, InvalidPage> {
    let page = page.as_object().ok_or(InvalidPage)?;
    if page.get("conversation_id").and_then(Value::as_str) != Some(conversation) {
        return Err(InvalidPage);
    }
    let rows = match page.get("rows").ok_or(InvalidPage)? {
        Value::Null => return Ok(None),
        Value::Array(rows) if rows.len() <= MAX_ROWS => rows,
        _ => return Err(InvalidPage),
    };
    let mut out: Vec<Row> = Vec::with_capacity(rows.len());
    for row in rows {
        let task = row.get("task").and_then(Value::as_str).ok_or(InvalidPage)?;
        let canonical = Uuid::parse_str(task)
            .map(|id| id.hyphenated().to_string() == task)
            .unwrap_or(false);
        let state = row
            .get("state")
            .and_then(Value::as_str)
            .ok_or(InvalidPage)?;
        if !canonical || out.iter().any(|r| r.task == task) || !STATES.contains(&state) {
            return Err(InvalidPage);
        }
        let field = |name: &str| row.get(name).unwrap_or(&Value::Null);
        let title = text_field(row.get("title").ok_or(InvalidPage)?, true)?.unwrap_or_default();
        let actor = text_field(field("actor"), false)?;
        let detail = text_field(field("detail"), false)?;
        let result = text_field(field("result"), false)?;
        let progress_ms = int_field(field("progress_ms"))?;
        if progress_ms.is_some_and(|stamp| !(stamp > 0 && stamp as f64 <= now * 1000.0)) {
            return Err(InvalidPage);
        }
        let expires_ms = int_field(field("expires_ms"))?;
        if matches!(state, "running" | "verified") && expires_ms.unwrap_or(0) == 0 {
            return Err(InvalidPage);
        }
        out.push(Row {
            task: task.to_owned(),
            state: state.to_owned(),
            title,
            actor,
            detail,
            result,
            progress_ms,
            expires_ms,
        });
    }
    out.retain(|row| {
        row.expires_ms
            .is_none_or(|expiry| expiry as f64 > now * 1000.0)
    });
    Ok(Some(out))
}

/// Python `json.dumps` of one string (ASCII only, `\uXXXX` escapes).
fn py_json_string(text: &str, out: &mut String) {
    out.push('"');
    for unit in text.encode_utf16() {
        match unit {
            0x22 => out.push_str("\\\""),
            0x5c => out.push_str("\\\\"),
            0x0a => out.push_str("\\n"),
            0x0d => out.push_str("\\r"),
            0x09 => out.push_str("\\t"),
            0x08 => out.push_str("\\b"),
            0x0c => out.push_str("\\f"),
            0x20..=0x7e => out.push(unit as u8 as char),
            _ => out.push_str(&format!("\\u{unit:04x}")),
        }
    }
    out.push('"');
}

/// `work_notices._signature`: SHA-256 of `json.dumps([state, title, actor,
/// detail(, progress_ms when verified)])`. A heartbeat renewal or a changed
/// result is not a transition.
pub fn signature(row: &Row) -> String {
    let mut json = String::from("[");
    let fields = [
        Some(&row.state),
        Some(&row.title),
        row.actor.as_ref(),
        row.detail.as_ref(),
    ];
    for (index, field) in fields.iter().enumerate() {
        if index > 0 {
            json.push_str(", ");
        }
        match field {
            Some(text) => py_json_string(text, &mut json),
            None => json.push_str("null"),
        }
    }
    if row.state == "verified" {
        match row.progress_ms {
            Some(stamp) => json.push_str(&format!(", {stamp}")),
            None => json.push_str(", null"),
        }
    }
    json.push(']');
    format!("{:x}", Sha256::digest(json.as_bytes()))
}

/// What the baseline knows about one task.
#[derive(Clone, Debug, PartialEq)]
pub struct Mark {
    pub state: String,
    pub signature: String,
    /// When the mark was taken or confirmed.
    pub at: f64,
    /// The issue time of the notice whose receipt confirmed it.
    pub seq: Option<f64>,
}

/// `work_notices._line`: the line for one row against its mark, if any.
pub fn line(row: &Row, previous: Option<&Mark>, now: f64) -> Option<String> {
    let unchanged = previous.is_some_and(|mark| mark.signature == signature(row));
    let title = &row.title;
    if row.state == "running" {
        let Some(previous) = previous.filter(|_| unchanged) else {
            return Some(format!("🔵 Started · {title}"));
        };
        if now - previous.at < INTERVAL_S {
            return None;
        }
        let progress = row.progress_ms.unwrap_or(0) as f64;
        return Some(match &row.result {
            Some(result) if progress > previous.at * 1000.0 => {
                format!("🔵 Still working · {title} · Verified · {result}")
            }
            _ => format!("🔵 Still working · {title} · No new verified result yet"),
        });
    }
    if unchanged {
        return None;
    }
    match row.state.as_str() {
        "verified" => {
            return Some(match &row.result {
                Some(result) => format!("🟢 Finished · {title} · {result}"),
                None => format!("🟢 Finished · {title}"),
            })
        }
        "decision" => {
            return Some(format!(
                "🟠 Needs you · {title} · Open the request in this thread"
            ))
        }
        _ => {}
    }
    let detail = row
        .detail
        .as_deref()
        .filter(|detail| !matches!(*detail, "Paused" | "Status unavailable" | "Planned"))?;
    if detail.starts_with("Next ·") || detail == "No active run" {
        let was_running = previous.is_some_and(|mark| mark.state == "running");
        return was_running.then(|| {
            let shown = if detail.starts_with("Next ·") {
                detail
            } else {
                "No verified completion recorded"
            };
            format!("🟡 No active run · {title} · {shown}")
        });
    }
    let label = if row.state == "blocked" {
        "🔴 Blocked"
    } else {
        "🟡 Waiting"
    };
    let actor = row.actor.as_deref().unwrap_or("Responsibility unrecorded");
    Some(format!("{label} · {title} · {actor} · {detail}"))
}

/// One queued work notice and the evidence its admission is bound to.
#[derive(Clone, Debug, PartialEq)]
pub struct Notice {
    /// The output identity (the adapter's export ID).
    pub export_id: Uuid,
    /// The first line's task: the notice's pseudo parent.
    pub parent: String,
    pub text: String,
    pub issued: f64,
    pub until: f64,
    pub running: bool,
    /// Task -> signature at issue.
    pub observed: BTreeMap<String, String>,
    /// Task -> state at issue.
    pub states: BTreeMap<String, String>,
    /// Admitted for its send.
    pub claimed: bool,
    /// `None` while pending, else `delivered`, `uncertain`, `failed` or
    /// `superseded` (withdrawn).
    pub outcome: Option<&'static str>,
}

impl Notice {
    /// The deadline the relay checks (`workDeadlineMs`).
    pub fn deadline_ms(&self) -> i64 {
        (self.until * 1000.0) as i64
    }

    /// The output: one status message, plain lines (the relay adds the footer).
    pub fn output(&self) -> Output {
        Output {
            kind: kinds::kind("work_notice").expect("registered work notice kind"),
            export_id: self.export_id,
            parts: vec![self.text.clone()],
            quote: None,
            document: None,
        }
    }
}

/// The adapter's export IDs of the status line issued at `now` for `task`.
pub fn export_ids(task: &str, now: f64) -> (Uuid, Uuid) {
    let sequence = (now * 1000.0) as i64;
    let source = format!("heartbeat:{task}:{sequence}");
    let remote = super::identity::uuid5(super::identity::NOTICE, &format!("input:{source}"));
    let reply = super::identity::uuid5(super::identity::NOTICE, &format!("reply:{source}"));
    (remote, reply)
}

/// The chat's status slot, from Core evidence of every status output.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Slot {
    /// No status line went out within [`SPACING_S`] and none is unresolved.
    pub free: bool,
    /// A person's answer is still in transit.
    pub answer_in_transit: bool,
}

/// One pass of the observer.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Pass {
    /// Notices to withdraw: their evidence changed or expired.
    pub withdrawn: Vec<Uuid>,
    /// The notice to queue, if any.
    pub notice: Option<Notice>,
}

/// The delivery report of one notice.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Receipt {
    /// Delivered, with the delivery time when the receipt carries one.
    Delivered { at: Option<f64> },
    /// The send may or may not have reached WhatsApp.
    Uncertain,
    /// Not sent (failed or suppressed).
    NotSent,
}

#[derive(Clone, Debug, Default)]
struct Baseline {
    at: f64,
    tasks: BTreeMap<String, Mark>,
}

/// The observer's cache for one binding.
#[derive(Clone, Debug, Default)]
pub struct WorkNotices {
    baseline: Option<Baseline>,
    confirmed: BTreeMap<String, Mark>,
    unresolved: BTreeMap<String, (String, f64)>,
    notices: Vec<Notice>,
    work_delivered: Option<f64>,
}

impl WorkNotices {
    /// The notice queued under `export_id`.
    pub fn notice(&self, export_id: Uuid) -> Option<&Notice> {
        self.notices
            .iter()
            .find(|notice| notice.export_id == export_id)
    }

    /// The latest confirmed delivery time of any notice.
    pub fn work_delivered(&self) -> Option<f64> {
        self.work_delivered
    }

    /// Withdraw pending notices whose evidence changed or expired, or every
    /// one when the activity is disabled. A claimed one fences its tasks.
    fn retire(&mut self, rows: Option<&[Row]>, now: f64) -> Vec<Uuid> {
        let live: BTreeMap<&str, String> = rows
            .unwrap_or_default()
            .iter()
            .map(|row| (row.task.as_str(), signature(row)))
            .collect();
        let mut withdrawn = Vec::new();
        for index in 0..self.notices.len() {
            let notice = self.notices[index].clone();
            let current = notice
                .observed
                .iter()
                .all(|(task, signature)| live.get(task.as_str()) == Some(signature));
            if notice.outcome.is_some() || (rows.is_some() && notice.until > now && current) {
                continue;
            }
            if notice.claimed {
                self.apply_receipt(&notice, Receipt::Uncertain, false);
            }
            self.notices[index].outcome = Some("superseded");
            withdrawn.push(notice.export_id);
        }
        withdrawn
    }

    /// One observation (`work_notices.observe`) over a validated page.
    pub fn observe(&mut self, now: f64, rows: Option<&[Row]>, slot: Slot) -> Pass {
        let withdrawn = self.retire(rows, now);
        let Some(rows) = rows else {
            self.baseline = None;
            return Pass {
                withdrawn,
                notice: None,
            };
        };
        let stored = self.baseline.is_some();
        let before = self.baseline.clone().unwrap_or_default();
        if before.at >= now {
            return Pass {
                withdrawn,
                notice: None,
            };
        }
        let fresh = now - before.at <= 2.0 * INTERVAL_S;
        let mut after: BTreeMap<String, Mark> = BTreeMap::new();
        let mut pending: Vec<(&Row, String)> = Vec::new();
        for row in rows {
            let key = &row.task;
            let mut old = before.tasks.get(key).cloned();
            let mut current = Mark {
                state: row.state.clone(),
                signature: signature(row),
                at: now,
                seq: None,
            };
            if let Some(confirmed) = self.confirmed.get(key).cloned() {
                if confirmed.signature != current.signature {
                    self.confirmed.remove(key);
                } else if old
                    .as_ref()
                    .is_none_or(|old| old.seq.unwrap_or(0.0) < confirmed.seq.unwrap_or(0.0))
                {
                    old = Some(confirmed);
                }
            }
            if let Some(old) = old
                .as_ref()
                .filter(|old| old.signature == current.signature)
            {
                current = old.clone();
            }
            if let Some((fence, _)) = self.unresolved.get(key) {
                if *fence == current.signature {
                    if let Some(old) = old {
                        after.insert(key.clone(), old);
                    }
                    continue;
                }
                self.unresolved.remove(key);
            }
            match line(row, old.as_ref(), now) {
                Some(text) if row.state == "running" || (stored && fresh) => {
                    pending.push((row, text));
                    if let Some(old) = old {
                        after.insert(key.clone(), old);
                    }
                }
                _ => {
                    after.insert(key.clone(), current);
                }
            }
        }
        let mut notice = None;
        if !pending.is_empty() && slot.free && !slot.answer_in_transit {
            pending.sort_by_key(|(row, _)| STATES.iter().position(|state| *state == row.state));
            let batch = &pending[..pending.len().min(MAX_LINES)];
            let parent = batch[0].0.task.clone();
            let until = batch
                .iter()
                .filter_map(|(row, _)| row.expires_ms.filter(|expiry| *expiry != 0))
                .map(|expiry| expiry as f64 / 1000.0)
                .fold(now + INTERVAL_S, f64::min);
            let created = Notice {
                export_id: export_ids(&parent, now).1,
                parent,
                text: batch
                    .iter()
                    .map(|(_, line)| line.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
                issued: now,
                until,
                running: batch.iter().any(|(row, _)| row.state == "running"),
                observed: batch
                    .iter()
                    .map(|(row, _)| (row.task.clone(), signature(row)))
                    .collect(),
                states: batch
                    .iter()
                    .map(|(row, _)| (row.task.clone(), row.state.clone()))
                    .collect(),
                claimed: false,
                outcome: None,
            };
            if self.notice(created.export_id).is_none() {
                self.notices.push(created.clone());
                notice = Some(created);
            }
        }
        if stored && before.tasks == after && now - before.at < INTERVAL_S {
            return Pass { withdrawn, notice };
        }
        self.baseline = Some(Baseline {
            at: now,
            tasks: after,
        });
        Pass { withdrawn, notice }
    }

    /// `work_delivery.admit`, just before the send of `export_id`: the notice
    /// is still pending, issued, within its deadline (`deadline_ms` is the
    /// one the sender holds) and every observed task has the same signature
    /// now. `enabled` is the binding's work notice gate at this moment.
    pub fn admit(
        &mut self,
        now: f64,
        export_id: Uuid,
        deadline_ms: i64,
        rows: Option<&[Row]>,
        enabled: bool,
    ) -> bool {
        let Some(notice) = self
            .notices
            .iter_mut()
            .find(|notice| notice.export_id == export_id && notice.outcome.is_none())
        else {
            return false;
        };
        let Some(rows) = rows.filter(|_| enabled) else {
            return false;
        };
        let live: BTreeMap<&str, String> = rows
            .iter()
            .map(|row| (row.task.as_str(), signature(row)))
            .collect();
        if notice.issued > now
            || !(now * 1000.0 < deadline_ms as f64 && deadline_ms == notice.deadline_ms())
            || !notice
                .observed
                .iter()
                .all(|(task, signature)| live.get(task.as_str()) == Some(signature))
        {
            return false;
        }
        notice.claimed = true;
        true
    }

    /// Record the delivery report of `export_id` (`Ledger.acknowledge` and
    /// `work_delivery.receipt`). `connector_ids`: the report names provider
    /// messages or a partial delivery. A repeated report changes nothing; a
    /// report after a delivered or failed one is refused.
    pub fn receipt(&mut self, export_id: Uuid, receipt: Receipt, connector_ids: bool) {
        let Some(index) = self
            .notices
            .iter()
            .position(|notice| notice.export_id == export_id)
        else {
            return;
        };
        // A delivery without a parseable time counts as uncertain.
        let receipt = match receipt {
            Receipt::Delivered { at: None } => Receipt::Uncertain,
            other => other,
        };
        let outcome = match receipt {
            Receipt::Delivered { .. } => "delivered",
            Receipt::Uncertain => "uncertain",
            Receipt::NotSent => "failed",
        };
        let current = self.notices[index].outcome;
        if current == Some(outcome)
            || current.is_some_and(|current| !matches!(current, "uncertain" | "superseded"))
        {
            return;
        }
        let notice = self.notices[index].clone();
        self.apply_receipt(&notice, receipt, connector_ids);
        if current != Some("superseded") {
            self.notices[index].outcome = Some(outcome);
        }
    }

    fn apply_receipt(&mut self, notice: &Notice, receipt: Receipt, connector_ids: bool) {
        let stamp = match receipt {
            Receipt::Delivered { at } => at,
            _ => None,
        };
        let issued = notice.issued;
        for (key, signature) in &notice.observed {
            if self
                .confirmed
                .get(key)
                .is_some_and(|proof| proof.seq.unwrap_or(0.0) > issued)
            {
                continue;
            }
            let old_seq = self
                .baseline
                .as_ref()
                .and_then(|baseline| baseline.tasks.get(key))
                .and_then(|mark| mark.seq)
                .unwrap_or(0.0);
            if old_seq > issued
                || self
                    .unresolved
                    .get(key)
                    .is_some_and(|(_, seq)| *seq > issued)
            {
                continue;
            }
            if receipt == Receipt::Uncertain || (stamp.is_none() && connector_ids) {
                self.unresolved
                    .insert(key.clone(), (signature.clone(), issued));
                continue;
            }
            self.unresolved.remove(key);
            if let Some(stamp) = stamp {
                let mark = Mark {
                    state: notice.states.get(key).cloned().unwrap_or_default(),
                    signature: signature.clone(),
                    at: issued.max(stamp),
                    seq: Some(issued),
                };
                self.confirmed.insert(key.clone(), mark.clone());
                if let Some(baseline) = self.baseline.as_mut() {
                    baseline.tasks.insert(key.clone(), mark);
                }
            }
        }
        if let Some(stamp) = stamp {
            self.work_delivered = Some(self.work_delivered.map_or(stamp, |at| at.max(stamp)));
        }
    }
}

/// The issue time of a coordinator background post, from its request key
/// (`codex-coordinator-background-<10 digits>-<32 hex>`); 0 for any other
/// shape, which is always expired.
pub fn background_issued(request_key: &str) -> i64 {
    let Some(rest) = request_key.strip_prefix(BACKGROUND_PREFIX) else {
        return 0;
    };
    let bytes = rest.as_bytes();
    let valid = bytes.len() == 43
        && bytes[..10].iter().all(u8::is_ascii_digit)
        && bytes[10] == b'-'
        && bytes[11..]
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b));
    if valid {
        rest[..10].parse().unwrap_or(0)
    } else {
        0
    }
}

/// `work_delivery.admit` for a coordinator background post: no observed
/// tasks, so only the gate, the activity page and the deadline
/// (issued + [`INTERVAL_S`]) decide.
pub fn admit_background_post(
    now: f64,
    request_key: &str,
    deadline_ms: i64,
    rows_enabled: bool,
    enabled: bool,
) -> bool {
    let issued = background_issued(request_key);
    let until_ms = (issued + INTERVAL_S as i64) * 1000;
    enabled
        && rows_enabled
        && issued as f64 <= now
        && now * 1000.0 < deadline_ms as f64
        && deadline_ms == until_ms
}

/// The deadline of a coordinator background post (`workDeadlineMs`).
pub fn background_deadline_ms(request_key: &str) -> i64 {
    (background_issued(request_key) + INTERVAL_S as i64) * 1000
}

#[cfg(test)]
#[path = "../extras_tests/work_notices.rs"]
mod tests;
