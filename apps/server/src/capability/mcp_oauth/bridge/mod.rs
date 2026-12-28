//! Stateless and SDK Streamable HTTP transports for the Core thread bridge.
mod operations;
pub(crate) use operations::{
    page_origin, voice_resource, Download, GermanConfig, Links, Upload, VoiceCalls, VoiceModel,
    VoicePush, DOWNLOAD, DOWNLOADS, UPLOAD, UPLOADS, UPLOAD_LIMIT, VOICE, VOICE_ANSWER,
    VOICE_LATEST, VOICE_LIMIT, VOICE_PUSH, VOICE_TODAY, VOICE_TURN,
};
mod tools;

use super::counters::{Era, ToolOutcome};
use super::{now_ms, resource_url, runtime};
use crate::AppState;
use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, FromRequest, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::get,
    Json, Router,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::Serialize;
use serde_json::{json, value::RawValue, Value};
use std::{convert::Infallible, time::Duration};
use tokio::time::{timeout_at, Instant};
use tools::{Operation, Tool};

pub(crate) const PATH: &str = "/mcp";
/// The tool names in operation order, for the tool-call counter labels.
pub(super) const OPERATION_NAMES: &[&str] = &tools::NAMES;
const MAX_WAIT: Duration = Duration::from_secs(45);
#[derive(Clone, Copy)]
pub(crate) struct ReceivedAt(pub(crate) Instant);

impl ReceivedAt {
    pub(crate) fn deadline(self) -> Instant {
        // Tokio's timer can round a deadline up to the next millisecond.
        self.0 + MAX_WAIT - Duration::from_millis(1)
    }
}

const MODERN: &str = "2026-07-28";
const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const LEGACY: [&str; 5] = [
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
    "2024-10-07",
];
/// Guidance both protocol eras give clients: incremental reads through the
/// change cursor and one correlated wait per send with backoff. Core serves no
/// MCP Events subscriptions, so the text does not mention them.
const INSTRUCTIONS: &str = concat!(
    "Orkestr threads are conversations between the owner and agents. ",
    "Only actor.kind human identifies owner input. ",
    "For new activity, call list_threads once for changesCursor, then pass the saved cursor to read_changes. ",
    "Advance to the returned cursor even on empty pages. While hasMore is true, continue paging. ",
    "Restart from list_threads if the cursor is invalidated. ",
    "Read only changed threads and use each thread's saved after value for incremental read_thread calls. ",
    "Use one send_message per task and reuse its request_id for retries. ",
    "Use wait_for_reply with the returned message ID. ",
    "If the result is still_working, wait before retrying instead of alternating wait, status and history calls. ",
    "Read full history only when you need more context or the reply preview is truncated. ",
    "comment_on_thread adds context without starting work."
);

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route(PATH, get(get_mcp).post(post_mcp).delete(method_not_allowed))
        .layer(DefaultBodyLimit::max(100 * 1024))
        .merge(operations::send_file::router())
        .merge(operations::files::router())
        .merge(operations::voice::router())
}

fn get_header<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .trim()
}

fn method_not_allowed_sync() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(header::ALLOW, "POST")],
        Json(json!({"error":"method_not_allowed"})),
    )
        .into_response()
}

async fn method_not_allowed() -> Response {
    method_not_allowed_sync()
}

async fn get_mcp(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !get_header(&headers, "accept").contains("text/html") {
        return method_not_allowed_sync();
    }
    super::page(
        StatusCode::OK,
        "Connect Orkestr to an assistant",
        &format!("<p>Use <code>{}</code> as the connector address.</p><p><a href=\"/api/v2/mcp-oauth/connections\">View connected assistants</a></p>", super::escape(&resource_url(&state))),
        "'none'",
    )
}

fn unauthorized(state: &AppState) -> Response {
    let mut response = (
        StatusCode::UNAUTHORIZED,
        Json(json!({"error":"invalid_token"})),
    )
        .into_response();
    if let Ok(value) = HeaderValue::from_str(&format!(
        "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource/mcp\"",
        super::base(state)
    )) {
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, value);
    }
    response
}

fn bearer(headers: &HeaderMap) -> &str {
    let mut headers = headers.get_all(header::AUTHORIZATION).iter();
    let value = headers
        .next()
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if headers.next().is_some() {
        return "";
    }
    let Some((scheme, token)) = value.split_once(' ') else {
        return "";
    };
    if scheme.eq_ignore_ascii_case("bearer") && !token.bytes().any(|b| b.is_ascii_whitespace()) {
        token
    } else {
        ""
    }
}

fn method(body: &Value) -> &str {
    body["method"].as_str().unwrap_or_default()
}

fn version(body: &Value) -> &Value {
    &body["params"]["_meta"][META_VERSION]
}

fn discover() -> Value {
    json!({
        "supportedVersions":[MODERN, LEGACY[0], LEGACY[1], LEGACY[2]],
        "capabilities":{"tools":{}},
        "instructions":INSTRUCTIONS,"ttlMs":3600000,"cacheScope":"public"
    })
}

fn raw(value: impl Serialize) -> Box<RawValue> {
    serde_json::value::to_raw_value(&value).expect("serializable MCP response")
}

fn rpc_error(id: &Value, code: i32, message: impl Into<String>) -> Box<RawValue> {
    raw(json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message.into()}}))
}

#[derive(Serialize)]
struct Reply<'a, T> {
    jsonrpc: &'static str,
    id: &'a Value,
    result: T,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Complete<T> {
    result_type: &'static str,
    #[serde(flatten)]
    output: T,
    #[serde(rename = "_meta")]
    meta: Value,
}

fn rpc_result<T: Serialize>(id: &Value, output: T, modern: bool) -> Box<RawValue> {
    if modern {
        raw(Reply {
            jsonrpc: "2.0",
            id,
            result: Complete {
                result_type: "complete",
                output,
                meta: json!({
                    "io.modelcontextprotocol/serverInfo":{"name":"orkestr-threads","version":"2.0.0"}
                }),
            },
        })
    } else {
        raw(Reply {
            jsonrpc: "2.0",
            id,
            result: output,
        })
    }
}

fn rpc_json(status: StatusCode, body: Box<RawValue>) -> Response {
    (status, Json(body)).into_response()
}

fn modern_preflight(body: &Value, headers: &HeaderMap) -> Option<Response> {
    let id = &body["id"];
    let version = version(body).as_str().unwrap_or_default().trim();
    let bad = |code, message| rpc_json(StatusCode::BAD_REQUEST, rpc_error(id, code, message));
    if version.is_empty() {
        return Some(bad(-32602, format!("Missing _meta[\"{META_VERSION}\"]")));
    }
    if version != MODERN {
        return Some(rpc_json(
            StatusCode::BAD_REQUEST,
            raw(json!({
                "jsonrpc":"2.0","id":id,"error":{"code":-32022,"message":"Unsupported protocol version",
                "data":{"supported":[MODERN,LEGACY[0],LEGACY[1],LEGACY[2]],"requested":version}}
            })),
        ));
    }
    let header = get_header(headers, "mcp-protocol-version");
    if header != version {
        return Some(bad(
            -32020,
            format!(
                "Header mismatch: MCP-Protocol-Version '{header}' does not match body '{version}'"
            ),
        ));
    }
    let action = method(body);
    let header = get_header(headers, "mcp-method");
    if header != action {
        return Some(bad(
            -32020,
            format!("Header mismatch: Mcp-Method '{header}' does not match body '{action}'"),
        ));
    }
    if matches!(action, "tools/call" | "resources/read" | "prompts/get") {
        let expected = body["params"]["name"]
            .as_str()
            .or_else(|| body["params"]["uri"].as_str())
            .unwrap_or_default()
            .trim();
        let header = get_header(headers, "mcp-name");
        let decoded = header
            .strip_prefix("=?base64?")
            .and_then(|s| s.strip_suffix("?="))
            .and_then(|s| STANDARD.decode(s).ok())
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
        let given = decoded.as_deref().unwrap_or(header);
        if given != expected {
            return Some(bad(
                -32020,
                format!("Header mismatch: Mcp-Name '{given}' does not match body '{expected}'"),
            ));
        }
    }
    id.is_null().then(|| StatusCode::ACCEPTED.into_response())
}

fn legacy_preflight(body: &Value, headers: &HeaderMap) -> Option<Response> {
    let bad = |status, code, message| rpc_json(status, rpc_error(&Value::Null, code, message));
    let accept = get_header(headers, "accept");
    if !accept.contains("application/json") || !accept.contains("text/event-stream") {
        return Some(bad(
            StatusCode::NOT_ACCEPTABLE,
            -32000,
            "Not Acceptable: Client must accept both application/json and text/event-stream".into(),
        ));
    }
    if !get_header(headers, "content-type")
        .split(';')
        .next()
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("application/json"))
    {
        return Some(bad(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            -32000,
            "Unsupported Media Type: Content-Type must be application/json".into(),
        ));
    }
    let mut initialize = false;
    let items = body
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_else(|| std::slice::from_ref(body));
    if items.len() > 100 {
        return Some(bad(
            StatusCode::BAD_REQUEST,
            -32600,
            "Invalid Request: Batch must not exceed 100 messages".into(),
        ));
    }
    for item in items {
        if item["jsonrpc"] != "2.0"
            || ((!item["id"].is_null() && !item["id"].is_string() && !item["id"].is_number())
                || item.get("method").is_some_and(|v| !v.is_string()))
            || (item.get("method").is_none()
                && item.get("result").is_none()
                && item.get("error").is_none())
        {
            return Some(bad(
                StatusCode::BAD_REQUEST,
                -32700,
                "Parse error: Invalid JSON-RPC message".into(),
            ));
        }
        initialize |= method(item) == "initialize";
    }
    if initialize && items.len() != 1 {
        return Some(bad(
            StatusCode::BAD_REQUEST,
            -32600,
            "Invalid Request: Only one initialization request is allowed".into(),
        ));
    }
    if !initialize {
        let version = get_header(headers, "mcp-protocol-version");
        if !version.is_empty() && !LEGACY.contains(&version) {
            return Some(bad(
                StatusCode::BAD_REQUEST,
                -32000,
                format!(
                    "Bad Request: Unsupported protocol version: {version} (supported versions: {})",
                    LEGACY.join(", ")
                ),
            ));
        }
    }
    items
        .iter()
        .all(|item| item["id"].is_null() || method(item).is_empty())
        .then(|| StatusCode::ACCEPTED.into_response())
}

async fn post_mcp(State(state): State<AppState>, request: Request) -> Response {
    let Some(_) = runtime(&state) else {
        return super::not_found();
    };
    let deadline = request
        .extensions()
        .get::<ReceivedAt>()
        .copied()
        .unwrap_or_else(|| ReceivedAt(Instant::now()))
        .deadline();
    let headers = request.headers().clone();
    let token = bearer(&headers).to_owned();
    let resource = resource_url(&state);
    let bytes = match timeout_at(deadline, Bytes::from_request(request, &state)).await {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(rejection)) => return rejection.into_response(),
        Err(_) => return request_timeout(),
    };
    let body: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(_) => {
            return rpc_json(
                StatusCode::BAD_REQUEST,
                rpc_error(&Value::Null, -32700, "Parse error: Invalid JSON"),
            )
        }
    };
    let modern = body.is_object()
        && method(&body) != "initialize"
        && (!version(&body).is_null()
            || method(&body) == "server/discover"
            || get_header(&headers, "mcp-protocol-version") == MODERN);
    let has_wait = |item: &Value| is_wait(item, modern);
    let waits = has_wait(&body)
        || body
            .as_array()
            .is_some_and(|items| items.iter().any(has_wait));
    let principal = if token.is_empty() {
        None
    } else {
        let principal = state.store.mcp_principal(&token, &resource, now_ms());
        let result = if waits {
            if Instant::now() >= deadline {
                return request_timeout();
            }
            match timeout_at(deadline, principal).await {
                Ok(result) => result,
                Err(_) => return request_timeout(),
            }
        } else {
            principal.await
        };
        match result {
            Ok(principal) => principal,
            Err(_) => return super::store_unavailable(),
        }
    };
    if modern && method(&body) == "server/discover" && version(&body).is_null() {
        return rpc_json(StatusCode::OK, rpc_result(&body["id"], discover(), true));
    }
    let Some(principal) = principal else {
        super::counters::refused(if token.is_empty() {
            super::counters::Refusal::NoBearer
        } else {
            super::counters::Refusal::InvalidBearer
        });
        return unauthorized(&state);
    };
    let cx = operations::Call {
        state,
        token,
        resource,
        principal,
        deadline,
    };
    if modern {
        if let Some(response) = modern_preflight(&body, &headers) {
            return response;
        }
        if is_wait(&body, true) && get_header(&headers, "accept").contains("text/event-stream") {
            return stream(cx, vec![body], true);
        }
        let status = if matches!(
            method(&body),
            "server/discover"
                | "tools/list"
                | "tools/call"
                | "events/list"
                | "events/subscribe"
                | "events/unsubscribe"
        ) {
            StatusCode::OK
        } else {
            StatusCode::NOT_FOUND
        };
        rpc_json(status, execute(&cx, &body, true).await)
    } else {
        if let Some(response) = legacy_preflight(&body, &headers) {
            return response;
        }
        let items = match body {
            Value::Array(items) => items,
            item => vec![item],
        };
        stream(cx, items, false)
    }
}

pub(crate) fn request_timeout() -> Response {
    crate::Error(
        StatusCode::REQUEST_TIMEOUT,
        "request_timeout",
        "Request deadline exceeded",
    )
    .into_response()
}

fn stream(cx: operations::Call, items: Vec<Value>, modern: bool) -> Response {
    let events = async_stream::stream! {
        yield Ok::<_, Infallible>(Event::default().comment("stream open"));
        let bounded = items.iter().any(|item| is_wait(item, modern));
        let deadline = cx.deadline;
        for item in items {
            if item["id"].is_null() || method(&item).is_empty() { continue; }
            let result = if bounded && Instant::now() >= deadline {
                count_deadline(&item, modern);
                rpc_error(&item["id"], -32000, "Request deadline exceeded")
            } else if bounded && !is_wait(&item, modern) {
                timeout_at(deadline, execute(&cx, &item, modern)).await
                    .unwrap_or_else(|_| {
                        count_deadline(&item, modern);
                        rpc_error(&item["id"], -32000, "Request deadline exceeded")
                    })
            } else {
                execute(&cx, &item, modern).await
            };
            yield Ok(Event::default().event("message").data(result.get()));
        }
    };
    let mut response = Sse::new(events)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(2))
                .text("keep-alive"),
        )
        .into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-transform"),
    );
    response
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    response
}

fn is_wait(item: &Value, modern: bool) -> bool {
    method(item) == "tools/call"
        && item["params"]["name"]
            .as_str()
            .is_some_and(|name| (if modern { name.trim() } else { name }) == "wait_for_reply")
}

async fn execute(cx: &operations::Call, body: &Value, modern: bool) -> Box<RawValue> {
    let id = &body["id"];
    match method(body) {
        "initialize" if !modern => {
            let version = body["params"]["protocolVersion"]
                .as_str()
                .filter(|value| LEGACY.contains(value))
                .unwrap_or(LEGACY[0]);
            rpc_result(
                id,
                json!({
                    "protocolVersion":version,"capabilities":{"tools":{"listChanged":true}},
                    "serverInfo":{"name":"orkestr-threads","version":"1.0.0","websiteUrl":"https://orkestr.de"},
                    "instructions":INSTRUCTIONS
                }),
                false,
            )
        }
        "server/discover" if modern => rpc_result(id, discover(), true),
        "ping" if !modern => rpc_result(id, json!({}), false),
        "tools/list" => {
            let Some(current) = cx.current().await else {
                return rpc_error(id, -32000, "Invalid token");
            };
            rpc_result(id, Tool::list(&current, modern), modern)
        }
        "tools/call" => call(cx, body, modern).await,
        "events/list" if modern => rpc_result(id, json!({"events":[]}), true),
        "events/subscribe" | "events/unsubscribe" if modern => {
            rpc_error(id, -32602, "Events are unavailable")
        }
        _ => rpc_error(id, -32601, "Method not found"),
    }
}

fn count(modern: bool, operation: Option<Operation>, outcome: ToolOutcome) {
    super::counters::tool_call(Era::of(modern), operation.map(|op| op as usize), outcome);
}

/// A tool call the request deadline cut off before or while it ran.
fn count_deadline(item: &Value, modern: bool) {
    if method(item) == "tools/call" {
        let name = item["params"]["name"].as_str().unwrap_or_default();
        let name = if modern { name.trim() } else { name };
        count(modern, Operation::find(name), ToolOutcome::Deadline);
    }
}

async fn call(cx: &operations::Call, body: &Value, modern: bool) -> Box<RawValue> {
    let id = &body["id"];
    let params = &body["params"];
    let name = params["name"].as_str().unwrap_or_default();
    let name = if modern { name.trim() } else { name };
    let Some(operation) = Operation::find(name) else {
        count(modern, None, ToolOutcome::UnknownTool);
        return if modern {
            rpc_error(id, -32602, format!("Unknown tool: {name}"))
        } else {
            rpc_result(
                id,
                tools::error_text(format!("MCP error -32602: Tool {name} not found")),
                false,
            )
        };
    };
    let current = if operation == Operation::Wait {
        let deadline = cx.deadline;
        if Instant::now() >= deadline {
            count(modern, Some(operation), ToolOutcome::Deadline);
            return rpc_result(id, tools::error_code("bridge_error"), modern);
        }
        match timeout_at(deadline, cx.current()).await {
            Ok(current) => current,
            Err(_) => {
                count(modern, Some(operation), ToolOutcome::Deadline);
                return rpc_result(id, tools::error_code("bridge_error"), modern);
            }
        }
    } else {
        cx.current().await
    };
    let Some(current) = current else {
        super::counters::refused(super::counters::Refusal::GrantEnded);
        return rpc_error(id, -32000, "Invalid token");
    };
    let args = &params["arguments"];
    let issues = operation.validate(args);
    let result = if !issues.is_empty() {
        super::counters::refused(super::counters::Refusal::InvalidArguments);
        if modern {
            tools::error_json(
                json!({"error":"invalid_arguments","issues":issues.iter().map(|issue| &issue.message).collect::<Vec<_>>()}),
            )
        } else {
            let labels = issues
                .iter()
                .map(|i| {
                    if i.path.is_empty() {
                        i.message.clone()
                    } else {
                        format!("{} at {}", i.message, i.path)
                    }
                })
                .collect::<Vec<_>>();
            tools::error_text(format!(
                "MCP error -32602: Input validation error: Invalid arguments for tool {name}: {}",
                labels.join("; ")
            ))
        }
    } else if !operation.permitted(&current) {
        super::counters::refused(super::counters::Refusal::InsufficientScope);
        tools::error_code("insufficient_scope")
    } else {
        let outcome = operations::run(cx, &current, operation, args).await;
        operation.count(outcome.is_error());
        let class = if outcome.is_error() {
            ToolOutcome::ToolError
        } else {
            ToolOutcome::Ok
        };
        count(modern, Some(operation), class);
        outcome
    };
    rpc_result(id, result, modern)
}

pub(crate) fn prometheus(out: &mut String) {
    tools::prometheus(out);
    super::counters::prometheus(out);
}

#[cfg(test)]
mod tests;
