//! Apple's push service: the key file, the connection and one send. What is
//! pushed, and when, is up to the callers.
use crate::push_vapid::b64url;
use axum::body::{to_bytes, Body};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use hyper_util::rt::TokioIo;
use ring::{
    rand::SystemRandom,
    signature::{EcdsaKeyPair, ECDSA_P256_SHA256_FIXED_SIGNING},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{future::Future, io, os::unix::fs::MetadataExt as _, path::Path, pin::Pin, sync::Arc};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::Mutex,
    task::JoinSet,
};

pub(crate) const KEY: &str = "apple-push.json";
/// The bundle ids of the two apps; Apple wants the one that made the address.
const IPHONE: &str = "com.orkestr.hush";
const WATCH: &str = "com.orkestr.hush.watchkitapp";
/// Apple takes a sign-in for an hour and wants the same one for 20 minutes.
const SIGNED: i64 = 40 * 60;

/// Where a device gets its pushes.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Address {
    pub(crate) token: String,
    /// The address of an app installed from Xcode, not from Apple.
    #[serde(default)]
    sandbox: bool,
    /// The address of the Watch app, not of the iPhone app.
    #[serde(default)]
    watch: bool,
}

impl Address {
    /// A hexadecimal device token of a plausible length.
    pub(crate) fn valid(&self) -> bool {
        (64..=200).contains(&self.token.len()) && self.token.bytes().all(|b| b.is_ascii_hexdigit())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyFile {
    key_id: String,
    team_id: String,
    /// The text of Apple's `.p8` file; its line breaks do not matter.
    key: String,
}

pub(crate) struct Apple {
    file: KeyFile,
    pair: EcdsaKeyPair,
    /// The current sign-in and its time.
    signed: Mutex<(i64, String)>,
}

impl Apple {
    pub(crate) fn load(home: &Path) -> Result<Option<Self>, &'static str> {
        let path = home.join(KEY);
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err("key_unreadable"),
        };
        if !meta.is_file() || meta.mode() & 0o077 != 0 {
            return Err("key_not_private");
        }
        let raw = std::fs::read(&path).map_err(|_| "key_unreadable")?;
        let file: KeyFile = serde_json::from_slice(&raw).map_err(|_| "key_invalid")?;
        // The label, the key, the label again, with dashes around the labels.
        let text = file.key.split("-----").nth(2).unwrap_or_default();
        let text: String = text.split_whitespace().collect();
        let der = STANDARD.decode(text).map_err(|_| "key_invalid")?;
        let rng = SystemRandom::new();
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &der, &rng)
            .map_err(|_| "key_invalid")?;
        let plain = |text: &str| {
            !text.is_empty()
                && text
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-.".contains(&b))
        };
        if !plain(&file.key_id) || !plain(&file.team_id) {
            return Err("key_invalid");
        }
        Ok(Some(Self {
            file,
            pair,
            signed: Mutex::default(),
        }))
    }

    async fn sign_in(&self, now: i64) -> Option<String> {
        let mut signed = self.signed.lock().await;
        if signed.1.is_empty() || now - signed.0 > SIGNED {
            let head = json!({"alg":"ES256","kid":self.file.key_id}).to_string();
            let claims = json!({"iss":self.file.team_id,"iat":now}).to_string();
            let text = format!("{}.{}", b64url(head.as_bytes()), b64url(claims.as_bytes()));
            let signature = self.pair.sign(&SystemRandom::new(), text.as_bytes()).ok()?;
            *signed = (now, format!("bearer {text}.{}", b64url(signature.as_ref())));
        }
        Some(signed.1.clone())
    }
}

pub(crate) trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}
pub(crate) type Connected = Pin<Box<dyn Future<Output = io::Result<Box<dyn Stream>>> + Send>>;
pub(crate) type Connect = Arc<dyn Fn(&'static str) -> Connected + Send + Sync>;

/// TLS to one of Apple's two hosts, for HTTP/2 only.
pub(crate) fn network() -> Result<Connect, &'static str> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| "tls_unavailable")?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec()];
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    Ok(Arc::new(move |host| {
        let connector = connector.clone();
        Box::pin(async move {
            let name = rustls::pki_types::ServerName::try_from(host).map_err(io::Error::other)?;
            let tcp = tokio::net::TcpStream::connect((host, 443)).await?;
            Ok(Box::new(connector.connect(name, tcp).await?) as Box<dyn Stream>)
        })
    }))
}

/// The tasks of one connection. They end with the send, also when it ran out
/// of time.
#[derive(Clone, Default)]
struct Tasks(Arc<std::sync::Mutex<JoinSet<()>>>);

impl<F: Future<Output = ()> + Send + 'static> hyper::rt::Executor<F> for Tasks {
    fn execute(&self, task: F) {
        self.0.lock().unwrap().spawn(task);
    }
}

struct Ended(Tasks);

impl Drop for Ended {
    fn drop(&mut self) {
        self.0 .0.lock().unwrap().abort_all();
    }
}

/// What the device shows, and the id by which the app knows what it is about.
pub(crate) struct Push<'a> {
    pub(crate) text: &'a str,
    pub(crate) id: &'a str,
}

#[derive(Debug, PartialEq)]
pub(crate) enum Sent {
    Taken,
    /// Apple knows no such device any more.
    Gone,
    Failed(u16),
}

pub(crate) async fn send(
    connect: &Connect,
    apple: &Apple,
    address: &Address,
    push: &Push<'_>,
    now: i64,
) -> Option<Sent> {
    let host = if address.sandbox {
        "api.sandbox.push.apple.com"
    } else {
        "api.push.apple.com"
    };
    let body = json!({
        "aps":{"alert":{"title":"Orkestr","body":push.text},"sound":"default"},
        "id":push.id,
    });
    let request = axum::http::Request::post(format!("https://{host}/3/device/{}", address.token))
        .header("authorization", apple.sign_in(now).await?)
        .header("apns-topic", if address.watch { WATCH } else { IPHONE })
        .header("apns-push-type", "alert")
        .header("apns-priority", "10")
        .header("apns-expiration", now + 3600)
        // A second push with the same id replaces the first.
        .header("apns-collapse-id", push.id)
        .body(Body::from(body.to_string()))
        .ok()?;
    let stream = connect(host).await.ok()?;
    let tasks = Tasks::default();
    let _ended = Ended(tasks.clone());
    let (mut client, connection) =
        hyper::client::conn::http2::handshake(tasks.clone(), TokioIo::new(stream))
            .await
            .ok()?;
    hyper::rt::Executor::execute(&tasks, async move {
        let _ = connection.await;
    });
    let response = client.send_request(request).await.ok()?;
    let status = response.status().as_u16();
    let body = to_bytes(Body::new(response.into_body()), 4096).await;
    let body: Value = serde_json::from_slice(&body.unwrap_or_default()).unwrap_or_default();
    Some(match (status, body["reason"].as_str()) {
        (200, _) => Sent::Taken,
        (410, _) | (400, Some("BadDeviceToken")) => Sent::Gone,
        _ => Sent::Failed(status),
    })
}

#[cfg(test)]
#[path = "apple_fixture.rs"]
pub(crate) mod fixture;
