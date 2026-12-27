//! One question and its spoken answer, for a phone or watch holding a voice
//! key. The key reaches one chat. What is said is stored as delegated input,
//! never as the owner's own words, so it cannot answer an approval.
use super::{wait_until, Call};
use crate::mcp_oauth::{base, now_ms, runtime};
use crate::AppState;
use axum::{
    extract::{rejection::JsonRejection, DefaultBodyLimit, Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use orkestr_v2_store_sqlite::mcp_oauth::{SendError, SendRequest};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{AcquireError, Semaphore, SemaphorePermit};
use tokio::time::Instant;

pub(crate) const PREFIX: &str = "/mcp/voice/";
pub(crate) const TURN: &str = "/mcp/voice/turn";
pub(crate) const ANSWER: &str = "/mcp/voice/turn/{id}";
pub(crate) const LATEST: &str = "/mcp/voice/latest";
/// Siri gives a request about 30 seconds.
const WAIT_SECONDS: u64 = if cfg!(test) { 1 } else { 20 };
/// The guard's limit for these routes: the wait and the work around it.
pub(crate) const LIMIT: Duration = Duration::from_secs(28);
/// The longest answer read aloud.
const SPOKEN: usize = 600;
/// Requests answered at the same time, of one key and of all.
const CALLS_PER_KEY: usize = 3;
const CALLS: usize = 12;
/// Those that use the database at the same time.
const AT_DATABASE: usize = 2;

pub(crate) fn resource(state: &AppState) -> String {
    format!("{}/mcp/voice", base(state))
}

/// Whether `beta.json` limits this conversation to reading chats and notes.
pub(crate) fn is_voice_chat(state: &AppState, conversation: &str) -> bool {
    state
        .voice_chats
        .iter()
        .any(|chat| chat.to_string() == conversation)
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
        "bridge_request_conflict" => say(
            StatusCode::CONFLICT,
            "conflict",
            "This question got mixed up with another one. Please ask again.",
        ),
        "busy" => say(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many",
            "I am still working on other questions. Please try again in a moment.",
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

/// The voice requests being answered now, by the hash of their key.
#[derive(Clone)]
pub(crate) struct Calls {
    running: Arc<Mutex<Vec<[u8; 32]>>>,
    /// Held around each piece of database work, never while waiting for an
    /// answer: Core keeps most of its few connections.
    database: Arc<Semaphore>,
}

impl Default for Calls {
    fn default() -> Self {
        Self {
            running: Arc::default(),
            database: Arc::new(Semaphore::new(AT_DATABASE)),
        }
    }
}

/// One place among them, given back when the request ends or the device hangs up.
struct Place(Calls, [u8; 32]);

impl Calls {
    fn enter(&self, key: &str) -> Option<Place> {
        let hash: [u8; 32] = Sha256::digest(key).into();
        let mut calls = self.running.lock().ok()?;
        let own = calls.iter().filter(|call| **call == hash).count();
        if calls.len() >= CALLS || own >= CALLS_PER_KEY {
            return None;
        }
        calls.push(hash);
        Some(Place(self.clone(), hash))
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        if let Ok(mut calls) = self.0.running.lock() {
            if let Some(at) = calls.iter().position(|call| *call == self.1) {
                calls.swap_remove(at);
            }
        }
    }
}

/// A live key's request and the conversation id of the only chat it reaches.
struct Voice {
    cx: Call,
    chat: String,
    _place: Place,
}

async fn open(state: AppState, headers: &HeaderMap) -> Result<Voice, &'static str> {
    if runtime(&state).is_none() {
        return Err("not_configured");
    }
    let (token, resource) = (super::super::bearer(headers).to_owned(), resource(&state));
    // Before any work on the database.
    let place = state.voice_calls.enter(&token).ok_or("busy")?;
    let (principal, chat) = {
        let _permit = state.voice_calls.database.acquire().await;
        let store = &state.store;
        store.mcp_voice_chat(&token, &resource, now_ms()).await?
    };
    // Only a chat that is still limited to reading and notes.
    if !is_voice_chat(&state, &chat) {
        return Err("bridge_thread_not_found");
    }
    let cx = Call {
        state,
        token,
        resource,
        principal,
        deadline: Instant::now() + LIMIT,
    };
    Ok(Voice {
        cx,
        chat,
        _place: place,
    })
}

impl Voice {
    async fn database(&self) -> Result<SemaphorePermit<'_>, AcquireError> {
        self.cx.state.voice_calls.database.acquire().await
    }

    /// The state of one question, looked up every second until it is answered.
    async fn wait(&self, id: &str) -> Result<Value, &'static str> {
        let cx = &self.cx;
        let deadline = Instant::now() + Duration::from_secs(WAIT_SECONDS);
        wait_until(deadline.min(cx.deadline), || async {
            let _permit = self.database().await;
            let current = cx.current().await.ok_or("bridge_grant_revoked")?;
            let store = &cx.state.store;
            store.mcp_sent_state(&current, &self.chat, id).await
        })
        .await
    }

    /// Gives `body` out only if the key still opens the chat now, after the
    /// answer was read.
    async fn give(&self, body: Value) -> Response {
        let _permit = self.database().await;
        let (cx, store) = (&self.cx, &self.cx.state.store);
        let (key, resource, owner) = (&cx.token, &cx.resource, &cx.principal.grant.owner_id);
        let live = store.mcp_voice_live(owner, key, resource, &self.chat, now_ms());
        match live.await {
            Ok(true) => Json(body).into_response(),
            // Only for what to say: disconnected, or no such chat.
            Ok(false) => match store.mcp_voice_chat(key, resource, now_ms()).await {
                Ok(_) => refusal("bridge_error"),
                Err(code) => refusal(code),
            },
            Err(code) => refusal(code),
        }
    }

    /// Wait for the answer to one question. Each look at the store checks the
    /// key and the chat again, so a disconnected device stops waiting.
    async fn follow(&self, id: &str) -> Response {
        let state = match self.wait(id).await {
            Ok(state) => state,
            // A slow store after the question was stored: it is still worked on.
            Err("bridge_error") => json!({"status":"still_working"}),
            Err(code) => return refusal(code),
        };
        let mut body = match state["status"].as_str() {
            Some("answered") => answered(state["reply"]["text"].as_str().unwrap_or_default()),
            Some("still_working") => {
                json!({"status":"working","spoken":"I am still working on it."})
            }
            Some("completed_without_reply") => json!({"status":"done","spoken":"Done."}),
            _ => json!({"status":"failed","spoken":"That did not work. Please ask again."}),
        };
        body["id"] = id.into();
        self.give(body).await
    }
}

async fn turn(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<Turn>, JsonRejection>,
) -> Response {
    let voice = match open(state, &headers).await {
        Ok(voice) => voice,
        Err(code) => return refusal(code),
    };
    let Ok(Json(turn)) = body else {
        return refusal("bridge_message_invalid");
    };
    let request = SendRequest {
        thread_id: &voice.chat,
        request_id: &turn.request_id,
        text: &turn.text,
        deliver_to_whatsapp: false,
    };
    let cx = &voice.cx;
    let store = &cx.state.store;
    let sent = {
        let _permit = voice.database().await;
        let sent = store.mcp_send(&cx.token, &cx.resource, request, now_ms());
        sent.await
    };
    match sent {
        Ok(sent) => voice.follow(&sent.message_id).await,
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
        Ok(voice) => voice.follow(&id).await,
        Err(code) => refusal(code),
    }
}

/// The chat's newest answer, also one that came after a longer job.
async fn latest(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let voice = match open(state, &headers).await {
        Ok(voice) => voice,
        Err(code) => return refusal(code),
    };
    let store = &voice.cx.state.store;
    let newest = {
        let _permit = voice.database().await;
        let answer = store.mcp_voice_answer(&voice.cx.principal, &voice.chat);
        answer.await
    };
    let body = match newest {
        Ok(Some((text, at))) => {
            let mut body = answered(&text);
            body["at"] = at.into();
            body
        }
        Ok(None) => json!({"status":"none","spoken":"There is no answer yet."}),
        Err(code) => return refusal(code),
    };
    voice.give(body).await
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
