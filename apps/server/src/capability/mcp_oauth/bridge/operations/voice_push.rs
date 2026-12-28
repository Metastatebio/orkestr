//! Pushes to the voice app: "Orkestr has an answer", never the answer itself.
//!
//! One round every few seconds keeps what chats answered to notes, then sends
//! one push for each answer the device has not heard. Addresses live in
//! `<home>/voice-push.json`; Apple's key in `<home>/apple-push.json`. Without
//! the key there are no rounds, and a round without an address does nothing.
use super::super::super::now_ms;
use crate::{push_vapid::b64url, AppState};
use axum::body::{to_bytes, Body};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use hyper_util::rt::TokioIo;
use orkestr_v2_store_sqlite::Store;
use ring::{
    rand::SystemRandom,
    signature::{EcdsaKeyPair, ECDSA_P256_SHA256_FIXED_SIGNING},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    future::Future,
    io::{self, Write as _},
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::Mutex,
    task::JoinSet,
    time::{timeout, Instant},
};

const ADDRESSES: &str = "voice-push.json";
const KEY: &str = "apple-push.json";
/// The bundle ids of the two apps; Apple wants the one that made the address.
const IPHONE: &str = "com.orkestr.hush";
const WATCH: &str = "com.orkestr.hush.watchkitapp";
const ROUND: Duration = Duration::from_secs(3);
const SEND: Duration = Duration::from_secs(15);
/// After a failed push; doubled up to 32 times.
const AGAIN: Duration = Duration::from_secs(30);
/// Apple takes a sign-in for an hour and wants the same one for 20 minutes.
const SIGNED: i64 = 40 * 60;

/// Where a device gets its pushes.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Address {
    token: String,
    /// The address of an app installed from Xcode, not from Apple.
    #[serde(default)]
    sandbox: bool,
    /// The address of the Watch app, not of the iPhone app.
    #[serde(default)]
    watch: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyFile {
    key_id: String,
    team_id: String,
    /// The text of Apple's `.p8` file; its line breaks do not matter.
    key: String,
}

struct Apple {
    file: KeyFile,
    pair: EcdsaKeyPair,
    /// The current sign-in and its time.
    signed: Mutex<(i64, String)>,
}

impl Apple {
    fn load(home: &Path) -> Result<Option<Self>, &'static str> {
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

pub(super) trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}
type Connected = Pin<Box<dyn Future<Output = io::Result<Box<dyn Stream>>> + Send>>;
type Connect = Arc<dyn Fn(&'static str) -> Connected + Send + Sync>;

/// TLS to one of Apple's two hosts, for HTTP/2 only.
fn network() -> Result<Connect, &'static str> {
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

#[derive(Debug, PartialEq)]
enum Sent {
    Taken,
    /// Apple knows no such device any more.
    Gone,
    Failed(u16),
}

async fn send(
    connect: &Connect,
    apple: &Apple,
    address: &Address,
    answer: &str,
    now: i64,
) -> Option<Sent> {
    let host = if address.sandbox {
        "api.sandbox.push.apple.com"
    } else {
        "api.push.apple.com"
    };
    let body = json!({
        "aps":{"alert":{"title":"Orkestr","body":"Orkestr has an answer."},"sound":"default"},
        "id":answer,
    });
    let request = axum::http::Request::post(format!("https://{host}/3/device/{}", address.token))
        .header("authorization", apple.sign_in(now).await?)
        .header("apns-topic", if address.watch { WATCH } else { IPHONE })
        .header("apns-push-type", "alert")
        .header("apns-priority", "10")
        .header("apns-expiration", now + 3600)
        // A second push for the same answer replaces the first.
        .header("apns-collapse-id", answer)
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

/// The push addresses and what sends to them.
#[derive(Default)]
pub(crate) struct Push {
    home: OnceLock<PathBuf>,
    /// Held while the address file changes.
    file: Mutex<()>,
}

impl Push {
    fn load(&self) -> Result<BTreeMap<String, Address>, &'static str> {
        let home = self.home.get().ok_or("off")?;
        match std::fs::read(home.join(ADDRESSES)) {
            Ok(raw) => serde_json::from_slice(&raw).map_err(|_| "addresses_invalid"),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(_) => Err("addresses_unreadable"),
        }
    }

    fn save(&self, addresses: &BTreeMap<String, Address>) -> Result<(), &'static str> {
        let home = self.home.get().ok_or("off")?;
        let raw = serde_json::to_vec(addresses).map_err(|_| "addresses_invalid")?;
        let new = home.join(format!(".{ADDRESSES}.new"));
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&new)
            .and_then(|mut file| file.write_all(&raw).and_then(|()| file.sync_all()))
            .and_then(|()| std::fs::rename(&new, home.join(ADDRESSES)))
            .map_err(|_| "addresses_unwritable")
    }

    /// Keeps the address of one device.
    pub(super) async fn keep(&self, grant: &str, address: Address) -> Result<(), &'static str> {
        let hex = address.token.bytes().all(|b| b.is_ascii_hexdigit());
        if !hex || !(64..=200).contains(&address.token.len()) {
            return Err("invalid");
        }
        let _file = self.file.lock().await;
        let mut addresses = self.load()?;
        if addresses.get(grant) != Some(&address) {
            // One installed app is one device, also after a new sign-in.
            addresses.retain(|_, old| old.token != address.token);
            addresses.insert(grant.into(), address);
            self.save(&addresses)?;
        }
        Ok(())
    }

    /// Forgets the addresses that `gone` names.
    async fn forget(&self, gone: impl Fn(&str, &Address) -> bool) -> Result<(), &'static str> {
        let _file = self.file.lock().await;
        let mut addresses = self.load()?;
        let before = addresses.len();
        addresses.retain(|grant, address| !gone(grant, address));
        if addresses.len() == before {
            return Ok(());
        }
        self.save(&addresses)
    }
}

/// What the rounds remember: when a device's next push may go, and how many
/// failed in a row. After a restart they start anew.
type Waits = BTreeMap<String, (Instant, u32)>;

async fn round(
    push: &Push,
    store: &Store,
    apple: &Apple,
    connect: &Connect,
    waits: &mut Waits,
    now: i64,
) -> Result<(), &'static str> {
    let grants: Vec<String> = push.load()?.into_keys().collect();
    if grants.is_empty() {
        return Ok(());
    }
    store.mcp_voice_replies(&grants, now).await?;
    let mut unheard = Vec::new();
    for grant in grants {
        match store.mcp_voice_unheard(&grant, now).await? {
            Some(answers) => unheard.extend(answers.into_iter().map(|id| (grant.clone(), id))),
            None => push.forget(|one, _| one == grant).await?,
        }
    }
    for (grant, answer) in unheard {
        let failed = match waits.get(&grant) {
            Some((next, _)) if Instant::now() < *next => continue,
            Some((_, failed)) => *failed,
            None => 0,
        };
        // Other sends took time: is it still unheard, its key live and its
        // address the current one?
        let current = store.mcp_voice_unheard(&grant, now).await?;
        if !current.is_some_and(|answers| answers.contains(&answer)) {
            continue;
        }
        let Some(address) = push.load()?.remove(&grant) else {
            continue;
        };
        let sent = timeout(SEND, send(connect, apple, &address, &answer, now / 1000)).await;
        match sent.ok().flatten() {
            Some(Sent::Taken) => {
                waits.remove(&grant);
                store.mcp_voice_heard(&answer, now).await?;
            }
            Some(Sent::Gone) => push.forget(|_, old| *old == address).await?,
            other => {
                let status = matches!(other, Some(Sent::Failed(_))).then_some(other);
                eprintln!("voice push: not taken ({status:?})");
                let wait = AGAIN * 2_u32.pow(failed.min(5));
                waits.insert(grant, (Instant::now() + wait, failed + 1));
            }
        }
    }
    Ok(())
}

impl AppState {
    /// Trusted startup: the rounds, if voice keys can exist. Says whether
    /// pushes are sent.
    pub fn start_voice_push(&self, home: &Path) -> &'static str {
        if super::super::super::runtime(self).is_none() {
            return "off";
        }
        let _ = self.voice_push.home.set(home.to_owned());
        let apple = match Apple::load(home) {
            Ok(Some(apple)) => apple,
            Ok(None) => return "no_key",
            Err(code) => return code,
        };
        let Ok(connect) = network() else {
            return "tls_unavailable";
        };
        let (push, store) = (self.voice_push.clone(), self.store.clone());
        tokio::spawn(async move {
            let (mut waits, mut last) = (Waits::new(), Ok(()));
            loop {
                tokio::time::sleep(ROUND).await;
                let done = round(&push, &store, &apple, &connect, &mut waits, now_ms());
                let done = done.await;
                if done != last {
                    eprintln!("voice push: {done:?}");
                }
                last = done;
            }
        });
        "on"
    }
}

#[cfg(test)]
#[path = "voice_push_tests.rs"]
mod tests;
