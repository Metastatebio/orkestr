use super::{current_target, now_ms, request_id, send_outcome, string, Call};
use crate::mcp_oauth::bridge::tools::{self, Operation, Output};
use orkestr_v2_store_sqlite::mcp_oauth::{Access, Principal, SendRequest};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::{collections::HashSet, time::Duration};
use tokio::io::AsyncWriteExt as _;

const UPLOAD_REQUIRED: &str = "No downloadable file was attached. Ask Can to upload the file through this chat's Orkestr V2 web UI instead.";
const PATH: &str = "/usr/local/libexec/orkestr-connector-files/ocf";
const MAX_OUTPUT: u64 = 1 << 20;
type Failure = (&'static str, Option<String>);

fn failure(code: &'static str) -> Failure {
    (code, None)
}

fn exclusive() -> &'static Mutex<HashSet<(String, String)>> {
    static IN_FLIGHT: OnceLock<Mutex<HashSet<(String, String)>>> = OnceLock::new();
    IN_FLIGHT.get_or_init(Mutex::default)
}

struct InFlight((String, String));
impl Drop for InFlight {
    fn drop(&mut self) {
        exclusive()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.0);
    }
}

fn pick(object: &Value, fields: &[&str]) -> Map<String, Value> {
    fields
        .iter()
        .filter_map(|name| {
            object
                .get(name)
                .map(|value| ((*name).to_owned(), value.clone()))
        })
        .collect()
}

fn safe_name(value: &str) -> String {
    value
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_ascii_control())
        .collect::<String>()
        .trim_start_matches(|c: char| c == '-' || c == '.' || c.is_whitespace())
        .trim()
        .chars()
        .take(120)
        .collect()
}

async fn command(
    config: Option<&Path>,
    args: &[String],
    stdin: Option<&str>,
    timeout: u64,
) -> Result<Value, Failure> {
    if let Some(path) = config {
        return socket_command(path, args, stdin, timeout).await;
    }
    let path = Path::new(PATH);
    let meta = std::fs::metadata(path).map_err(|_| failure("connector_files_unavailable"))?;
    if !meta.is_file() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
        return Err(failure("connector_files_unavailable"));
    }
    let mut child = tokio::process::Command::new("/usr/bin/python3")
        .args(["-I", "-S", "-B", PATH])
        .args(args)
        .env_clear()
        .env(
            "PATH",
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        )
        .env("LANG", "C.UTF-8")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .stdin(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| failure("connector_files_unavailable"))?;
    use tokio::io::AsyncReadExt as _;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| failure("connector_files_failed"))?
        .take(MAX_OUTPUT + 1);
    let mut input = child
        .stdin
        .take()
        .ok_or_else(|| failure("connector_files_failed"))?;
    let result = tokio::time::timeout(Duration::from_secs(timeout), async {
        if let Some(value) = stdin {
            input.write_all(value.as_bytes()).await?;
        }
        drop(input);
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).await?;
        if bytes.len() as u64 > MAX_OUTPUT {
            return Ok::<_, std::io::Error>((false, bytes));
        }
        Ok((child.wait().await?.success(), bytes))
    })
    .await
    .map_err(|_| failure("connector_files_timeout"))?
    .map_err(|_| failure("connector_files_failed"))?;
    decode_result(result.0, &result.1)
}

async fn socket_command(
    path: &Path,
    args: &[String],
    stdin: Option<&str>,
    timeout: u64,
) -> Result<Value, Failure> {
    use tokio::io::AsyncReadExt as _;
    let operation = async {
        let sock = tokio::net::UnixStream::connect(path)
            .await
            .map_err(|_| failure("connector_files_unavailable"))?;
        if sock
            .peer_cred()
            .map_err(|_| failure("connector_files_unavailable"))?
            .uid()
            != 0
        {
            return Err(failure("connector_files_unavailable"));
        }
        let (reader, mut writer) = sock.into_split();
        let body = serde_json::to_vec(&json!({"argv":args,"stdin":stdin}))
            .map_err(|_| failure("connector_files_failed"))?;
        writer
            .write_all(&body)
            .await
            .map_err(|_| failure("connector_files_failed"))?;
        writer
            .shutdown()
            .await
            .map_err(|_| failure("connector_files_failed"))?;
        let mut bytes = Vec::new();
        reader
            .take(MAX_OUTPUT + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| failure("connector_files_failed"))?;
        decode_result(true, &bytes)
    };
    tokio::time::timeout(Duration::from_secs(timeout), operation)
        .await
        .map_err(|_| failure("connector_files_timeout"))?
}
fn decode_result(success: bool, bytes: &[u8]) -> Result<Value, Failure> {
    if bytes.len() as u64 > MAX_OUTPUT {
        return Err(failure("connector_files_output_too_large"));
    }
    let payload: Value =
        serde_json::from_slice(bytes).map_err(|_| failure("connector_files_bad_output"))?;
    if !payload.is_object() {
        return Err(failure("connector_files_bad_output"));
    }
    if success && payload["ok"] != false {
        return Ok(payload);
    }
    // The local connector emits closed error codes and fixed policy messages.
    let code = payload["error"]
        .as_str()
        .filter(|code| {
            !code.is_empty()
                && code.len() <= 80
                && code
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
        })
        .unwrap_or("connector_files_failed");
    Err(("",Some(serde_json::to_string(&json!({"error":code,"detail":payload["detail"].as_str().unwrap_or_default().chars().take(500).collect::<String>()})).unwrap_or_default())))
}

fn file_failure((code, detail): Failure) -> Output {
    match (code, detail) {
        ("", Some(text)) => tools::error_text(text),
        (code, Some(detail)) => tools::error_json(json!({"error":code,"detail":detail})),
        (code, None) => tools::error_code(code),
    }
}

async fn execute(
    cx: &Call,
    p: &Principal,
    operation: Operation,
    input: &Value,
) -> Result<Output, Failure> {
    let thread = string(input, "thread_id");
    let file = &input["file"];
    let url = string(file, "download_url").trim();
    if operation == Operation::SendFile {
        if url.is_empty() {
            return Err(("file_upload_required", Some(UPLOAD_REQUIRED.into())));
        }
        if url.len() > 2048
            || !url
                .get(..8)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
            || url.chars().any(char::is_whitespace)
            || url.len() == 8
        {
            return Err((
                "file_url_invalid",
                Some("download_url must be an https URL.".into()),
            ));
        }
    }
    let access = if operation == Operation::SendFile {
        Access::Message
    } else {
        Access::Observe
    };
    cx.target(p, access, thread).await.map_err(failure)?;
    if !p.grant.files.allows(thread) {
        return Err(failure("bridge_files_not_granted"));
    }
    let id = string(input, "file_id");
    if operation == Operation::GetFile
        && (!mcp_id(id) || !id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric))
    {
        return Err(failure("file_not_found"));
    }
    let key = (p.grant.agent_id.clone(), thread.to_owned());
    if !exclusive()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(key.clone())
    {
        return Err(("connector_files_busy",Some("Another file call for this thread is still running. Wait for it to finish, then retry.".into())));
    }
    let _exclusive = InFlight(key);
    let runtime = crate::mcp_oauth::runtime(&cx.state)
        .ok_or_else(|| failure("connector_files_unavailable"))?;
    let socket = runtime.config.connector_files_socket.as_deref();
    if operation == Operation::SendFile {
        return send_file(cx, p, input, url, move |args, stdin, timeout| async move {
            command(socket, &args, stdin.as_deref(), timeout).await
        })
        .await;
    }
    let actor = format!("assistant:{}", p.grant.grant_id);
    let mut args = vec![
        "list".to_owned(),
        "--thread".into(),
        thread.into(),
        "--actor".into(),
        actor.clone(),
    ];
    let listed = async |args: &[String]| command(socket, args, None, 105).await;
    let mode = if operation == Operation::ListFiles {
        "list"
    } else if input["as_link"] == true {
        "link"
    } else {
        let list = listed(&args).await?;
        let item = list["files"]
            .as_array()
            .and_then(|files| files.iter().find(|f| f["id"] == id))
            .ok_or_else(|| failure("file_not_found"))?;
        if item["inline"] == true {
            "read"
        } else {
            "link"
        }
    };
    args[0] = mode.into();
    if mode != "list" {
        args.extend(["--id".into(), id.into()]);
    }
    if mode == "read" && input["offset"].as_u64().is_some_and(|offset| offset > 0) {
        args.extend(["--offset".into(), input["offset"].to_string()]);
    }
    if mode != "list" && input["confirm_pii"] == true {
        args.push("--confirm-pii".into());
    }
    let result = listed(&args).await?;
    let current = current_target(cx, Access::Observe, thread)
        .await
        .map_err(failure)?;
    if !current.grant.files.allows(thread) {
        return Err(failure("bridge_files_not_granted"));
    }
    if mode == "list" {
        let fields = [
            "id",
            "name",
            "mime",
            "size",
            "sha256",
            "published_at",
            "expires_at",
            "note",
            "pii",
            "inline",
        ];
        let files: Vec<_> = result["files"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|item| pick(item, &fields))
            .collect();
        return Ok(tools::success(json!({"threadId":thread,"files":files})));
    }
    let fields: &[_] = if mode == "read" {
        &[
            "name",
            "mime",
            "text",
            "offset",
            "next_offset",
            "total_chars",
        ]
    } else {
        &["url", "expires_at"]
    };
    let mut projection = pick(&result, fields);
    projection.insert("threadId".into(), thread.into());
    projection.insert("delivery".into(), mode.into());
    Ok(tools::success(projection))
}

async fn send_file<F>(
    cx: &Call,
    p: &Principal,
    input: &Value,
    url: &str,
    run: impl Fn(Vec<String>, Option<String>, u64) -> F,
) -> Result<Output, Failure>
where
    F: std::future::Future<Output = Result<Value, Failure>>,
{
    let thread = string(input, "thread_id");
    let file = &input["file"];
    let request = format!("f.{}", request_id(input));
    let name = safe_name(string(file, "file_name"));
    let name = if name.is_empty() { "file" } else { &name };
    let digest = format!(
        "{:x}",
        Sha256::digest(
            serde_json::to_vec(&(&p.grant.owner_id, thread, &p.grant.agent_id, &request))
                .expect("string tuple serializes")
        )
    );
    let file_id = &digest[..16];
    let actor = format!("assistant:{}", p.grant.grant_id);
    let common = ["--thread", thread, "--actor", &actor, "--stage-id", file_id];
    let finish = |operation: &str| {
        std::iter::once(operation)
            .chain(common)
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let mut ingest = [
        "ingest",
        "--thread",
        thread,
        "--actor",
        &actor,
        "--url-stdin",
        "--name",
        name,
    ]
    .map(str::to_owned)
    .to_vec();
    let mime = string(file, "mime_type").trim();
    if mime.split_once('/').is_some_and(|(a, b)| {
        [a, b].into_iter().all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&b))
        })
    }) {
        ingest.extend(["--mime".into(), mime.into()]);
    }
    ingest.extend(["--stage-id".into(), file_id.into()]);
    let stdin = format!("{url}\n");
    let run = &run;
    let stage = || run(ingest.clone(), Some(stdin.clone()), 135);

    let mut stored = Value::Null;
    let mut description = String::new();
    if !cx
        .state
        .store
        .mcp_has_file_admission(p, thread, &request)
        .await
        .map_err(failure)?
    {
        stored = stage().await?;
        let (heading, path) = file_notice(&stored, file_id, name)?;
        let note = string(input, "note").trim();
        description = if note.is_empty() {
            format!("{heading}\n{path}")
        } else {
            format!("{heading}\n{note}\n{path}")
        };
    }
    let outcome = cx
        .state
        .store
        .mcp_send_file(
            &cx.token,
            &cx.resource,
            SendRequest {
                thread_id: thread,
                request_id: &request,
                text: &description,
                deliver_to_whatsapp: true,
            },
            now_ms(),
            |admitted_text| async move {
                // Ingest returns the existing stage or committed file when present.
                // If GC collected it, the same receipt ID stages a fresh copy.
                let staged = stage().await.map_err(|_| "connector_files_failed")?;
                let (heading, path) = file_notice(&staged, file_id, name)
                    .map_err(|_| "connector_files_internal_error")?;
                if admitted_text.split_once('\n').is_none_or(|(first, rest)| {
                    first != heading || rest.rsplit('\n').next() != Some(path.as_str())
                }) {
                    run(finish("discard-ingest"), None, 10)
                        .await
                        .map_err(|_| "connector_files_failed")?;
                    return Err("ingest_conflict");
                }
                let current = current_target(cx, Access::Message, thread).await?;
                if !current.grant.files.allows(thread) {
                    return Err("bridge_files_not_granted");
                }
                run(finish("commit-ingest"), None, 10)
                    .await
                    .map_err(|_| "connector_files_failed")?;
                Ok(())
            },
        )
        .await;
    Ok(match outcome {
        Ok(receipt) if !receipt.duplicate => {
            let file = pick(
                &stored,
                &["id", "name", "mime", "size", "sha256", "zip_members", "av"],
            );
            tools::success(receipt).with_field("file", Value::Object(file))
        }
        receipt => send_outcome(receipt),
    })
}

fn file_notice(stored: &Value, file_id: &str, name: &str) -> Result<(String, String), Failure> {
    let path = string(stored, "chat_path");
    if stored["id"] != file_id
        || !path.starts_with('/')
        || path.starts_with("/srv/orkestr-vault/")
        || path.chars().any(char::is_control)
    {
        return Err((
            "connector_files_internal_error",
            Some("The file store returned no usable chat-readable path.".into()),
        ));
    }
    let size = stored["size"]
        .as_u64()
        .map(|n| {
            if n < 1024 {
                format!("{n} B")
            } else if n < 1024 * 1024 {
                format!("{:.1} KiB", n as f64 / 1024.0)
            } else {
                format!("{:.1} MiB", n as f64 / (1024.0 * 1024.0))
            }
        })
        .unwrap_or_else(|| "unknown size".into());
    let hash = string(stored, "sha256")
        .chars()
        .take(12)
        .collect::<String>();
    let shown = safe_name(string(stored, "name"));
    let shown = if shown.is_empty() { name } else { &shown };
    Ok((
        format!("Connected assistant sent file {shown} ({size}, sha256 {hash})"),
        format!("File: {path}"),
    ))
}

fn mcp_id(id: &str) -> bool {
    orkestr_v2_store_sqlite::mcp_oauth::valid_bridge_id(id)
}

pub(super) async fn run(cx: &Call, p: &Principal, operation: Operation, input: &Value) -> Output {
    if operation == Operation::SendFile {
        let (cx, p, input) = (cx.clone(), p.clone(), input.clone());
        // A disconnected client must not cancel admission or file cleanup.
        return tokio::spawn(async move { execute(&cx, &p, operation, &input).await })
            .await
            .unwrap_or_else(|_| Err(failure("connector_files_failed")))
            .unwrap_or_else(file_failure);
    }
    execute(cx, p, operation, input)
        .await
        .unwrap_or_else(file_failure)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp_oauth::now_ms;
    use sqlx::{sqlite::SqliteConnectOptions, Connection, SqliteConnection};
    use std::cell::Cell;

    #[tokio::test]
    async fn admitted_file_retries_after_crash_and_stage_gc() {
        let (dir, state, _, token, _) = super::super::super::tests::fixture().await;
        let resource = "http://localhost/mcp";
        let principal = state
            .store
            .mcp_principal(&token, resource, now_ms())
            .await
            .unwrap()
            .unwrap();
        let cx = Call {
            state,
            token,
            resource: resource.into(),
            principal: principal.clone(),
            deadline: tokio::time::Instant::now() + Duration::from_secs(45),
        };
        let url = "https://files.example.test/fixture";
        let input = json!({
            "thread_id":"thread-fixture",
            "request_id":"file-gc-retry",
            "file":{"download_url":url,"file_name":"fixture.txt"},
        });
        let mut db = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(dir.path().join("core.sqlite3"))
                .read_only(true),
        )
        .await
        .unwrap();
        let admitted = async |db: &mut SqliteConnection| {
            sqlx::query_as::<_, (String, bool)>(
                "SELECT m.id, i.message_id IS NOT NULL FROM messages m
                 LEFT JOIN reasoning_inbox i ON i.message_id=m.id
                 WHERE m.text LIKE 'Connected assistant sent file fixture.txt %'",
            )
            .fetch_all(db)
            .await
            .unwrap()
        };

        let (interrupt, interrupted) = tokio::sync::oneshot::channel();
        let interrupt = Cell::new(Some(interrupt));
        let stages = Cell::new(0);
        let publishes = Cell::new(0);
        let staged = dir.path().join("staged");
        let published = dir.path().join("published");
        let (interrupt, stages, publishes, staged, published) =
            (&interrupt, &stages, &publishes, &staged, &published);
        let vault = |args: Vec<String>, stdin: Option<String>, _timeout| async move {
            let id = args.last().unwrap();
            match args[0].as_str() {
                "ingest" => {
                    let path = staged.with_file_name(format!("inbox/{id}/fixture.txt"));
                    if !staged.exists() && !published.exists() {
                        assert_eq!(
                            stdin.as_deref(),
                            Some("https://files.example.test/fixture\n")
                        );
                        stages.set(stages.get() + 1);
                        std::fs::write(staged, id).unwrap();
                    }
                    Ok(json!({
                        "id":id,"name":"fixture.txt","size":12,"sha256":"0".repeat(64),
                        "chat_path":path,
                    }))
                }
                "commit-ingest" => {
                    if let Some(interrupt) = interrupt.take() {
                        interrupt.send(()).unwrap();
                        std::future::pending::<()>().await;
                    }
                    assert_eq!(std::fs::read_to_string(staged).unwrap(), *id);
                    std::fs::rename(staged, published).unwrap();
                    publishes.set(publishes.get() + 1);
                    Ok(json!({"ok":true}))
                }
                operation => panic!("unexpected vault command: {operation}"),
            }
        };

        tokio::select! {
            _ = send_file(&cx, &principal, &input, url, vault) => {
                panic!("upload completed before interruption");
            }
            result = interrupted => result.unwrap(),
        }
        let before = admitted(&mut db).await;
        assert_eq!(before.len(), 1);
        assert!(!before[0].1);
        let staged_id = std::fs::read_to_string(staged).unwrap();
        assert!(!published.exists());
        std::fs::remove_file(staged).unwrap();

        for _ in 0..2 {
            let result = send_file(&cx, &principal, &input, url, vault)
                .await
                .unwrap();
            let result = serde_json::to_value(result).unwrap();
            assert_ne!(result["isError"], true, "{result}");
            let body: Value =
                serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
            assert_eq!(body["messageId"], before[0].0);
            assert_eq!(body["duplicate"], true);
        }
        assert_eq!(std::fs::read_to_string(published).unwrap(), staged_id);
        assert_eq!((stages.get(), publishes.get()), (2, 1));
        assert_eq!(admitted(&mut db).await, [(before[0].0.clone(), true)]);
    }
}
