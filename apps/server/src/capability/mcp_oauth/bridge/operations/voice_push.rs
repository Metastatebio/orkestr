//! Pushes to the voice app: "Orkestr has an answer", never the answer itself.
//!
//! One round every few seconds keeps what chats answered to notes, then sends
//! one push for each answer the device has not heard. Addresses live in
//! `<home>/voice-push.json`; Apple's key in `<home>/apple-push.json`. Without
//! the key there are no rounds, and a round without an address does nothing.
use super::super::super::now_ms;
pub(super) use crate::push::apple::Address;
use crate::{
    push::apple::{network, send, Apple, Connect, Push as What, Sent},
    AppState,
};
use orkestr_v2_store_sqlite::Store;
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

const ADDRESSES: &str = "voice-push.json";
const ROUND: Duration = Duration::from_secs(3);
const SEND: Duration = Duration::from_secs(15);
/// After a failed push; doubled up to 32 times.
const AGAIN: Duration = Duration::from_secs(30);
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
        if !address.valid() {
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
        let what = What {
            text: "Orkestr has an answer.",
            id: &answer,
        };
        let sent = timeout(SEND, send(connect, apple, &address, &what, now / 1000)).await;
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
