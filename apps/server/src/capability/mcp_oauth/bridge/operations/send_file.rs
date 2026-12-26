//! `send_file_to_thread`: a file reaches a chat through the client's own file
//! parameter (ChatGPT), inline in the call, or through a one-time upload link.
use super::{outcome, request_id, send_outcome, string, Call};
use crate::mcp_oauth::{
    base, bridge::tools, bridge::tools::Output, client_metadata::public_address, now_ms, runtime,
};
use crate::AppState;
use axum::{
    body::Body,
    extract::{Path, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::{get, put},
    Json, Router,
};
use futures_util::StreamExt as _;
use orkestr_v2_store_sqlite::mcp_oauth::{
    Principal, SendError, SendRequest, SentFile, FILE_MAX_BYTES,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

pub(crate) const UPLOADS: &str = "/mcp/files/";
pub(crate) const UPLOAD: &str = "/mcp/files/{*name}";
/// The guard's limit for an upload, above the time its body gets.
pub(crate) const UPLOAD_LIMIT: Duration = Duration::from_secs(330);
const UPLOAD_TIME: Duration = Duration::from_secs(300);
const LINK_TTL: Duration = Duration::from_secs(15 * 60);
const LINKS_MAX: usize = 64;
const INLINE_MAX: usize = 64 * 1024;
const FETCH_TIMEOUT: Duration = Duration::from_secs(40);
/// Files in memory at once, each up to 16 MiB. A slow upload holds no
/// download back.
static DOWNLOADS: Semaphore = Semaphore::const_new(3);
static RECEIVING: Semaphore = Semaphore::const_new(3);

/// Error code and what to do about it.
type Failure = (&'static str, String);

fn failed(code: &'static str, detail: impl Into<String>) -> Failure {
    (code, detail.into())
}

/// Upload links by the hash of their secret. They live in memory only: after a
/// restart the assistant asks for a new one.
#[derive(Default)]
pub(crate) struct Links(Mutex<HashMap<String, Link>>);

#[derive(Clone)]
struct Link {
    cx: Call,
    thread: String,
    request: String,
    note: String,
    asked_at_ms: i64,
    expires: Instant,
}

impl Links {
    fn put(&self, link: Link) -> String {
        let secret = crate::browser::session_token();
        let mut links = self.0.lock().unwrap_or_else(|e| e.into_inner());
        links.retain(|_, link| link.expires > Instant::now());
        if links.len() >= LINKS_MAX {
            let oldest = links.iter().min_by_key(|(_, link)| link.expires);
            if let Some(oldest) = oldest.map(|(secret, _)| secret.clone()) {
                links.remove(&oldest);
            }
        }
        links.insert(hash(&secret), link);
        secret
    }

    fn open(&self, key: &str) -> bool {
        let links = self.0.lock().unwrap_or_else(|e| e.into_inner());
        links
            .get(key)
            .is_some_and(|link| link.expires > Instant::now())
    }

    /// The first whole file uses the link up; one that was not sent gives it
    /// back.
    fn take(&self, key: &str) -> Option<Link> {
        let mut links = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let link = links.remove(key)?;
        (link.expires > Instant::now()).then_some(link)
    }

    fn give_back(&self, key: String, link: Link) {
        let mut links = self.0.lock().unwrap_or_else(|e| e.into_inner());
        links.insert(key, link);
    }
}

fn hash(secret: &str) -> String {
    format!("{:x}", Sha256::digest(secret))
}

pub(super) async fn run(cx: &Call, p: &Principal, input: &Value) -> Output {
    let (cx, p, input) = (cx.clone(), p.clone(), input.clone());
    // A disconnected client must not cancel a hand-over in progress.
    tokio::spawn(async move { send(&cx, &p, &input).await })
        .await
        .unwrap_or_else(|_| Err(failed("bridge_error", "The file was not sent. Try again.")))
        .unwrap_or_else(|(code, detail)| {
            if detail.is_empty() {
                tools::error_code(code)
            } else {
                tools::error_json(json!({"error":code,"detail":detail}))
            }
        })
}

async fn send(cx: &Call, p: &Principal, input: &Value) -> Result<Output, Failure> {
    let thread = string(input, "thread_id");
    let store = &cx.state.store;
    match store.mcp_may_send_file(p, thread).await {
        Ok(()) => {}
        Err(code @ "bridge_thread_not_found") => {
            return Err(failed(
                code,
                "No chat has this thread_id or exact name. Look it up with list_threads, then pass its thread_id.",
            ))
        }
        Err(code) => return Ok(tools::error_code(code)),
    }
    let request = format!("f.{}", request_id(input));
    match store.mcp_file_receipt(p, thread, &request).await {
        Ok(None) => {}
        Ok(Some(sent)) => return Ok(tools::success(sent)),
        Err(code) => return Ok(outcome::<Value>(Err(code))),
    }
    let asked_at_ms = now_ms();
    let given = &input["file"];
    // Held until the file is stored: it bounds the files in memory.
    let mut _slot = None;
    let file = if given.is_object() {
        let hosts = runtime(&cx.state)
            .map(|runtime| runtime.config.file_hosts.clone())
            .unwrap_or_default();
        _slot = Some(
            DOWNLOADS
                .acquire()
                .await
                .map_err(|_| failed("bridge_error", ""))?,
        );
        SentFile {
            name: string(given, "file_name").into(),
            media_type: string(given, "mime_type").into(),
            bytes: download(string(given, "download_url").trim(), &hosts).await?,
            asked_at_ms,
        }
    } else if input["content_base64"].is_string() {
        let bytes = crate::message_attachments::decode_base64(string(input, "content_base64"))
            .filter(|bytes| !bytes.is_empty() && bytes.len() <= INLINE_MAX)
            .ok_or_else(|| {
                failed(
                    "file_content_invalid",
                    "content_base64 takes 1 byte to 64 KiB. Call again without it for an upload link.",
                )
            })?;
        SentFile {
            name: string(input, "file_name").into(),
            media_type: String::new(),
            bytes,
            asked_at_ms,
        }
    } else {
        return link(cx, input, thread, request);
    };
    let link = Link {
        cx: cx.clone(),
        thread: thread.into(),
        request,
        note: string(input, "note").into(),
        asked_at_ms,
        expires: Instant::now(),
    };
    Ok(match deliver(&link, file).await {
        Ok(value) => tools::success(value),
        Err(SendError::Code("file_size_invalid")) => {
            return Err(failed("file_size_invalid", "A file has 1 byte to 16 MiB."))
        }
        Err(error) => send_outcome(Err(error)),
    })
}

/// Store the file and tell the chat, as the assistant that asked for it.
async fn deliver(link: &Link, file: SentFile) -> Result<Value, SendError> {
    let request = SendRequest {
        thread_id: &link.thread,
        request_id: &link.request,
        text: &link.note,
        deliver_to_whatsapp: true,
    };
    let Call {
        state,
        token,
        resource,
        ..
    } = &link.cx;
    let (sent, file) = state
        .store
        .mcp_send_file(token, resource, request, file, now_ms())
        .await?;
    let mut value = serde_json::to_value(sent).unwrap_or_default();
    if let Some(file) = file {
        value["file"] = json!(file);
    }
    Ok(value)
}

fn link(cx: &Call, input: &Value, thread: &str, request: String) -> Result<Output, Failure> {
    let runtime = runtime(&cx.state).ok_or_else(|| failed("bridge_error", ""))?;
    let secret = runtime.links.put(Link {
        cx: cx.clone(),
        thread: thread.into(),
        request,
        note: string(input, "note").into(),
        asked_at_ms: now_ms(),
        expires: Instant::now() + LINK_TTL,
    });
    let page = format!("{}{UPLOADS}", base(&cx.state));
    // Behind the #, or in a header the web server masks, the secret reaches no
    // log; an address does.
    let url = format!("{page}#{secret}");
    Ok(tools::success(json!({
        "threadId":thread, "state":"waiting_for_file", "uploadUrl":url,
        "expiresInSeconds":LINK_TTL.as_secs(), "maxBytes":FILE_MAX_BYTES,
        "next":format!("Nothing was sent yet. If you can run commands with network access, upload the file with: curl -fsS -H 'Authorization: Bearer {secret}' -T FILE {page} (keep the final slash). An upload that breaks off can be repeated. Otherwise give the owner this link: it opens a page where they pick the file. The link takes one file."),
    })))
}

/// `*.name` covers the hosts below `name`; anything else is one exact host.
fn host_allowed(host: &str, hosts: &[String]) -> bool {
    hosts.iter().any(|entry| match entry.strip_prefix('*') {
        Some(suffix) => host.len() > suffix.len() && host.ends_with(suffix),
        None => host == entry,
    })
}

fn download_url(url: &str, hosts: &[String]) -> Result<reqwest::Url, Failure> {
    let parsed = reqwest::Url::parse(url)
        .ok()
        .filter(|url| {
            url.scheme() == "https"
                && url.username().is_empty()
                && url.password().is_none()
                && url.port().is_none()
        })
        .ok_or_else(|| failed("file_url_invalid", "download_url must be an https URL."))?;
    let host = parsed.host_str().unwrap_or_default();
    if !host_allowed(host, hosts) {
        // Name the host, never the signed URL.
        eprintln!("mcp file: download host refused: {host}");
        return Err(failed(
            "file_host_not_allowed",
            format!("Files are fetched from ChatGPT's file hosts only, not from {host}. Call again without file for an upload link."),
        ));
    }
    Ok(parsed)
}

async fn download(url: &str, hosts: &[String]) -> Result<Vec<u8>, Failure> {
    let url = download_url(url, hosts)?;
    let host = url.host_str().unwrap_or_default().to_owned();
    tokio::time::timeout(FETCH_TIMEOUT, async {
        let addresses: Vec<_> = tokio::net::lookup_host((host.as_str(), 443))
            .await
            .map_err(|_| unreachable_file("its host was not found"))?
            .collect();
        if addresses.is_empty() || !addresses.iter().all(|a| public_address(a.ip())) {
            return Err(unreachable_file("its host has no public address"));
        }
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .https_only(true)
            .no_proxy()
            .resolve_to_addrs(&host, &addresses)
            .build()
            .map_err(|_| unreachable_file("no connection"))?;
        fetch(&client, url).await
    })
    .await
    .unwrap_or_else(|_| Err(unreachable_file("it took too long")))
}

fn unreachable_file(why: &str) -> Failure {
    failed(
        "file_download_failed",
        format!("The file could not be fetched: {why}. Attach it again, or call without file for an upload link."),
    )
}

/// One answer without redirects, never more than the largest file.
async fn fetch(client: &reqwest::Client, url: reqwest::Url) -> Result<Vec<u8>, Failure> {
    let mut response = client
        .get(url)
        .send()
        .await
        .map_err(|_| unreachable_file("no connection"))?;
    if response.status() != reqwest::StatusCode::OK {
        let status = response.status().as_u16();
        return Err(unreachable_file(&format!("its host answered {status}")));
    }
    let large = || failed("file_too_large", "Files are limited to 16 MiB.");
    let announced = response.content_length().unwrap_or(0);
    if announced > FILE_MAX_BYTES as u64 {
        return Err(large());
    }
    let mut bytes = Vec::with_capacity(announced as usize);
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| unreachable_file("the connection broke"))?
    {
        if bytes.len() + chunk.len() > FILE_MAX_BYTES {
            return Err(large());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// Whether a browser on the address the upload page is served at sends this
/// upload. That is the connector's public address, not Core's own.
pub(crate) fn page_origin(state: &AppState, path: &str, origin: &str) -> bool {
    path.starts_with(UPLOADS) && runtime(state).is_some() && origin == base(state)
}

pub(in super::super) fn router() -> Router<AppState> {
    Router::new()
        .route(UPLOADS, get(upload_page).put(upload).post(upload))
        .route(UPLOAD, put(upload).post(upload))
}

type Refusal = (StatusCode, &'static str, &'static str);

fn refused(status: StatusCode, code: &'static str, detail: &str) -> Response {
    (status, Json(json!({"error":code,"detail":detail}))).into_response()
}

fn no_link() -> Response {
    refused(
        StatusCode::GONE,
        "upload_link_used_or_expired",
        "This upload link was used or has expired. Ask the assistant for a new one.",
    )
}

async fn upload(
    State(state): State<AppState>,
    path: Option<Path<String>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Some(runtime) = runtime(&state) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let key = hash(super::super::bearer(&headers));
    if !runtime.links.open(&key) {
        return no_link();
    }
    let name = path.map(|Path(name)| name).unwrap_or_default();
    let kind = headers.get(header::CONTENT_TYPE);
    let kind = kind.and_then(|v| v.to_str().ok()).unwrap_or_default();
    // curl's default type for a posted body says nothing about the file.
    let media_type = match kind {
        "application/x-www-form-urlencoded" => String::new(),
        kind => kind.to_owned(),
    };
    let Ok(slot) = RECEIVING.acquire().await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    // An upload that hangs or breaks off never touches the link.
    let bytes = match whole(body).await {
        Ok(bytes) => bytes,
        Err((status, code, detail)) => return refused(status, code, detail),
    };
    let Some(link) = runtime.links.take(&key) else {
        return no_link();
    };
    let file = SentFile {
        name,
        media_type,
        bytes,
        asked_at_ms: link.asked_at_ms,
    };
    // On its own task: a client that goes away neither cancels a delivery nor
    // takes the link with it, and the bytes count until they are stored.
    let work = tokio::spawn(async move {
        let _slot = slot;
        let answer = answer(deliver(&link, file).await);
        if answer.status() != StatusCode::OK {
            runtime.links.give_back(key, link);
        }
        answer
    });
    work.await
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// The whole body, or why not. Reading stops at the largest file.
async fn whole(body: Body) -> Result<Vec<u8>, Refusal> {
    let read = async {
        let mut bytes = Vec::new();
        let mut body = body.into_data_stream();
        while let Some(part) = body.next().await {
            let part = part.map_err(|_| {
                (
                    StatusCode::BAD_REQUEST,
                    "file_incomplete",
                    "The upload broke off. The link still works, send the file again.",
                )
            })?;
            if bytes.len() + part.len() > FILE_MAX_BYTES {
                return Err((
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "file_too_large",
                    "Files are limited to 16 MiB.",
                ));
            }
            bytes.extend_from_slice(&part);
        }
        if bytes.is_empty() {
            return Err((StatusCode::BAD_REQUEST, "file_empty", "The file is empty."));
        }
        Ok(bytes)
    };
    tokio::time::timeout(UPLOAD_TIME, read)
        .await
        .unwrap_or(Err((
            StatusCode::REQUEST_TIMEOUT,
            "file_incomplete",
            "The upload took too long. The link still works, send the file again.",
        )))
}

fn answer(delivered: Result<Value, SendError>) -> Response {
    match delivered {
        Ok(value) => Json(value).into_response(),
        Err(SendError::Code(code)) => refused(
            StatusCode::CONFLICT,
            code,
            "The file was not sent. Try again, or ask the assistant for a new link.",
        ),
        Err(SendError::RateLimited { .. }) => refused(
            StatusCode::TOO_MANY_REQUESTS,
            "bridge_message_rate_limited",
            "Too many messages from this assistant in the last hour. Try again later.",
        ),
    }
}

/// A page to pick the file on, for the owner or an assistant without a shell.
/// It is the same for every link: the secret stays in the browser.
async fn upload_page() -> Response {
    let nonce = &crate::browser::session_token()[..32];
    let page = PAGE.replace("{nonce}", nonce);
    let mut response = Html(page).into_response();
    let policy = format!("default-src 'none'; script-src 'nonce-{nonce}'; style-src 'nonce-{nonce}'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'");
    let headers = response.headers_mut();
    if let Ok(policy) = HeaderValue::from_str(&policy) {
        headers.insert(header::CONTENT_SECURITY_POLICY, policy);
    }
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    response
}

const PAGE: &str = r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Send a file to Orkestr</title><style nonce="{nonce}">body{font:16px/1.5 system-ui,sans-serif;max-width:34rem;margin:3rem auto;padding:0 1rem}input,button{font:inherit;margin:.6rem 0;display:block}button{padding:.6rem 1.2rem}</style></head><body><h1>Send a file to Orkestr</h1><p>Pick one file, up to 16 MB. It goes to the chat the assistant named.</p><label for="file">File</label><input id="file" type="file"><button id="send">Send</button><p id="state" role="status"></p><script nonce="{nonce}">
const file=document.getElementById('file'),send=document.getElementById('send'),state=document.getElementById('state');
send.onclick=async()=>{const f=file.files[0];if(!f){state.textContent='Pick a file first.';return}
if(f.size>16777216){state.textContent='This file is larger than 16 MB.';return}
send.disabled=true;state.textContent='Sending...';
try{const r=await fetch('/mcp/files/'+encodeURIComponent(f.name),{method:'PUT',body:f,credentials:'omit',headers:{authorization:'Bearer '+location.hash.slice(1)}});
const v=await r.json().catch(()=>({}));
if(r.ok){state.textContent='Sent. You can close this page.';return}
state.textContent=v.detail||'The file was not sent. Try again.'}catch(e){state.textContent='The connection broke. Try again.'}
send.disabled=false}
</script></body></html>"#;

#[cfg(test)]
#[path = "send_file_tests.rs"]
mod tests;
