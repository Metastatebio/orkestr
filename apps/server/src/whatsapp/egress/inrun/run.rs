//! What one run status read and one journal event tell the in-run rules.
//!
//! The run status names the run, its phase, its latest progress payload and
//! the models that served it. The identity a line carries for the reply
//! footer comes only from that exact run's status read
//! (`model_identity.observed_identity` and `run_identity`), never from a
//! configured model.

use serde_json::Value;
use uuid::Uuid;

/// Model evidence of one run status (`status.models`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Models {
    pub provider: Option<String>,
    pub actual_model: Option<String>,
    pub resolved_model: Option<String>,
    pub refused_model: Option<String>,
    pub actual_reasoning_effort: Option<String>,
}

/// One Deep run status as Core reports it for a run ID.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunStatus {
    pub run_id: Option<String>,
    pub phase: Option<String>,
    /// `progress.payload_id`; an empty ID reads as none.
    pub payload_id: Option<String>,
    pub models: Models,
    /// `failure.class == "policy"`.
    pub policy_failure: bool,
}

fn text(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

impl RunStatus {
    pub fn phase_is(&self, phase: &str) -> bool {
        self.phase.as_deref() == Some(phase)
    }

    /// The execution document (`GET /execution?run_id=`).
    pub fn from_json(value: &Value) -> Self {
        let models = &value["models"];
        Self {
            run_id: text(&value["run_id"]),
            phase: text(&value["phase"]),
            payload_id: text(&value["progress"]["payload_id"]).filter(|id| !id.is_empty()),
            models: Models {
                provider: text(&models["provider"]),
                actual_model: text(&models["actual_model"]),
                resolved_model: text(&models["resolved_model"]),
                refused_model: text(&models["refused_model"]),
                actual_reasoning_effort: text(&models["actual_reasoning_effort"]),
            },
            policy_failure: value["failure"]["class"] == "policy",
        }
    }
}

impl Payload {
    /// The payload document (`GET /payloads/<id>`).
    pub fn from_json(value: &Value) -> Self {
        Self {
            run_id: text(&value["run_id"]),
            payload_id: text(&value["payload_id"]),
            text: text(&value["text"]),
        }
    }
}

impl JournalEvent {
    /// One journal envelope (`GET /events`); `None` without a sequence.
    pub fn from_json(value: &Value) -> Option<Self> {
        let payload = &value["payload_ref_or_safe_payload"];
        Some(Self {
            sequence: value["sequence"].as_i64()?,
            schema_version: value["schema_version"].as_f64(),
            occurred_at: text(&value["occurred_at"]),
            kind: text(&payload["kind"]),
            run_id: text(&payload["run_id"]),
            observation_kind: text(&payload["observation"]["kind"]),
            observation_payload_id: text(&payload["observation"]["payload_id"]),
        })
    }
}

/// One stored progress payload (`GET /payloads/<id>`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Payload {
    pub run_id: Option<String>,
    pub payload_id: Option<String>,
    pub text: Option<String>,
}

/// A payload read: found, removed (404 or 410), or failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PayloadRead {
    Found(Payload),
    Removed,
    /// Any other read failure; the pass stops and is retried.
    Failed,
}

/// The fields of one journal event the in-run rules read.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct JournalEvent {
    pub sequence: i64,
    pub schema_version: Option<f64>,
    /// RFC 3339 `occurred_at`.
    pub occurred_at: Option<String>,
    /// `payload_ref_or_safe_payload.kind`.
    pub kind: Option<String>,
    /// `payload_ref_or_safe_payload.run_id`.
    pub run_id: Option<String>,
    /// `payload_ref_or_safe_payload.observation.kind`.
    pub observation_kind: Option<String>,
    /// `payload_ref_or_safe_payload.observation.payload_id`.
    pub observation_payload_id: Option<String>,
}

/// The identity fields an export carries for the reply footer
/// (`layer_identity.IDENTITY_FIELDS`); empty values are never exported.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunIdentity {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub layer: Option<String>,
    pub run_id: Option<String>,
    pub identity_source: Option<String>,
    pub observed_reasoning_effort: Option<String>,
    pub source_input_id: Option<String>,
}

impl RunIdentity {
    /// The fields as `(export key, value)` pairs, set fields only.
    pub fn fields(&self) -> Vec<(&'static str, &str)> {
        [
            ("provider", &self.provider),
            ("model", &self.model),
            ("layer", &self.layer),
            ("runId", &self.run_id),
            ("identitySource", &self.identity_source),
            ("observedReasoningEffort", &self.observed_reasoning_effort),
            ("sourceInputId", &self.source_input_id),
        ]
        .into_iter()
        .filter_map(|(key, value)| value.as_deref().map(|value| (key, value)))
        .collect()
    }

    /// `{k: v for k, v in identity.items() if k in IDENTITY_FIELDS and v}`.
    fn truthy(mut self) -> Self {
        for value in [
            &mut self.provider,
            &mut self.model,
            &mut self.layer,
            &mut self.run_id,
            &mut self.identity_source,
            &mut self.observed_reasoning_effort,
            &mut self.source_input_id,
        ] {
            if value.as_deref() == Some("") {
                *value = None;
            }
        }
        self
    }

    /// `layer_identity.attach_scope`: a message without a source input names
    /// the input it is exported under, when that ID is a canonical UUID.
    pub fn attach_scope(&mut self, input: &str) {
        if self.source_input_id.as_deref().is_none_or(str::is_empty) && canonical_uuid(input) {
            self.source_input_id = Some(input.to_owned());
        }
    }
}

/// `layer_identity.canonical_uuid`: a lowercase hyphenated non-nil UUID.
pub fn canonical_uuid(value: &str) -> bool {
    Uuid::parse_str(value).is_ok_and(|id| !id.is_nil() && id.hyphenated().to_string() == value)
}

/// `model_identity.token`.
fn token(value: Option<&str>) -> Option<String> {
    value
        .filter(|value| {
            (1..=64).contains(&value.len())
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
        })
        .map(str::to_owned)
}

const EFFORTS: [&str; 6] = ["low", "medium", "high", "xhigh", "max", "ultra"];

/// `model_identity.observed_identity` for a Deep run whose status the caller
/// read already (`status` is `None` when the read failed).
pub fn observed_identity(run_id: Option<&str>, status: Option<&RunStatus>) -> RunIdentity {
    let status = match run_id {
        Some(run) if canonical_uuid(run) => {
            status.filter(|status| status.run_id.as_deref() == Some(run))
        }
        _ => None,
    };
    let empty = Models::default();
    let models = status.map_or(&empty, |status| &status.models);
    let provider = token(models.provider.as_deref());
    let mut model =
        token(models.actual_model.as_deref()).or_else(|| token(models.resolved_model.as_deref()));
    if status.is_some_and(|status| status.policy_failure) {
        model = token(models.refused_model.as_deref())
            .or_else(|| token(models.resolved_model.as_deref()));
    }
    let mut identity = RunIdentity {
        model: Some(model.unwrap_or_else(|| "unreported".to_owned())),
        ..RunIdentity::default()
    };
    if let (Some(_), Some(run)) = (status, run_id) {
        identity.identity_source = Some("run".to_owned());
        identity.run_id = Some(run.to_owned());
        identity.layer = Some("deep".to_owned());
        identity.observed_reasoning_effort = models
            .actual_reasoning_effort
            .clone()
            .filter(|effort| EFFORTS.contains(&effort.as_str()));
    }
    identity.provider = provider;
    identity
}

/// `Worker.provider_identity` filtered to the exported fields.
pub fn provider_identity(run_id: Option<&str>, status: Option<&RunStatus>) -> RunIdentity {
    observed_identity(run_id, status).truthy()
}

/// `model_identity.run_identity`: the run's own identity for a status line,
/// or nothing without a verified run.
pub fn run_identity(status: Option<&RunStatus>) -> RunIdentity {
    let Some(run) = status.and_then(|status| status.run_id.as_deref()) else {
        return RunIdentity::default();
    };
    let observed = observed_identity(Some(run), status);
    if observed.identity_source.as_deref() != Some("run") {
        return RunIdentity::default();
    }
    observed.truthy()
}

/// `deep_updates.event_time`: epoch seconds of an RFC 3339 `occurred_at`
/// with a `Z` or `±HH:MM` zone, or `None`.
pub fn event_time(value: Option<&str>) -> Option<f64> {
    let value = value?;
    // Python's `$` also matches before one trailing newline.
    let value = value.strip_suffix('\n').unwrap_or(value);
    let bytes = value.as_bytes();
    let digits = |range: std::ops::Range<usize>| -> Option<i64> {
        let part = bytes.get(range)?;
        part.iter().all(u8::is_ascii_digit).then(|| {
            part.iter()
                .fold(0i64, |acc, b| acc * 10 + i64::from(b - b'0'))
        })
    };
    if bytes.len() < 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let (year, month, day) = (digits(0..4)?, digits(5..7)?, digits(8..10)?);
    let (hour, minute, second) = (digits(11..13)?, digits(14..16)?, digits(17..19)?);
    let mut rest = &value[19..];
    let mut fraction = 0.0;
    if let Some(tail) = rest.strip_prefix('.') {
        let count = tail.bytes().take_while(u8::is_ascii_digit).count();
        if !(1..=9).contains(&count) {
            return None;
        }
        let number = tail[..count]
            .bytes()
            .fold(0i64, |acc, b| acc * 10 + i64::from(b - b'0'));
        fraction = number as f64 / 10f64.powi(count as i32);
        rest = &tail[count..];
    }
    let offset = match rest {
        "Z" => 0,
        zone if zone.len() == 6 && matches!(zone.as_bytes()[0], b'+' | b'-') => {
            let zone_bytes = zone.as_bytes();
            if zone_bytes[3] != b':'
                || !zone_bytes[1..3].iter().all(u8::is_ascii_digit)
                || !zone_bytes[4..6].iter().all(u8::is_ascii_digit)
            {
                return None;
            }
            let hours = i64::from(zone_bytes[1] - b'0') * 10 + i64::from(zone_bytes[2] - b'0');
            let minutes = i64::from(zone_bytes[4] - b'0') * 10 + i64::from(zone_bytes[5] - b'0');
            // `datetime.fromisoformat` refuses offsets of 24 hours or more.
            if hours > 23 || minutes > 59 {
                return None;
            }
            let sign = if zone_bytes[0] == b'-' { -1 } else { 1 };
            sign * (hours * 3600 + minutes * 60)
        }
        _ => return None,
    };
    if !(1..=12).contains(&month)
        || day < 1
        || day > days_in_month(year, month)
        || year < 1
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let seconds = days * 86_400 + hour * 3600 + minute * 60 + second - offset;
    Some(seconds as f64 + fraction)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days since 1970-01-01 of a proleptic Gregorian date.
pub fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}
