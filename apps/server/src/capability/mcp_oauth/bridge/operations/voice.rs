//! One question and its spoken answer, for a phone or watch holding a voice
//! key. The key reaches one chat. What is said is stored as delegated input,
//! never as the owner's own words, so it cannot answer an approval.
use super::{wait, Call};
use crate::mcp_oauth::{base, now_ms, runtime};
use crate::AppState;
use axum::{
    extract::{rejection::JsonRejection, DefaultBodyLimit, Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use orkestr_v2_store_sqlite::mcp_oauth::{Access, SendError, SendRequest};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::time::Instant;

pub(crate) const PREFIX: &str = "/mcp/voice/";
pub(crate) const TURN: &str = "/mcp/voice/turn";
pub(crate) const ANSWER: &str = "/mcp/voice/turn/{id}";
pub(crate) const LATEST: &str = "/mcp/voice/latest";
/// Siri gives a request about 30 seconds.
const WAIT_SECONDS: u32 = if cfg!(test) { 1 } else { 20 };
/// The guard's limit for these routes: the wait and the work around it.
pub(crate) const LIMIT: Duration = Duration::from_secs(28);
/// The longest answer read aloud.
const SPOKEN: usize = 600;

pub(crate) fn resource(state: &AppState) -> String {
    format!("{}/mcp/voice", base(state))
}

pub(crate) fn router() -> Router<AppState> {
    Router::new()
        .route(TURN, post(turn))
        .route(ANSWER, get(answer))
        .route(LATEST, get(latest))
        .layer(DefaultBodyLimit::max(64 * 1024))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Turn {
    /// The same id never starts a second job.
    request_id: String,
    text: String,
}

/// Every answer, also a refusal, has a sentence the device can read aloud.
fn say(status: StatusCode, state: &str, spoken: &str) -> Response {
    (status, Json(json!({"status":state,"spoken":spoken}))).into_response()
}

fn refusal(code: &str) -> Response {
    match code {
        "not_configured" => crate::mcp_oauth::not_found(),
        "bridge_grant_revoked" | "insufficient_scope" => say(
            StatusCode::UNAUTHORIZED,
            "disconnected",
            "This device is not connected to Orkestr.",
        ),
        "bridge_thread_not_found" => say(
            StatusCode::NOT_FOUND,
            "not_found",
            "The voice chat is not available.",
        ),
        "bridge_message_not_found" => say(
            StatusCode::NOT_FOUND,
            "not_found",
            "I do not know this question.",
        ),
        "bridge_message_invalid" => say(
            StatusCode::BAD_REQUEST,
            "invalid",
            "I did not hear a question.",
        ),
        _ => say(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "Orkestr is not available right now. Please try again.",
        ),
    }
}

/// The call of a live key and the only chat it reaches.
async fn open(state: AppState, headers: &HeaderMap) -> Result<(Call, String), &'static str> {
    if runtime(&state).is_none() {
        return Err("not_configured");
    }
    let (token, resource) = (super::super::bearer(headers).to_owned(), resource(&state));
    let principal = state
        .store
        .mcp_principal(&token, &resource, now_ms())
        .await
        .map_err(|_| "bridge_error")?
        .ok_or("bridge_grant_revoked")?;
    let chat = state
        .store
        .mcp_bridge_conversations(&principal.grant, Access::Observe)
        .await
        .map_err(|_| "bridge_error")?
        .pop()
        .ok_or("bridge_thread_not_found")?;
    let cx = Call {
        state,
        token,
        resource,
        principal,
        deadline: Instant::now() + LIMIT,
    };
    Ok((cx, chat.thread_id))
}

async fn turn(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<Turn>, JsonRejection>,
) -> Response {
    let (cx, thread) = match open(state, &headers).await {
        Ok(open) => open,
        Err(code) => return refusal(code),
    };
    let Ok(Json(turn)) = body else {
        return refusal("bridge_message_invalid");
    };
    let request = SendRequest {
        thread_id: &thread,
        request_id: &turn.request_id,
        text: &turn.text,
        deliver_to_whatsapp: false,
    };
    let sent = cx
        .state
        .store
        .mcp_send(&cx.token, &cx.resource, request, now_ms())
        .await;
    match sent {
        Ok(sent) => follow(&cx, &thread, &sent.message_id).await,
        Err(SendError::RateLimited { .. }) => say(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many",
            "That were many questions. Please try again in a few minutes.",
        ),
        Err(SendError::Code(code)) => refusal(code),
    }
}

async fn answer(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    match open(state, &headers).await {
        Ok((cx, thread)) => follow(&cx, &thread, &id).await,
        Err(code) => refusal(code),
    }
}

/// Wait for the answer to one question.
async fn follow(cx: &Call, thread: &str, id: &str) -> Response {
    let state = match wait(cx, thread, id, WAIT_SECONDS).await {
        Ok(state) => state,
        // A slow store after the question was stored: it is still worked on.
        Err("bridge_error") => json!({"status":"still_working"}),
        Err(code) => return refusal(code),
    };
    let mut body = match state["status"].as_str() {
        Some("answered") => answered(state["reply"]["text"].as_str().unwrap_or_default()),
        Some("still_working") => json!({"status":"working",
            "spoken":"I am on it. Ask for the last answer in a moment."}),
        Some("completed_without_reply") => json!({"status":"done","spoken":"Done."}),
        _ => json!({"status":"failed","spoken":"That did not work. Please ask again."}),
    };
    body["id"] = id.into();
    Json(body).into_response()
}

/// The chat's newest answer, also one that came after a longer job.
async fn latest(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let (cx, thread) = match open(state, &headers).await {
        Ok(open) => open,
        Err(code) => return refusal(code),
    };
    let history = cx
        .state
        .store
        .mcp_thread_history(&cx.principal, &thread, "", 100)
        .await;
    let messages = match history {
        Ok(history) => history.messages,
        Err(code) => return refusal(code),
    };
    let newest = messages
        .iter()
        .rev()
        .find(|message| message.role == "assistant" && message.actor["kind"] == "assistant");
    match newest {
        Some(message) => {
            let mut body = answered(&message.text);
            body["at"] = message.created_at.as_str().into();
            Json(body).into_response()
        }
        None => say(StatusCode::OK, "none", "There is no answer yet."),
    }
}

fn answered(text: &str) -> Value {
    let (spoken, more) = spoken(text);
    json!({"status":"answered","spoken":spoken,"more":more})
}

/// `text` without Markdown marks and link addresses, cut after a sentence.
/// The flag says that the chat has more.
fn spoken(text: &str) -> (String, bool) {
    let mut plain = String::new();
    for line in text.lines().filter(|line| !line.starts_with("```")) {
        let line = line.trim().trim_start_matches(['#', '>', '-', '*', ' ']);
        let mut rest = line;
        // `[name](address)` keeps its name.
        while let Some((before, name, after)) = rest.split_once("](").and_then(|(head, tail)| {
            let (before, name) = head.rsplit_once('[')?;
            Some((before, name, tail.split_once(')')?.1))
        }) {
            plain.push_str(before);
            plain.push_str(name);
            rest = after;
        }
        plain.push_str(rest);
        plain.push(' ');
    }
    let words: Vec<_> = plain
        .split_whitespace()
        .filter(|word| !word.contains("://"))
        .collect();
    let plain = words.join(" ").replace(['*', '`'], "");
    let Some((end, _)) = plain.char_indices().nth(SPOKEN) else {
        return (plain, false);
    };
    let cut = &plain[..end];
    let end = cut
        .rfind(['.', '!', '?'])
        .map(|at| at + 1)
        .or_else(|| cut.rfind(' '))
        .unwrap_or(end);
    (cut[..end].trim_end().to_owned(), true)
}

#[cfg(test)]
#[path = "voice_tests.rs"]
mod tests;
