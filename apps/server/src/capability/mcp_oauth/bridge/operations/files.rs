use super::{current_target, string, Call};
use crate::mcp_oauth::bridge::tools::{self, Operation, Output};
use orkestr_v2_store_sqlite::mcp_oauth::{Access, Principal};
use serde_json::{json, Map, Value};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::{collections::HashSet, time::Duration};
use tokio::io::AsyncWriteExt as _;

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

async fn command(config: Option<&Path>, args: &[String], timeout: u64) -> Result<Value, Failure> {
    if let Some(path) = config {
        return socket_command(path, args, timeout).await;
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
        .stdin(std::process::Stdio::null())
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
    let result = tokio::time::timeout(Duration::from_secs(timeout), async {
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

async fn socket_command(path: &Path, args: &[String], timeout: u64) -> Result<Value, Failure> {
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
        let body = serde_json::to_vec(&json!({"argv":args,"stdin":null}))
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
    cx.target(p, Access::Observe, thread)
        .await
        .map_err(failure)?;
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
    let actor = format!("assistant:{}", p.grant.grant_id);
    let mut args = vec![
        "list".to_owned(),
        "--thread".into(),
        thread.into(),
        "--actor".into(),
        actor.clone(),
    ];
    let listed = async |args: &[String]| command(socket, args, 105).await;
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

fn mcp_id(id: &str) -> bool {
    orkestr_v2_store_sqlite::mcp_oauth::valid_bridge_id(id)
}

pub(super) async fn run(cx: &Call, p: &Principal, operation: Operation, input: &Value) -> Output {
    execute(cx, p, operation, input)
        .await
        .unwrap_or_else(file_failure)
}
