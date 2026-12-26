//! `list_thread_files` and `get_thread_file`: the files of a chat's attachment
//! store, as text in the answer or through a one-time download link.
use super::links::{hash, no_link, page, refused, Entry, LINK_TTL};
use super::{string, Call};
use crate::mcp_oauth::{
    base,
    bridge::tools::{self, Operation, Output},
    now_ms, runtime, McpOAuth,
};
use crate::AppState;
use axum::{
    body::{Body, Bytes},
    extract::State,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use orkestr_v2_store_sqlite::mcp_oauth::{ChatFile, Principal};
use serde_json::{json, Value};
use std::{io::Read as _, sync::Arc};
use tokio::io::AsyncReadExt as _;

pub(crate) const DOWNLOADS: &str = "/mcp/download/";
pub(crate) const DOWNLOAD: &str = "/mcp/download/file";
/// Newest files named in one answer.
const LISTED: usize = 200;
/// Largest file read as text, and the characters of one answer.
const TEXT_MAX: u64 = 4 * 1024 * 1024;
const TEXT_PAGE: usize = 20_000;
const CHUNK: usize = 64 * 1024;

/// The file a download link is for.
#[derive(Clone)]
pub(crate) struct Download {
    cx: Call,
    thread: String,
    id: String,
    asked_at_ms: i64,
}

pub(super) async fn run(cx: &Call, p: &Principal, operation: Operation, input: &Value) -> Output {
    let done = if operation == Operation::ListFiles {
        list(cx, p, input).await
    } else {
        fetch(cx, p, input).await
    };
    done.map_or_else(tools::error_code, tools::success)
}

/// Whether its type says it is text; its bytes decide.
fn textual(file: &ChatFile) -> bool {
    let kind = file.mime.split(';').next().unwrap_or_default().trim();
    file.size <= TEXT_MAX
        && (kind.starts_with("text/")
            || kind.ends_with("+json")
            || kind.ends_with("+xml")
            || matches!(
                kind,
                "application/json"
                    | "application/xml"
                    | "application/yaml"
                    | "application/x-yaml"
                    | "application/javascript"
                    | "application/sql"
                    | "application/x-sh"
                    | "application/csv"
            ))
}

async fn list(cx: &Call, p: &Principal, input: &Value) -> Result<Value, &'static str> {
    let thread = string(input, "thread_id");
    let files = cx.state.store.mcp_chat_files(p, thread).await?;
    let shown: Vec<_> = files
        .iter()
        .take(LISTED)
        .map(|file| {
            let mut shown = json!(file);
            shown["inline"] = textual(file).into();
            shown
        })
        .collect();
    Ok(json!({"threadId":thread,"files":shown,"total":files.len()}))
}

async fn fetch(cx: &Call, p: &Principal, input: &Value) -> Result<Value, &'static str> {
    let thread = string(input, "thread_id");
    let id = string(input, "file_id");
    let (file, open) = cx.state.store.mcp_open_chat_file(p, thread, id).await?;
    let mut answer = json!({"threadId":thread,"name":file.name,"mime":file.mime,"size":file.size});
    if input["as_link"] != true && textual(&file) {
        let offset = input["offset"].as_u64().unwrap_or(0);
        let text = tokio::task::spawn_blocking(move || {
            let mut text = String::new();
            let read = open.take(TEXT_MAX).read_to_string(&mut text);
            read.ok().map(|_| text).filter(|text| !text.contains('\0'))
        });
        if let Some(text) = text.await.map_err(|_| "bridge_error")? {
            let total = text.chars().count();
            let from = usize::try_from(offset).unwrap_or(total).min(total);
            let part: String = text.chars().skip(from).take(TEXT_PAGE).collect();
            let end = from + part.chars().count();
            answer["delivery"] = "read".into();
            answer["text"] = part.into();
            answer["offset"] = from.into();
            answer["total_chars"] = total.into();
            if end < total {
                answer["next_offset"] = end.into();
            }
            return Ok(answer);
        }
    }
    let runtime = runtime(&cx.state).ok_or("bridge_error")?;
    let secret = runtime.downloads.put(Download {
        cx: cx.clone(),
        thread: thread.into(),
        id: id.into(),
        asked_at_ms: now_ms(),
    });
    let address = base(&cx.state);
    answer["delivery"] = "link".into();
    // As for uploads, the secret is in no address the server sees.
    answer["url"] = format!("{address}{DOWNLOADS}#{secret}").into();
    answer["expiresInSeconds"] = LINK_TTL.as_secs().into();
    answer["next"] = format!("If you can run commands with network access, fetch the file with: curl -fsS -H 'Authorization: Bearer {secret}' -o FILE {address}{DOWNLOAD}. A download that breaks off can be repeated. Otherwise give the owner this link: it opens a page that saves the file. The link gives the file once.").into();
    Ok(answer)
}

pub(in super::super) fn router() -> Router<AppState> {
    Router::new()
        .route(DOWNLOADS, get(async || page(PAGE)))
        .route(DOWNLOAD, get(download))
}

/// Gives the link back unless the whole file went out.
struct Handed {
    runtime: Arc<McpOAuth>,
    link: Option<(String, Entry<Download>)>,
}

impl Drop for Handed {
    fn drop(&mut self) {
        if let Some((key, link)) = self.link.take() {
            self.runtime.downloads.give_back(key, link);
        }
    }
}

async fn download(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(runtime) = runtime(&state) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let key = hash(super::super::bearer(&headers));
    let Some(link) = runtime.downloads.take(&key) else {
        return no_link();
    };
    let wanted = link.1.clone();
    let mut handed = Handed {
        runtime,
        link: Some((key, link)),
    };
    let gone = |code| {
        refused(
            StatusCode::CONFLICT,
            code,
            "The file cannot be fetched. Ask the assistant to look again.",
        )
    };
    // The grant, the chat and the file count as they are now.
    let store = &state.store;
    let principal = store.mcp_principal_asked(
        &wanted.cx.token,
        &wanted.cx.resource,
        wanted.asked_at_ms,
        now_ms(),
    );
    let Ok(Some(principal)) = principal.await else {
        return gone("bridge_grant_revoked");
    };
    let opened = store.mcp_open_chat_file(&principal, &wanted.thread, &wanted.id);
    let (file, open) = match opened.await {
        Ok(opened) => opened,
        Err(code) => return gone(code),
    };
    if file.size == 0 {
        handed.link = None;
    }
    let start = (tokio::fs::File::from_std(open), file.size, handed);
    let body = futures_util::stream::unfold(start, |(mut open, left, mut handed)| async move {
        if left == 0 {
            return None;
        }
        let mut part = vec![0; CHUNK.min(usize::try_from(left).unwrap_or(CHUNK))];
        let read = open.read(&mut part).await.and_then(|read| match read {
            0 => Err(std::io::ErrorKind::UnexpectedEof.into()),
            read => Ok(read),
        });
        let read = match read {
            Ok(read) => read,
            Err(error) => return Some((Err(error), (open, 0, handed))),
        };
        part.truncate(read);
        let left = left - read as u64;
        if left == 0 {
            handed.link = None;
        }
        Some((
            Ok::<_, std::io::Error>(Bytes::from(part)),
            (open, left, handed),
        ))
    });
    let name: String = file
        .name
        .bytes()
        .map(|byte| match byte {
            b if b.is_ascii_alphanumeric() || b"-._~".contains(&b) => (b as char).to_string(),
            b => format!("%{b:02X}"),
        })
        .collect();
    let disposition = format!("attachment; filename=\"file\"; filename*=UTF-8''{name}");
    (
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
            (header::CONTENT_LENGTH, file.size.to_string()),
            (header::CONTENT_DISPOSITION, disposition),
        ],
        Body::from_stream(body),
    )
        .into_response()
}

const PAGE: &str = r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Save a file from Orkestr</title><style nonce="{nonce}">body{font:16px/1.5 system-ui,sans-serif;max-width:34rem;margin:3rem auto;padding:0 1rem}button{font:inherit;margin:.6rem 0;display:block;padding:.6rem 1.2rem}</style></head><body><h1>Save a file from Orkestr</h1><p>The link gives the file once.</p><button id="save">Save file</button><p id="state" role="status"></p><script nonce="{nonce}">
const save=document.getElementById('save'),state=document.getElementById('state');
save.onclick=async()=>{save.disabled=true;state.textContent='Loading...';
try{const r=await fetch('/mcp/download/file',{credentials:'omit',cache:'no-store',headers:{authorization:'Bearer '+location.hash.slice(1)}});
if(r.ok){const n=/filename\*=UTF-8''(.*)$/.exec(r.headers.get('content-disposition')||''),a=document.createElement('a');
a.href=URL.createObjectURL(await r.blob());a.download=n?decodeURIComponent(n[1]):'file';document.body.append(a);a.click();a.remove();state.textContent='Saved. You can close this page.';return}
const v=await r.json().catch(()=>({}));state.textContent=v.detail||'The file could not be loaded. Try again.'}catch(e){state.textContent='The connection broke. Try again.'}
save.disabled=false}
</script></body></html>"#;

#[cfg(test)]
#[path = "files_tests.rs"]
mod tests;
