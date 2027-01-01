//! Pushes to the phone app: a new question waits. Never the question itself,
//! never finished work and never a fault of the server.
//!
//! A signed-in device of the app keeps its address in `<home>/app-push.json`
//! with the time of the newest question it was told of. Questions that arrive
//! together make one push. Without Apple's key nothing is sent.
use super::apple::{network, send, Address, Apple, Connect, Push, Sent};
use crate::{deploy_drain::now_ms, *};
use axum::extract::rejection::JsonRejection;
use orkestr_v2_store_sqlite::Store;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io::{self, Write as _},
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
    sync::OnceLock,
    time::Duration,
};
use tokio::{
    sync::Mutex,
    time::{timeout, Instant},
};

const ADDRESSES: &str = "app-push.json";
const ROUND: Duration = Duration::from_secs(5);
const SEND: Duration = Duration::from_secs(15);
/// After a failed push; doubled up to 32 times.
const AGAIN: Duration = Duration::from_secs(30);
/// A push waits until no question came for this long, but not for ever.
const QUIET_MS: i64 = 15_000;
const LONGEST_MS: i64 = 60_000;
/// One id for all, so that a new push replaces the one before.
const QUESTIONS: &str = "questions";

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
struct Device {
    address: Address,
    /// Questions up to this time (UTC ms) are not pushed.
    told_ms: i64,
}

type Devices = BTreeMap<String, Device>;

/// The devices of the app that want pushes.
#[derive(Default)]
pub(crate) struct AppPush {
    home: OnceLock<PathBuf>,
    /// Held while the file changes.
    file: Mutex<()>,
}

impl AppPush {
    fn load(&self) -> Result<Devices, &'static str> {
        let home = self.home.get().ok_or("off")?;
        match std::fs::read(home.join(ADDRESSES)) {
            Ok(raw) => serde_json::from_slice(&raw).map_err(|_| "addresses_invalid"),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Devices::new()),
            Err(_) => Err("addresses_unreadable"),
        }
    }

    /// Changes the file, if `change` changes anything.
    async fn change(&self, change: impl FnOnce(&mut Devices)) -> Result<(), &'static str> {
        let _file = self.file.lock().await;
        let before = self.load()?;
        let mut devices = before.clone();
        change(&mut devices);
        if devices == before {
            return Ok(());
        }
        let home = self.home.get().ok_or("off")?;
        let raw = serde_json::to_vec(&devices).map_err(|_| "addresses_invalid")?;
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

    async fn keep(&self, device: &str, address: Address, now: i64) -> Result<(), &'static str> {
        self.change(|devices| {
            // One installed app is one device, also after a new sign-in.
            devices.retain(|id, old| id == device || old.address.token != address.token);
            let told_ms = devices.get(device).map_or(now, |old| old.told_ms);
            devices.insert(device.into(), Device { address, told_ms });
        })
        .await
    }
}

/// The device of this request, if the phone app signed in on it.
async fn device(state: &AppState, headers: &HeaderMap) -> Result<String, Error> {
    let owner = browser::owner(state, headers).await?;
    let credential = browser::credential(headers)?;
    let devices = state.store.list_devices(&owner, &credential).await?;
    let mut devices = devices.into_iter();
    let current = devices.find(|d| d.current && d.label.starts_with(browser_devices::APP));
    current.map(|device| device.id).ok_or(Error(
        StatusCode::CONFLICT,
        "app_device_required",
        "Sign in with the app first",
    ))
}

fn unwritable(code: &'static str) -> Error {
    Error(
        StatusCode::SERVICE_UNAVAILABLE,
        code,
        "The push address could not be stored",
    )
}

/// `PUT /api/v2/app/push`: push new questions to this device.
pub(crate) async fn keep(
    State(state): State<AppState>,
    headers: HeaderMap,
    address: Result<Json<Address>, JsonRejection>,
) -> Result<StatusCode, Error> {
    let device = device(&state, &headers).await?;
    let address = address.ok().map(|Json(address)| address);
    let Some(address) = address.filter(Address::valid) else {
        return Err(Error(
            StatusCode::BAD_REQUEST,
            "invalid_push_address",
            "This is no push address",
        ));
    };
    let kept = state.app_push.keep(&device, address, now_ms()).await;
    kept.map_err(unwritable)?;
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /api/v2/app/push`: no pushes to this device any more.
pub(crate) async fn stop(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<StatusCode, Error> {
    let device = device(&state, &headers).await?;
    let stopped = state.app_push.change(|devices| {
        devices.remove(&device);
    });
    stopped.await.map_err(unwritable)?;
    Ok(StatusCode::NO_CONTENT)
}

/// The new questions to tell now, by the times they were asked (oldest first),
/// and the newest of these times.
fn due(asked: &[i64], told_ms: i64, now: i64) -> Option<(usize, i64)> {
    let new = &asked[asked.partition_point(|at| *at <= told_ms)..];
    let (first, last) = (*new.first()?, *new.last()?);
    (now - last >= QUIET_MS || now - first >= LONGEST_MS).then_some((new.len(), last))
}

/// When a device's next push may go, and how many failed in a row.
type Waits = BTreeMap<String, (Instant, u32)>;

/// Without `apple` it only forgets the devices that were signed out.
async fn round(
    push: &AppPush,
    store: &Store,
    apple: Option<&(Apple, Connect)>,
    waits: &mut Waits,
    now: i64,
) -> Result<(), &'static str> {
    for (id, device) in push.load()? {
        let asked = store.device_questions(&id, now).await;
        let Some(asked) = asked.map_err(|_| "questions_unreadable")? else {
            push.change(|devices| {
                devices.remove(&id);
            })
            .await?;
            continue;
        };
        let Some((apple, connect)) = apple else {
            continue;
        };
        let Some((new, last)) = due(&asked, device.told_ms, now) else {
            continue;
        };
        let failed = match waits.get(&id) {
            Some((next, _)) if Instant::now() < *next => continue,
            Some((_, failed)) => *failed,
            None => 0,
        };
        // Other sends took time: does this device still want pushes here?
        if push.load()?.get(&id) != Some(&device) {
            continue;
        }
        let text = match new {
            1 => "A question waits for you.".to_owned(),
            new => format!("{new} questions wait for you."),
        };
        let what = Push {
            text: &text,
            id: QUESTIONS,
        };
        let sent = timeout(
            SEND,
            send(connect, apple, &device.address, &what, now / 1000),
        )
        .await;
        match sent.ok().flatten() {
            Some(Sent::Taken) => {
                waits.remove(&id);
                push.change(|devices| {
                    if let Some(device) = devices.get_mut(&id) {
                        device.told_ms = device.told_ms.max(last);
                    }
                })
                .await?;
            }
            Some(Sent::Gone) => {
                push.change(|devices| devices.retain(|_, old| old.address != device.address))
                    .await?;
            }
            other => {
                eprintln!("app push: not taken ({other:?})");
                let wait = AGAIN * 2_u32.pow(failed.min(5));
                waits.insert(id, (Instant::now() + wait, failed + 1));
            }
        }
    }
    Ok(())
}

impl AppState {
    /// Trusted startup: the rounds. Says whether pushes are sent.
    pub fn start_app_push(&self, home: &Path) -> &'static str {
        let _ = self.app_push.home.set(home.to_owned());
        let (apple, says) = match (Apple::load(home), network()) {
            (Ok(Some(apple)), Ok(connect)) => (Some((apple, connect)), "on"),
            (Ok(Some(_)), Err(_)) => (None, "tls_unavailable"),
            (Ok(None), _) => (None, "no_key"),
            (Err(code), _) => (None, code),
        };
        let (push, store) = (self.app_push.clone(), self.store.clone());
        tokio::spawn(async move {
            let (mut waits, mut last) = (Waits::new(), Ok(()));
            loop {
                tokio::time::sleep(ROUND).await;
                let done = round(&push, &store, apple.as_ref(), &mut waits, now_ms()).await;
                if done != last {
                    eprintln!("app push: {done:?}");
                }
                last = done;
            }
        });
        says
    }
}

#[cfg(test)]
#[path = "app_push_tests.rs"]
mod tests;
