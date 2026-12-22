use orkestr_v2_store_sqlite::mcp_oauth::Principal;
use serde::{Deserialize, Serialize};
use serde_json::{value::RawValue, Map, Value};
use std::fmt::Write as _;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    OnceLock,
};

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub(super) enum Operation {
    ListThreads,
    ReadThread,
    ReadChanges,
    Comment,
    Send,
    SendFile,
    ListFiles,
    GetFile,
    Status,
    Wait,
    Quota,
    WhatsApp,
}
const OPERATIONS: [Operation; 12] = [
    Operation::ListThreads,
    Operation::ReadThread,
    Operation::ReadChanges,
    Operation::Comment,
    Operation::Send,
    Operation::SendFile,
    Operation::ListFiles,
    Operation::GetFile,
    Operation::Status,
    Operation::Wait,
    Operation::Quota,
    Operation::WhatsApp,
];
pub(super) const NAMES: [&str; 12] = [
    "list_threads",
    "read_thread",
    "read_changes",
    "comment_on_thread",
    "send_message",
    "send_file_to_thread",
    "list_thread_files",
    "get_thread_file",
    "get_thread_status",
    "wait_for_reply",
    "get_provider_quotas",
    "list_incoming_whatsapp_messages",
];
const FIELDS: [&[&str]; 12] = [
    &[],
    &["thread_id", "limit", "after"],
    &["cursor", "limit"],
    &["thread_id", "text", "caused_by_message_id", "request_id"],
    &["thread_id", "text", "request_id", "deliver_to_whatsapp"],
    &["thread_id", "file", "note", "request_id"],
    &["thread_id"],
    &["thread_id", "file_id", "offset", "confirm_pii", "as_link"],
    &["thread_id"],
    &["thread_id", "message_id", "timeout_seconds"],
    &["provider"],
    &["account", "chat", "since", "limit", "cursor"],
];
static CALLS: [AtomicU64; NAMES.len()] = [const { AtomicU64::new(0) }; NAMES.len()];
static ERRORS: [AtomicU64; NAMES.len()] = [const { AtomicU64::new(0) }; NAMES.len()];

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Tool<'a> {
    tools: Vec<&'a RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ttl_ms: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_scope: Option<&'static str>,
}

#[derive(Deserialize)]
struct Definition {
    #[serde(rename = "inputSchema")]
    input_schema: Value,
}

fn catalogs() -> &'static (Vec<Box<RawValue>>, Vec<Box<RawValue>>, Vec<Definition>) {
    type Catalogs = (Vec<Box<RawValue>>, Vec<Box<RawValue>>, Vec<Definition>);
    static CATALOGS: OnceLock<Catalogs> = OnceLock::new();
    CATALOGS.get_or_init(|| {
        let modern: Vec<Box<RawValue>> = serde_json::from_str(include_str!("modern-tools.json"))
            .expect("pinned modern tool definitions");
        let sdk = serde_json::from_str(include_str!("sdk-tools.json"))
            .expect("pinned SDK tool definitions");
        let schemas = modern
            .iter()
            .map(|tool| serde_json::from_str(tool.get()).expect("pinned input schema"))
            .collect();
        (modern, sdk, schemas)
    })
}

impl Tool<'_> {
    pub(super) fn list(principal: &Principal, modern: bool) -> Self {
        let (stateless, sdk, _) = catalogs();
        let tools = if modern { stateless } else { sdk };
        Self {
            tools: OPERATIONS
                .iter()
                .zip(tools)
                .filter(|(op, _)| op.permitted(principal))
                .map(|(_, tool)| tool.as_ref())
                .collect(),
            ttl_ms: modern.then_some(300_000),
            cache_scope: modern.then_some("private"),
        }
    }
}

impl Operation {
    pub(super) fn find(name: &str) -> Option<Self> {
        NAMES
            .iter()
            .position(|&entry| entry == name)
            .map(|pos| OPERATIONS[pos])
    }

    pub(super) fn permitted(self, principal: &Principal) -> bool {
        let scope = match self {
            Self::Comment => "threads:comment",
            Self::Send | Self::SendFile => "threads:message",
            _ => "threads:read",
        };
        principal.scopes.iter().any(|entry| entry == scope)
    }

    pub(super) fn count(self, failed: bool) {
        CALLS[self as usize].fetch_add(1, Ordering::Relaxed);
        if failed {
            ERRORS[self as usize].fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(super) fn validate(self, args: &Value) -> Vec<Issue> {
        let mut errors = Vec::new();
        let empty = serde_json::json!({});
        let args = if args.is_null() || args == false || args == "" || args == 0 {
            &empty
        } else {
            args
        };
        let schema = &catalogs().2[self as usize].input_schema;
        object(schema, args, FIELDS[self as usize], "", &mut errors);
        errors
    }
}

pub(super) fn prometheus(out: &mut String) {
    out.push_str("# TYPE orkestr_mcp_operation_calls_total counter\n# TYPE orkestr_mcp_operation_errors_total counter\n");
    for (i, name) in NAMES.iter().enumerate() {
        let _ = writeln!(
            out,
            "orkestr_mcp_operation_calls_total{{operation=\"{name}\"}} {}",
            CALLS[i].load(Ordering::Relaxed)
        );
        let _ = writeln!(
            out,
            "orkestr_mcp_operation_errors_total{{operation=\"{name}\"}} {}",
            ERRORS[i].load(Ordering::Relaxed)
        );
    }
}

pub(super) struct Issue {
    pub(super) message: String,
    pub(super) path: String,
}

fn type_name(value: Option<&Value>) -> &'static str {
    match value {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

fn object(schema: &Value, value: &Value, fields: &[&str], prefix: &str, errors: &mut Vec<Issue>) {
    if !value.is_object() {
        errors.push(Issue {
            path: prefix.into(),
            message: format!(
                "Invalid input: expected object, received {}",
                type_name(Some(value))
            ),
        });
        return;
    }
    for field in fields {
        let surface = &schema["properties"][field];
        let argument = value.get(field);
        if argument.is_none()
            && !schema["required"]
                .as_array()
                .is_some_and(|fields| fields.iter().any(|entry| entry == *field))
        {
            continue;
        }
        let path = if prefix.is_empty() {
            (*field).into()
        } else {
            format!("{prefix}.{field}")
        };
        for message in validate_field(surface, argument) {
            errors.push(Issue {
                path: path.clone(),
                message,
            });
        }
        if surface["type"] == "object" {
            if let Some(argument) = argument.filter(|value| value.is_object()) {
                object(
                    surface,
                    argument,
                    &["download_url", "file_id", "mime_type", "file_name"],
                    &path,
                    errors,
                );
            }
        }
    }
}

fn validate_field(schema: &Value, value: Option<&Value>) -> Vec<String> {
    if let Some(values) = schema["enum"].as_array() {
        if value.is_none_or(|value| !values.contains(value)) {
            return vec![format!(
                "Invalid option: expected one of {}",
                values
                    .iter()
                    .map(Value::to_string)
                    .collect::<Vec<_>>()
                    .join("|")
            )];
        }
    }
    let ty = schema["type"].as_str().unwrap_or_default();
    let actual = type_name(value);
    let kind = if ty == "integer" { "number" } else { ty };
    if actual != kind {
        return vec![format!("Invalid input: expected {kind}, received {actual}")];
    }
    let mut errors = Vec::new();
    if let Some(text) = value.and_then(Value::as_str) {
        let length = text.chars().count() as u64;
        if let Some(min) = schema["minLength"].as_u64().filter(|&min| length < min) {
            errors.push(format!(
                "Too small: expected string to have >={min} characters"
            ));
        }
        if let Some(max) = schema["maxLength"].as_u64().filter(|&max| length > max) {
            errors.push(format!(
                "Too big: expected string to have <={max} characters"
            ));
        }
        if let Some(pattern) = schema["pattern"].as_str() {
            if !pattern_matches(pattern, text) {
                errors.push(format!("Invalid string: must match pattern /{pattern}/"));
            }
        }
    } else if let Some(number) = value.and_then(Value::as_f64) {
        if number.fract() != 0.0 {
            errors.push("Invalid input: expected int, received number".into());
        } else if number.abs() > 9_007_199_254_740_991.0 {
            let comparison = if number.is_sign_positive() {
                "<=9007199254740991"
            } else {
                ">=-9007199254740991"
            };
            errors.push(format!(
                "Too {}: expected int to be {comparison}",
                if number.is_sign_positive() {
                    "big"
                } else {
                    "small"
                }
            ));
        } else {
            if let Some(min) = schema["minimum"].as_f64().filter(|&min| number < min) {
                errors.push(format!("Too small: expected number to be >={min}"));
            }
            if let Some(max) = schema["maximum"].as_f64().filter(|&max| number > max) {
                errors.push(format!("Too big: expected number to be <={max}"));
            }
        }
    }
    errors
}

fn pattern_matches(pattern: &str, text: &str) -> bool {
    if pattern == "^wa-[0-9a-f]{20}$" {
        return text.strip_prefix("wa-").is_some_and(|suffix| {
            suffix.len() == 20
                && suffix
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        });
    }
    let max = if pattern == "^[a-zA-Z0-9_.-]{1,126}$" {
        126
    } else {
        128
    };
    !text.is_empty()
        && text.len() <= max
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Output {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    is_error: bool,
    content: [Text; 1],
    #[serde(skip_serializing_if = "Option::is_none")]
    structured_content: Option<Box<RawValue>>,
}

#[derive(Serialize)]
struct Text {
    #[serde(rename = "type")]
    kind: &'static str,
    text: String,
}

impl Output {
    pub(super) fn is_error(&self) -> bool {
        self.is_error
    }
    pub(super) fn with_field(self, name: &str, value: Value) -> Self {
        let Some(structured) = self.structured_content.as_ref() else {
            return self;
        };
        let Ok(mut body) = serde_json::from_str::<Map<String, Value>>(structured.get()) else {
            return self;
        };
        body.insert(name.into(), value);
        success(body)
    }
}

pub(super) fn success(value: impl Serialize) -> Output {
    let value = super::raw(value);
    Output {
        is_error: false,
        content: [Text {
            kind: "text",
            text: value.get().into(),
        }],
        structured_content: Some(value),
    }
}

pub(super) fn error_text(text: String) -> Output {
    Output {
        is_error: true,
        content: [Text { kind: "text", text }],
        structured_content: None,
    }
}

pub(super) fn error_json(value: impl Serialize) -> Output {
    error_text(super::raw(value).get().into())
}

pub(super) fn error_code(code: &'static str) -> Output {
    error_json(serde_json::json!({"error":code}))
}
