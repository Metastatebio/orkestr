//! Minimal client for the older runtime on IPv4 loopback, for the thread, message and worker
//! routes that still read it. Desks never use it. Once that runtime is off, its saved thread
//! registry answers instead: names, icons and old links stay, and nothing is connected.

// The operator credential comes from a private file and is never logged.
use serde_json::Value;
use std::{net::SocketAddrV4, path::Path, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// V1 admits input before it answers; a busy V1 can take a few seconds.
const WRITE_TIMEOUT: Duration = Duration::from_secs(12);
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BrokerError {
    /// What was asked for is not there or not allowed.
    Denied,
    /// Transport failure, timeout or unexpected response.
    Unavailable,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    v1_url: String,
    bearer_token: String,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedFile {
    saved_registry: Value,
}

const REGISTRY_PATH: &str = "/api/threads/summary";
/// Next to the configured file, so that no release setting changes and an older Core still
/// finds its own configuration.
const SAVED_FILE: &str = "v1-registry.json";

pub(crate) struct Broker {
    source: Source,
}

enum Source {
    Live {
        address: SocketAddrV4,
        host: String,
        token: String,
    },
    /// The last thread registry of the retired runtime. Any other request is unavailable.
    Saved(Value),
}

fn private_file(path: &Path) -> Result<Vec<u8>, &'static str> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path).map_err(|_| "private file unreadable")?;
    if !meta.file_type().is_file() || meta.mode() & 0o077 != 0 || meta.uid() != current_uid() {
        return Err("must be a private regular file");
    }
    std::fs::read(path).map_err(|_| "private file unreadable")
}

impl Broker {
    /// `{"v1_url":"http://127.0.0.1:PORT","bearer_token":"..."}` in a private
    /// (0600, service-user-owned) regular file. [`SAVED_FILE`] in the same folder,
    /// `{"saved_registry":{"threads":[...]}}`, replaces it: once it exists, nothing asks the
    /// older runtime, not even when it is unusable. It never keeps Core from starting.
    pub(crate) fn load(path: &Path) -> Result<Self, &'static str> {
        let saved = path.with_file_name(SAVED_FILE);
        match saved.symlink_metadata() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("ALERT orkestr-v2-server v1_registry_missing");
            }
            _ => {
                return Ok(Self::load_saved(&saved).unwrap_or_else(|reason| {
                    eprintln!("ALERT orkestr-v2-server v1_registry_unusable reason={reason:?}");
                    Self {
                        source: Source::Saved(serde_json::json!({"threads": []})),
                    }
                }));
            }
        }
        let config: FileConfig = serde_json::from_slice(&private_file(path)?)
            .map_err(|_| "desktop broker config invalid")?;
        Self::new(&config.v1_url, config.bearer_token)
    }

    fn load_saved(path: &Path) -> Result<Self, &'static str> {
        let SavedFile { saved_registry } = serde_json::from_slice(&private_file(path)?)
            .map_err(|_| "saved V1 thread list invalid")?;
        if !saved_registry.get("threads").is_some_and(Value::is_array) {
            return Err("saved V1 thread list invalid");
        }
        Ok(Self {
            source: Source::Saved(saved_registry),
        })
    }

    pub(crate) fn new(url: &str, token: String) -> Result<Self, &'static str> {
        let rest = url
            .strip_prefix("http://")
            .ok_or("desktop broker must be http on IPv4 loopback")?;
        let address: SocketAddrV4 = rest
            .trim_end_matches('/')
            .parse()
            .map_err(|_| "desktop broker must be http on IPv4 loopback")?;
        if !address.ip().is_loopback() || address.port() == 0 {
            return Err("desktop broker must be http on IPv4 loopback");
        }
        if token.len() < 16 || token.len() > 512 || !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("desktop broker token invalid");
        }
        Ok(Self {
            source: Source::Live {
                host: address.to_string(),
                address,
                token,
            },
        })
    }

    /// Read-only V1 GET for the sidebar (thread registry, recent messages).
    /// Larger responses than the lease routes; same loopback credential.
    pub(crate) async fn read(&self, path: &str, cap: usize) -> Result<(u16, Value), BrokerError> {
        tokio::time::timeout(READ_TIMEOUT, self.exchange("GET", path, None, cap))
            .await
            .map_err(|_| BrokerError::Unavailable)?
    }

    /// Owner write forwarded to V1 (thread input). The caller supplies the
    /// idempotency key in the body, so a timeout is retried, never guessed.
    pub(crate) async fn write(
        &self,
        method: &str,
        path: &str,
        body: Value,
        cap: usize,
    ) -> Result<(u16, Value), BrokerError> {
        self.write_within(WRITE_TIMEOUT, method, path, body, cap)
            .await
    }

    /// [`Self::write`] with an explicit deadline, for V1 operations that wait
    /// on WhatsApp (group creation takes well over the default).
    pub(crate) async fn write_within(
        &self,
        deadline: Duration,
        method: &str,
        path: &str,
        body: Value,
        cap: usize,
    ) -> Result<(u16, Value), BrokerError> {
        tokio::time::timeout(deadline, self.exchange(method, path, Some(body), cap))
            .await
            .map_err(|_| BrokerError::Unavailable)?
    }

    /// Raw-body write forwarded to V1 (an `application/age` ciphertext for
    /// the encrypted inbound upload), with an explicit deadline.
    pub(crate) async fn write_bytes_within(
        &self,
        deadline: Duration,
        method: &str,
        path: &str,
        content_type: &str,
        bytes: Vec<u8>,
        cap: usize,
    ) -> Result<(u16, Value), BrokerError> {
        let started = std::time::Instant::now();
        let result = tokio::time::timeout(
            deadline,
            self.exchange_once(method, path, Some((content_type, bytes)), cap),
        )
        .await
        .map_err(|_| BrokerError::Unavailable)
        .and_then(|r| r);
        let status = result.as_ref().map_or(0, |(status, _)| *status);
        crate::observability::upstream("v1", route_template(method, path), status, started);
        result
    }

    async fn exchange(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        cap: usize,
    ) -> Result<(u16, Value), BrokerError> {
        let started = std::time::Instant::now();
        let body = body.map(|b| ("application/json", b.to_string().into_bytes()));
        let result = self.exchange_once(method, path, body, cap).await;
        let status = result.as_ref().map_or(0, |(status, _)| *status);
        crate::observability::upstream("v1", route_template(method, path), status, started);
        result
    }

    async fn exchange_once(
        &self,
        method: &str,
        path: &str,
        body: Option<(&str, Vec<u8>)>,
        cap: usize,
    ) -> Result<(u16, Value), BrokerError> {
        let (address, host, token) = match &self.source {
            Source::Live {
                address,
                host,
                token,
            } => (address, host, token),
            Source::Saved(registry) => {
                return if method == "GET" && path.split('?').next() == Some(REGISTRY_PATH) {
                    Ok((200, registry.clone()))
                } else {
                    Err(BrokerError::Unavailable)
                };
            }
        };
        let (content_type, payload) = body.unwrap_or_default();
        let mut request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nAccept: application/json\r\nConnection: close\r\nContent-Length: {}\r\n",
            host, token, payload.len()
        );
        // Correlates V1's logs with this request; ids are plain [A-Za-z0-9._-].
        if let Some(id) = crate::observability::request_id() {
            request.push_str(&format!("X-Request-Id: {id}\r\n"));
        }
        if !payload.is_empty() {
            request.push_str(&format!("Content-Type: {content_type}\r\n"));
        }
        request.push_str("\r\n");
        let mut socket = tokio::net::TcpStream::connect(address)
            .await
            .map_err(|_| BrokerError::Unavailable)?;
        socket
            .write_all(request.as_bytes())
            .await
            .map_err(|_| BrokerError::Unavailable)?;
        socket
            .write_all(&payload)
            .await
            .map_err(|_| BrokerError::Unavailable)?;
        let mut raw = Vec::new();
        socket
            .take(cap as u64 + 1)
            .read_to_end(&mut raw)
            .await
            .map_err(|_| BrokerError::Unavailable)?;
        if raw.len() > cap {
            return Err(BrokerError::Unavailable);
        }
        // The thread registry is megabytes of JSON: parse it off the async workers.
        if raw.len() > PARSE_INLINE_MAX {
            return tokio::task::spawn_blocking(move || parse_response(&raw))
                .await
                .ok()
                .flatten()
                .ok_or(BrokerError::Unavailable);
        }
        parse_response(&raw).ok_or(BrokerError::Unavailable)
    }
}

const PARSE_INLINE_MAX: usize = 256 * 1024;

/// `METHOD /path/{id}/…` without query or identifiers, for logs and metrics.
pub(crate) fn route_template(method: &str, path: &str) -> String {
    let path = path.split('?').next().unwrap_or("");
    let mut previous = "";
    let segments: Vec<&str> = path
        .split('/')
        .map(|segment| {
            let keep = !matches!(previous, "threads" | "desktops" | "sessions" | "browsers")
                || segment == "summary";
            previous = segment;
            if keep {
                segment
            } else {
                "{id}"
            }
        })
        .collect();
    format!("{method} {}", segments.join("/"))
}

fn current_uid() -> u32 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self")
        .map(|m| m.uid())
        .unwrap_or(u32::MAX)
}

/// HTTP/1.1 response with Content-Length, chunked or close-delimited body.
pub(crate) fn parse_response(raw: &[u8]) -> Option<(u16, Value)> {
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&raw[..split]).ok()?;
    let mut body = raw[split + 4..].to_vec();
    let mut lines = head.split("\r\n");
    let status: u16 = lines.next()?.split(' ').nth(1)?.parse().ok()?;
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    let header = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    };
    if header("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
        let mut out = Vec::new();
        let mut rest = body.as_slice();
        loop {
            let end = rest.windows(2).position(|w| w == b"\r\n")?;
            let size = usize::from_str_radix(
                std::str::from_utf8(&rest[..end])
                    .ok()?
                    .split(';')
                    .next()?
                    .trim(),
                16,
            )
            .ok()?;
            rest = &rest[end + 2..];
            if size == 0 {
                break;
            }
            out.extend_from_slice(rest.get(..size)?);
            rest = rest.get(size + 2..)?;
        }
        body = out;
    } else if let Some(length) = header("content-length") {
        body.truncate(length.parse().ok()?);
    }
    let value = if body.iter().all(u8::is_ascii_whitespace) {
        Value::Null
    } else {
        serde_json::from_slice(&body).ok()?
    };
    Some((status, value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broker_url_must_be_ipv4_loopback_http() {
        let token = || "a".repeat(24);
        for url in [
            "https://127.0.0.1:18912",
            "http://10.0.0.1:18912",
            "http://localhost:18912",
            "http://127.0.0.1",
            "http://127.0.0.1:0",
        ] {
            assert!(Broker::new(url, token()).is_err(), "{url}");
        }
        assert!(Broker::new("http://127.0.0.1:18912/", token()).is_ok());
        assert!(Broker::new("http://127.0.0.1:18912", "short".into()).is_err());
        let chunked =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n7\r\n{\"a\":1}\r\n0\r\n\r\n";
        assert_eq!(
            parse_response(chunked),
            Some((200, serde_json::json!({"a":1})))
        );
    }
}
