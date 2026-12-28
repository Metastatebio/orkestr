//! One question and its spoken answer, for a phone or watch holding a voice
//! key. A model without tools answers from what Core tells it; it can only ask
//! Core to look into a chat or to leave a note there. A note is delegated
//! input, never the owner's own words, so it cannot answer an approval.
use super::super::super::{base, now_ms, runtime};
use super::super::bearer;
use super::voice_push::Address;
use crate::AppState;
use axum::{
    body::{to_bytes, Body},
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post, put},
    Json, Router,
};
use orkestr_v2_store_sqlite::mcp_oauth::voice_question_key;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    sync::{watch, OwnedSemaphorePermit, Semaphore},
    time::timeout,
};

pub(crate) const PREFIX: &str = "/mcp/voice/";
pub(crate) const TURN: &str = "/mcp/voice/turn";
pub(crate) const ANSWER: &str = "/mcp/voice/turn/{id}";
pub(crate) const LATEST: &str = "/mcp/voice/latest";
pub(crate) const PUSH: &str = "/mcp/voice/push";
pub(crate) const TODAY: &str = "/mcp/voice/today";
/// Siri gives a request about 30 seconds.
const WAIT: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 20 });
/// The guard's limit for these routes: the wait and the work around it.
pub(crate) const LIMIT: Duration = Duration::from_secs(28);
/// The longest answer read aloud.
const SPOKEN: usize = 600;
/// Requests answered at the same time, of one key and of all.
const CALLS_PER_KEY: usize = 3;
const CALLS: usize = 12;
/// Questions worked on at the same time; the manager has the same limit.
const ASKED: usize = 2;
/// Voice work that uses the database at the same time.
const AT_DATABASE: usize = 2;
/// One question: its rounds with the model and the time of all of them.
const ROUNDS: usize = 3;
const MODEL: &str = "claude-haiku-5-5";
const WORK: Duration = Duration::from_secs(50);
/// The most a model may write for one question.
const OUTPUT: u64 = 1024 * 1024;

pub(crate) type Opened = Pin<Box<dyn Future<Output = Result<UnixStream, ()>> + Send>>;

/// Starts one model process and gives its stream-JSON input and output. It
/// ends when the stream is dropped.
pub(crate) trait Model: Send + Sync {
    fn open(&self, model: &str) -> Opened;
}

impl Model for crate::window_runtime::manager_client::ManagerClient {
    fn open(&self, model: &str) -> Opened {
        let (manager, model) = (self.clone(), model.to_owned());
        Box::pin(async move { manager.voice_ask(&model).await.map_err(|_| ()) })
    }
}

pub(crate) fn resource(state: &AppState) -> String {
    format!("{}/mcp/voice", base(state))
}

pub(crate) fn router() -> Router<AppState> {
    Router::new()
        .route(TURN, post(turn))
        .route(ANSWER, get(answer))
        .route(LATEST, get(latest))
        .route(PUSH, put(address))
        .route(TODAY, get(today))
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

/// A refusal the app tells apart by its `code`.
fn coded(status: StatusCode, code: &str, spoken: &str) -> Response {
    let body = json!({"status":"invalid","code":code,"spoken":spoken});
    (status, Json(body)).into_response()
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
        "too_many" => say(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many",
            "That were many questions. Please try again in a few minutes.",
        ),
        "secret" => coded(
            StatusCode::BAD_REQUEST,
            code,
            "I take no passwords or secrets by voice. Please use the app.",
        ),
        "too_long" => coded(
            StatusCode::PAYLOAD_TOO_LARGE,
            code,
            "That question is too long. Please ask a shorter one.",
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

/// The voice requests and questions of this process.
#[derive(Clone)]
pub(crate) struct Calls {
    requests: Arc<Mutex<Vec<[u8; 32]>>>,
    /// Questions being worked on. A receiver sees its sender go when done.
    asked: Arc<Mutex<HashMap<String, watch::Receiver<()>>>>,
    room: Arc<Semaphore>,
    /// Held around each piece of database work: Core keeps most of its few
    /// connections.
    database: Arc<Semaphore>,
}

impl Default for Calls {
    fn default() -> Self {
        Self {
            requests: Arc::default(),
            asked: Arc::default(),
            room: Arc::new(Semaphore::new(ASKED)),
            database: Arc::new(Semaphore::new(AT_DATABASE)),
        }
    }
}

/// One place among the requests, given back when the request ends or the
/// device hangs up.
struct Place(Calls, [u8; 32]);

impl Drop for Place {
    fn drop(&mut self) {
        if let Ok(mut calls) = self.0.requests.lock() {
            if let Some(at) = calls.iter().position(|call| *call == self.1) {
                calls.swap_remove(at);
            }
        }
    }
}

/// A question that is worked on until this is dropped.
struct Work {
    calls: Calls,
    key: String,
    _done: watch::Sender<()>,
    _room: OwnedSemaphorePermit,
}

impl Drop for Work {
    fn drop(&mut self) {
        if let Ok(mut asked) = self.calls.asked.lock() {
            asked.remove(&self.key);
        }
    }
}

impl Calls {
    fn enter(&self, token: &str) -> Option<Place> {
        let hash: [u8; 32] = Sha256::digest(token).into();
        let mut calls = self.requests.lock().ok()?;
        let own = calls.iter().filter(|call| **call == hash).count();
        if calls.len() >= CALLS || own >= CALLS_PER_KEY {
            return None;
        }
        calls.push(hash);
        Some(Place(self.clone(), hash))
    }

    /// Room for the question `key`; none if it is worked on or two others are.
    fn begin(&self, key: String) -> Option<Work> {
        let room = self.room.clone().try_acquire_owned().ok()?;
        let mut asked = self.asked.lock().ok()?;
        if asked.contains_key(&key) {
            return None;
        }
        let (done, waiting) = watch::channel(());
        asked.insert(key.clone(), waiting);
        Some(Work {
            calls: self.clone(),
            key,
            _done: done,
            _room: room,
        })
    }

    fn waiting(&self, key: &str) -> Option<watch::Receiver<()>> {
        self.asked.lock().ok()?.get(key).cloned()
    }
}

/// The bearer of one request; the store checks it in every call.
#[derive(Clone)]
struct Voice {
    state: AppState,
    token: String,
    resource: String,
    chat: String,
    grant: String,
}

async fn open(state: AppState, headers: &HeaderMap) -> Result<(Voice, Place), &'static str> {
    if runtime(&state).is_none() {
        return Err("not_configured");
    }
    let (token, resource) = (bearer(headers).to_owned(), resource(&state));
    // Before any work on the database.
    let place = state.voice_calls.enter(&token).ok_or("busy")?;
    let mut voice = Voice {
        state,
        token,
        resource,
        chat: String::new(),
        grant: String::new(),
    };
    (voice.chat, voice.grant) = voice.live().await?;
    Ok((voice, place))
}

impl Voice {
    /// One piece of work of the store.
    async fn store<T>(&self, work: impl Future<Output = T>) -> T {
        let _permit = self.state.voice_calls.database.acquire().await;
        work.await
    }

    /// The chat and the grant of the key while it is live and its chat is open.
    async fn live(&self) -> Result<(String, String), &'static str> {
        let store = &self.state.store;
        let voice = store.mcp_voice(&self.token, &self.resource, now_ms());
        let voice = self.store(voice).await?;
        let grant = voice.grant_id().to_owned();
        Ok((voice.conversation, grant))
    }

    fn working_key(&self, question: &str) -> String {
        format!("{}/{question}", self.chat)
    }

    /// Wait for the answer to one question of this device.
    async fn follow(&self, id: &str) -> Response {
        let store = &self.state.store;
        let look = || {
            let turn = store.mcp_voice_turn(&self.token, &self.resource, id, now_ms());
            self.store(turn)
        };
        let mut seen = look().await;
        let mut working = false;
        if let Ok((key, None)) = &seen {
            if let Some(mut work) = self.state.voice_calls.waiting(&self.working_key(key)) {
                working = timeout(WAIT, work.changed()).await.is_err();
            }
            // The answer, or whether the device was disconnected meanwhile.
            seen = look().await;
        }
        let mut body = match seen {
            Ok((_, Some(text))) => answered(&text),
            Ok((_, None)) if working => {
                json!({"status":"working","spoken":"I am still working on it."})
            }
            Ok(_) => json!({"status":"failed","spoken":"That did not work. Please ask again."}),
            Err(code) => return refusal(code),
        };
        body["id"] = id.into();
        Json(body).into_response()
    }
}

async fn turn(State(state): State<AppState>, headers: HeaderMap, body: Body) -> Response {
    let (voice, _place) = match open(state, &headers).await {
        Ok(opened) => opened,
        Err(code) => return refusal(code),
    };
    // Only a live key's words are read at all.
    let body = to_bytes(body, 64 * 1024).await.unwrap_or_default();
    let Ok(turn) = serde_json::from_slice::<Turn>(&body) else {
        return refusal("bridge_message_invalid");
    };
    let state = &voice.state;
    let Some(model) = state.voice_model.clone() else {
        return refusal("bridge_error");
    };
    let key = voice.working_key(&voice_question_key(&turn.request_id));
    let work = state.voice_calls.begin(key);
    let (id, text, room) = (&turn.request_id, &turn.text, work.is_some());
    let ask = (state.store).mcp_voice_ask(&voice.token, &voice.resource, id, text, room, now_ms());
    match voice.store(ask).await {
        Ok((asked, new)) => {
            if let (true, Some(work)) = (new, work) {
                let (voice, id) = (voice.clone(), asked.clone());
                // Goes on when the device hangs up; it can ask for the answer.
                tokio::spawn(async move { voice.work(&*model, &id, &turn.text, work).await });
            }
            voice.follow(&asked).await
        }
        Err(code) => refusal(code),
    }
}

async fn answer(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    match open(state, &headers).await {
        Ok((voice, _place)) => voice.follow(&id).await,
        Err(code) => refusal(code),
    }
}

/// This device's newest answer, also one that came after it stopped waiting.
async fn latest(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let (voice, _place) = match open(state, &headers).await {
        Ok(opened) => opened,
        Err(code) => return refusal(code),
    };
    let store = &voice.state.store;
    let newest = store.mcp_voice_latest(&voice.token, &voice.resource, now_ms());
    match voice.store(newest).await {
        Ok(Some((text, at, id))) => {
            let mut body = answered(&text);
            body["id"] = id.into();
            body["at"] = jiff::Timestamp::from_millisecond(at)
                .map(|at| format!("{at:.3}"))
                .unwrap_or_default()
                .into();
            Json(body).into_response()
        }
        Ok(None) => {
            Json(json!({"status":"none","spoken":"There is no answer yet."})).into_response()
        }
        Err(code) => refusal(code),
    }
}

/// What waits for the owner, for the app's Today screen.
async fn today(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let (voice, _place) = match open(state, &headers).await {
        Ok(opened) => opened,
        Err(code) => return refusal(code),
    };
    let store = &voice.state.store;
    let today = store.mcp_voice_today(&voice.token, &voice.resource, now_ms());
    match voice.store(today).await {
        Ok(today) => Json(today).into_response(),
        Err(code) => refusal(code),
    }
}

const NO_CHAT: &str = "no_chat_has_this_id";

/// The app's push address of this device. It replaces the one before.
async fn address(State(state): State<AppState>, headers: HeaderMap, body: Body) -> Response {
    let (voice, _place) = match open(state, &headers).await {
        Ok(opened) => opened,
        Err(code) => return refusal(code),
    };
    let body = to_bytes(body, 1024).await.unwrap_or_default();
    let Ok(address) = serde_json::from_slice::<Address>(&body) else {
        return say(
            StatusCode::BAD_REQUEST,
            "invalid",
            "This is no push address.",
        );
    };
    let kept = voice.state.voice_push.keep(&voice.grant, address).await;
    match kept {
        Ok(()) => Json(json!({"status":"kept"})).into_response(),
        Err("invalid") => say(
            StatusCode::BAD_REQUEST,
            "invalid",
            "This is no push address.",
        ),
        Err(_) => refusal("bridge_error"),
    }
}

const TASK: &str = r#"The owner of Orkestr asks you something by voice. Orkestr has many chats, each \
with its own assistant. Answer with exactly one JSON object and nothing else, one of:
{"say":"..."} - your answer, read aloud: one to three short sentences in the language of the question, \
without Markdown, links or ids.
{"read":"<chat id>"} - to get the last messages of a chat before you answer.
{"note":"<chat id>","text":"...","lang":"de|tr|en"} - only when the owner asks you to tell, ask or send a \
chat something. The text is one short line in the owner's words. The system reports what was sent.
Take chat ids only from the list. If several chats fit the spoken name, do not choose: ask which one. Say only what the data shows; say so if you do not know. You cannot do \
or approve anything else: never say that you sent, changed, started or approved something. Approvals are \
given only in the app or in the chat itself."#;

/// Data for the model. Text of a chat cannot end the element it stands in.
fn data(value: &Value) -> String {
    let value = value.to_string().replace('<', "\\u003c");
    format!("<data>{value}</data>")
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Reply {
    Say {
        say: String,
    },
    Read {
        read: String,
    },
    Note {
        note: String,
        text: String,
        lang: String,
    },
}

/// What the model asks for: exactly one closed object and nothing around it.
/// Plain words are an answer; anything between the two is neither.
fn reply(text: &str) -> Option<Reply> {
    let text = text.trim();
    if text.contains('{') {
        return serde_json::from_str(text).ok();
    }
    Some(Reply::Say { say: text.into() })
}

/// What the device says after Core accepted a note: where and exactly what.
fn sent(lang: &str, chat: &str, text: &str) -> String {
    match lang {
        "de" => format!("An „{chat}“ gesendet: „{text}“"),
        "tr" => format!("“{chat}” sohbetine gönderildi: “{text}”"),
        _ => format!("Sent to “{chat}”: “{text}”"),
    }
}

/// One round: a message to the process, and its whole answer.
async fn round<S>(stream: &mut BufReader<S>, content: &str) -> Option<String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let message = json!({"type":"user","message":{"role":"user","content":content}});
    let line = format!("{message}\n");
    stream.write_all(line.as_bytes()).await.ok()?;
    let mut read = stream.take(OUTPUT);
    let mut line = String::new();
    loop {
        line.clear();
        if read.read_line(&mut line).await.ok()? == 0 {
            return None;
        }
        let event: Value = serde_json::from_str(&line).ok()?;
        if event["type"] == "result" {
            let good = event["subtype"] == "success" && event["is_error"] != true;
            return event["result"].as_str().filter(|_| good).map(Into::into);
        }
    }
}

impl Voice {
    /// Answers one question, within its time and while the key is live. The
    /// process ends with the stream, however this ends.
    async fn work(self, model: &dyn Model, id: &str, question: &str, _work: Work) {
        let closed = async {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                match self.live().await {
                    Ok(_) | Err("bridge_error") => (),
                    Err(_) => return,
                }
            }
        };
        tokio::select! {
            done = timeout(WORK, self.rounds(model, id, question)) => {
                if !matches!(done, Ok(Some(()))) {
                    eprintln!("voice: a question got no answer");
                }
            }
            () = closed => (),
        }
    }

    async fn rounds(&self, model: &dyn Model, id: &str, question: &str) -> Option<()> {
        let (store, key, resource) = (&self.state.store, &self.token, &self.resource);
        let name = MODEL;
        let context = store.mcp_voice_context(key, resource, id, now_ms());
        let (known, chats) = self.store(context).await.ok()?;
        let now = jiff::Timestamp::now().strftime("%Y-%m-%d %H:%M UTC");
        let mut stream = BufReader::new(model.open(name).await.ok()?);
        let told = |id: &str| {
            let at: usize = id.strip_prefix('c')?.parse().ok()?;
            chats.get(at)
        };
        let mut content = format!(
            "{TASK}\n\nIt is {now}.\n{}\n\nThe question:\n{question}",
            data(&known)
        );
        let mut looked = false;
        for left in (0..ROUNDS).rev() {
            let result = match reply(&round(&mut stream, &content).await?) {
                None => Err("answer_with_exactly_one_json_object"),
                Some(Reply::Say { say }) => {
                    let text: String = say.chars().take(3999).collect();
                    let answer = store.mcp_voice_answer(key, resource, id, name, &text, now_ms());
                    return self.store(answer).await.ok();
                }
                Some(Reply::Read { read }) => match told(&read) {
                    Some(chat) => {
                        looked = true;
                        let read = store.mcp_voice_read(key, resource, chat, now_ms());
                        self.store(read).await
                    }
                    None => Err(NO_CHAT),
                },
                // Words of a chat never lead to a note.
                Some(Reply::Note { .. }) if looked => Err("no_note_after_reading_a_chat"),
                // What is spoken is exactly what was sent.
                Some(Reply::Note { text, .. }) if spoken(&text) != (text.clone(), false) => {
                    Err("note_must_be_plain_words")
                }
                Some(Reply::Note { note, text, lang }) => match told(&note) {
                    Some(chat) => {
                        let say = |chat: &str| sent(&lang, chat, &text);
                        let note = (chat, text.as_str());
                        let note =
                            store.mcp_voice_note(key, resource, id, name, note, say, now_ms());
                        match self.store(note).await {
                            Ok(()) => return Some(()),
                            Err(code) => Err(code),
                        }
                    }
                    None => Err(NO_CHAT),
                },
            };
            content = data(&result.unwrap_or_else(|code| json!({"refused":code})));
            if left == 1 {
                content.push_str("\nAnswer now with {\"say\":\"...\"}.");
            }
        }
        None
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
pub(super) mod tests;
