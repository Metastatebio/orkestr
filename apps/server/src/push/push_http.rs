//! Web Push subscriptions over HTTP (app lane A3b). A remembered browser
//! device subscribes to payload-free pushes. Cookie sessions only:
//! the shared guard enforces the exact Origin, Host and CSRF token on PUT and
//! DELETE. Responses never carry the endpoint or its keys, and nothing here
//! logs them. Off by default until the sender (A3e) is qualified:
//! `ORKESTR_PUSH=on` opts in; otherwise every route answers `push_disabled`
//! and health does not list `push_v1`.
use crate::push_activity::{announced, Subject, MAX_AGE_MS};
use crate::push_notify::{now_ms, replace_file};
use crate::push_vapid::{b64url_decode, Vapid};
use crate::*;
use axum::extract::rejection::JsonRejection;
use axum::extract::Path as RoutePath;
use orkestr_v2_store_sqlite::{push_subscriptions::PushSubscription, Store};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Mutex,
};

/// `off` (the default until the sender is qualified) or `on`.
pub const PUSH_ENV: &str = "ORKESTR_PUSH";
/// Operator override of the allowed push service hosts: a comma-separated
/// list of exact host names and `*.<domain>` suffix rules.
pub const PUSH_HOSTS_ENV: &str = "ORKESTR_PUSH_HOSTS";
/// The browsers' own push services (Safari, Chrome, Firefox, Edge).
pub const DEFAULT_HOSTS: &str =
    "*.push.apple.com,fcm.googleapis.com,updates.push.services.mozilla.com,*.notify.windows.com";

#[derive(Debug, PartialEq, Eq)]
enum HostRule {
    Exact(String),
    /// Stored with its leading dot: `.push.apple.com`.
    Suffix(String),
}

/// Push for this installation: where its key lives and which push services
/// it will talk to. The key is created on first use, not at startup.
pub struct Push {
    home: PathBuf,
    hosts: Vec<HostRule>,
    vapid: Mutex<Option<Arc<Vapid>>>,
    /// The VAPID `sub` claim: how a push service can reach the sender.
    contact: String,
    /// One change of the muted chats at a time.
    mute: Mutex<()>,
}

/// The chats that never notify, under the server home.
pub const MUTES_FILE: &str = "push-mutes.json";

/// Optional `mailto:` or `https://` contact for push services (the VAPID
/// `sub` claim).
pub const PUSH_CONTACT_ENV: &str = "ORKESTR_PUSH_CONTACT";
/// Used when no contact is configured; a reserved name that reaches no one.
pub const DEFAULT_CONTACT: &str = "mailto:owner@orkestr.invalid";

impl Push {
    /// Trusted startup: `None` when `ORKESTR_PUSH=off`.
    pub fn from_env(home: &Path) -> Result<Option<Self>, &'static str> {
        Self::configure(
            home,
            std::env::var(PUSH_ENV).ok().as_deref(),
            std::env::var(PUSH_HOSTS_ENV).ok().as_deref(),
        )?
        .map(|push| push.with_contact(std::env::var(PUSH_CONTACT_ENV).ok().as_deref()))
        .transpose()
    }

    /// Set the VAPID contact: `mailto:<address>` or `https://<host>[/...]`,
    /// printable ASCII, at most 200 characters.
    pub fn with_contact(mut self, contact: Option<&str>) -> Result<Self, &'static str> {
        if let Some(contact) = contact {
            let shaped =
                (contact.starts_with("mailto:") && contact.len() > 7 && contact.contains('@'))
                    || contact
                        .strip_prefix("https://")
                        .is_some_and(|rest| dns_name(rest.split(['/', ':']).next().unwrap_or("")));
            if contact.len() > 200 || !contact.bytes().all(|b| b.is_ascii_graphic()) || !shaped {
                return Err("ORKESTR_PUSH_CONTACT must be mailto:<address> or https://<host>");
            }
            self.contact = contact.to_owned();
        }
        Ok(self)
    }

    pub(crate) fn contact(&self) -> &str {
        &self.contact
    }

    pub fn configure(
        home: &Path,
        switch: Option<&str>,
        hosts: Option<&str>,
    ) -> Result<Option<Self>, &'static str> {
        let enabled = match switch {
            None | Some("off") => false,
            Some("on") => true,
            Some(_) => return Err("ORKESTR_PUSH must be on or off"),
        };
        // Checked even when off, so a wrong list is found before it matters.
        let hosts = parse_hosts(hosts.unwrap_or(DEFAULT_HOSTS))
            .ok_or("ORKESTR_PUSH_HOSTS must list host names or *.<domain> rules")?;
        if !enabled {
            return Ok(None);
        }
        Ok(Some(Self {
            home: home.to_owned(),
            hosts,
            vapid: Mutex::new(None),
            contact: DEFAULT_CONTACT.to_owned(),
            mute: Mutex::new(()),
        }))
    }

    pub(crate) fn home(&self) -> &Path {
        &self.home
    }

    /// The chats whose answers never notify. An unreadable file is an error,
    /// never "nothing is muted".
    pub(crate) fn muted(&self) -> Result<HashSet<ConversationId>, &'static str> {
        match std::fs::read(self.home.join(MUTES_FILE)) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| "push: muted chats invalid"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(HashSet::new()),
            Err(_) => Err("push: muted chats cannot be read"),
        }
    }

    pub(crate) fn set_muted(
        &self,
        conversation: &ConversationId,
        muted: bool,
    ) -> Result<(), &'static str> {
        let _one = self
            .mute
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut chats = self.muted()?;
        let changed = if muted {
            chats.insert(conversation.clone())
        } else {
            chats.remove(conversation)
        };
        if !changed {
            return Ok(());
        }
        serde_json::to_vec(&chats)
            .ok()
            .and_then(|bytes| replace_file(&self.home, MUTES_FILE, &bytes).ok())
            .ok_or("push: muted chats cannot be saved")
    }

    fn vapid(&self) -> Result<Arc<Vapid>, Error> {
        self.vapid_key().map_err(|reason| {
            // A fixed reason (never key material) for the operator.
            eprintln!("push: {reason}");
            Error(
                StatusCode::SERVICE_UNAVAILABLE,
                "push_unavailable",
                "Notifications are not available",
            )
        })
    }

    /// The installation's key, loaded or created once.
    pub(crate) fn vapid_key(&self) -> Result<Arc<Vapid>, &'static str> {
        let mut slot = self
            .vapid
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(vapid) = slot.as_ref() {
            return Ok(vapid.clone());
        }
        let vapid = Vapid::load_or_create(&self.home).map(Arc::new)?;
        *slot = Some(vapid.clone());
        Ok(vapid)
    }

    /// Whether the current host policy allows this push service host.
    pub(crate) fn allows(&self, host: &str) -> bool {
        self.hosts.iter().any(|rule| match rule {
            HostRule::Exact(name) => host == name,
            HostRule::Suffix(suffix) => {
                host.len() > suffix.len() && host.ends_with(suffix.as_str())
            }
        })
    }
}

/// A lower-case DNS name with at least two labels whose top-level label
/// starts with a letter (so never an IP address literal).
fn dns_name(name: &str) -> bool {
    name.len() <= 253
        && name.split('.').count() >= 2
        && name
            .rsplit('.')
            .next()
            .is_some_and(|top| top.starts_with(|c: char| c.is_ascii_lowercase()))
        && name.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

fn parse_hosts(list: &str) -> Option<Vec<HostRule>> {
    let rules = list
        .split(',')
        .map(str::trim)
        .map(|entry| match entry.strip_prefix("*.") {
            Some(domain) if dns_name(domain) => Some(HostRule::Suffix(format!(".{domain}"))),
            None if dns_name(entry) => Some(HostRule::Exact(entry.to_owned())),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    (!rules.is_empty()).then_some(rules)
}

/// A push endpoint parsed once: validation and delivery use this same value,
/// so what was checked is exactly what is contacted. `Debug` shows only the
/// host: the path is the subscription's bearer capability.
#[derive(PartialEq, Eq)]
pub(crate) struct Endpoint<'a> {
    /// Lower-case DNS name; the port is always 443.
    pub(crate) host: &'a str,
    /// Path and query, starting with `/`.
    pub(crate) path: &'a str,
}

/// `https://<host>[:443]/<path>`: no user name, other port, fragment or IP
/// literal; printable ASCII only.
pub(crate) fn parse_endpoint(endpoint: &str) -> Option<Endpoint<'_>> {
    if !(1..=2048).contains(&endpoint.len()) || !endpoint.bytes().all(|b| b.is_ascii_graphic()) {
        return None;
    }
    let rest = endpoint.strip_prefix("https://")?;
    let (authority, path) = rest.split_at(rest.find('/')?);
    if path.len() < 2 || path.contains('#') {
        return None;
    }
    let host = authority.strip_suffix(":443").unwrap_or(authority);
    dns_name(host).then_some(Endpoint { host, path })
}

impl std::fmt::Debug for Endpoint<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Endpoint")
            .field("host", &self.host)
            .finish_non_exhaustive()
    }
}

/// Start-up housekeeping for push (only when push is on): remove the
/// subscriptions of revoked or expired devices, and every subscription when
/// the installation has no VAPID key yet. Those were made under a key that
/// no longer exists (a lost or reset home), so every push to them would be
/// refused; the new key is created on first use. Returns how many
/// subscriptions were removed.
pub async fn startup(store: &Store, home: &Path) -> Result<u64, &'static str> {
    let swept = store
        .sweep_push_subscriptions()
        .await
        .map_err(|_| "push subscriptions cannot be swept")?;
    let keyless = match std::fs::symlink_metadata(home.join(crate::push_vapid::KEY_FILE)) {
        Ok(_) => false,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => return Err("push key state cannot be read"),
    };
    let cleared = if keyless {
        store
            .clear_push_subscriptions()
            .await
            .map_err(|_| "push subscriptions cannot be cleared")?
    } else {
        0
    };
    Ok(swept + cleared)
}

fn endpoint_host(endpoint: &str) -> Option<&str> {
    parse_endpoint(endpoint).map(|parsed| parsed.host)
}

/// `PushSubscription.toJSON()` as browsers send it.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubscriptionBody {
    endpoint: String,
    keys: SubscriptionKeys,
    /// Always null in current browsers; accepted and not stored.
    #[serde(rename = "expirationTime", default)]
    _expiration_time: Option<serde_json::Number>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SubscriptionKeys {
    p256dh: String,
    auth: String,
}

fn invalid() -> Error {
    Error(
        StatusCode::BAD_REQUEST,
        "subscription_invalid",
        "Push subscription rejected",
    )
}

fn validate(push: &Push, body: SubscriptionBody) -> Result<PushSubscription, Error> {
    let host = endpoint_host(&body.endpoint).ok_or_else(invalid)?;
    if !push.allows(host) {
        return Err(Error(
            StatusCode::BAD_REQUEST,
            "push_host_not_allowed",
            "This push service is not allowed",
        ));
    }
    // An uncompressed P-256 point and a 16-byte authentication secret.
    let p256dh = b64url_decode(body.keys.p256dh.trim_end_matches('=')).ok_or_else(invalid)?;
    let auth = b64url_decode(body.keys.auth.trim_end_matches('=')).ok_or_else(invalid)?;
    if p256dh.len() != 65 || p256dh[0] != 0x04 || auth.len() != 16 {
        return Err(invalid());
    }
    Ok(PushSubscription {
        endpoint: body.endpoint,
        p256dh: body.keys.p256dh,
        auth: body.keys.auth,
    })
}

fn enabled(state: &AppState) -> Result<&Arc<Push>, Error> {
    state.push.as_ref().ok_or(Error(
        StatusCode::NOT_FOUND,
        "push_disabled",
        "Notifications are turned off on this server",
    ))
}

fn no_store<T: IntoResponse>(body: T) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], body).into_response()
}

/// The public key browsers subscribe with (never the private key).
pub async fn vapid_key(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, Error> {
    let push = enabled(&state)?;
    browser::owner(&state, &headers).await?;
    let vapid = push.vapid()?;
    Ok(no_store(Json(
        serde_json::json!({ "public_key": vapid.public_key() }),
    )))
}

/// Whether this browser can subscribe (a remembered device) and whether it
/// has. Never the endpoint.
pub async fn status(State(state): State<AppState>, headers: HeaderMap) -> Result<Response, Error> {
    enabled(&state)?;
    let owner = browser::owner(&state, &headers).await?;
    let credential = browser::credential(&headers)?;
    let remembered = state
        .store
        .list_devices(&owner, &credential)
        .await?
        .iter()
        .any(|device| device.current);
    let subscribed = state
        .store
        .has_push_subscription(&owner, &credential)
        .await?;
    Ok(no_store(Json(serde_json::json!({
        "remembered": remembered,
        "subscribed": subscribed,
    }))))
}

/// Store or replace this remembered device's subscription.
pub async fn subscribe(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<SubscriptionBody>, JsonRejection>,
) -> Result<StatusCode, Error> {
    let push = enabled(&state)?;
    let owner = browser::owner(&state, &headers).await?;
    let credential = browser::credential(&headers)?;
    let Ok(Json(body)) = body else {
        return Err(invalid());
    };
    let subscription = validate(push, body)?;
    if !state
        .store
        .set_push_subscription(&owner, &credential, &subscription)
        .await?
    {
        return Err(Error(
            StatusCode::FORBIDDEN,
            "remembered_device_required",
            "Turn on Stay signed in on this device first",
        ));
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Remove this browser's subscription (also when there is none).
pub async fn unsubscribe(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<StatusCode, Error> {
    enabled(&state)?;
    let owner = browser::owner(&state, &headers).await?;
    let credential = browser::credential(&headers)?;
    state
        .store
        .delete_push_subscription(&owner, &credential)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

fn try_again<T>(_: T) -> Error {
    Error(StatusCode::SERVICE_UNAVAILABLE, "unavailable", "Try again")
}

/// What the notifications are about, for the service worker and for the app
/// after a tap: chats with a pending approval, then the announced answers
/// that are still unread, recent posts and the announced alerts that still fire. Signed-in
/// owner only; nothing of this is ever in a push. `at_ms` identifies one
/// piece of news; news of the same push share `pushed_ms`. Chat names and
/// alert titles are included, message text never is.
pub async fn needs_you(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, Error> {
    let push = enabled(&state)?;
    let owner = browser::owner(&state, &headers).await?;
    let store = &state.store;
    let mut items = Vec::new();
    for item in store
        .owner_pending_approvals(&owner, 10)
        .await
        .map_err(try_again)?
    {
        let name = store
            .push_conversation_name(&owner, &item.conversation_id)
            .await
            .map_err(try_again)?;
        items.push(serde_json::json!({
            "kind": "approval",
            "conversation_id": item.conversation_id.to_string(),
            "name": name,
            "created_at_ms": item.created_at_ms,
            "at_ms": item.created_at_ms,
        }));
    }
    let alerts = store.push_alerts(&owner).await.map_err(try_again)?;
    for notice in announced(push, &owner).map_err(try_again)? {
        match &notice.subject {
            Subject::Answer {
                conversation,
                sequence,
            } => {
                let name = store
                    .push_unread_name(&owner, conversation, *sequence)
                    .await
                    .map_err(try_again)?;
                if let Some(name) = name {
                    items.push(serde_json::json!({
                        "kind": "answer",
                        "conversation_id": conversation.to_string(),
                        "name": name,
                        "at_ms": notice.at_ms,
                        "pushed_ms": notice.pushed_ms,
                    }));
                }
            }
            // Nothing records that a post was read: it is listed for a while.
            Subject::Post {
                conversation,
                operator,
                ..
            } if now_ms() - notice.pushed_ms <= MAX_AGE_MS => {
                let name = store
                    .push_unread_name(&owner, conversation, i64::MAX)
                    .await
                    .map_err(try_again)?;
                if let Some(name) = name {
                    items.push(serde_json::json!({
                        "kind": "post",
                        "operator": operator,
                        "conversation_id": conversation.to_string(),
                        "name": name,
                        "at_ms": notice.at_ms,
                        "pushed_ms": notice.pushed_ms,
                    }));
                }
            }
            Subject::Post { .. } => {}
            Subject::Alert { id } => {
                if let Some(alert) = alerts.iter().find(|alert| alert.id == *id) {
                    items.push(serde_json::json!({
                        "kind": "alert",
                        "alert_id": id,
                        "name": alert.title,
                        "at_ms": notice.at_ms,
                        "pushed_ms": notice.pushed_ms,
                    }));
                }
            }
        }
    }
    Ok(no_store(Json(serde_json::json!({ "items": items }))))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MuteBody {
    muted: bool,
}

/// One of the owner's chats; the switch and the owner are checked first.
async fn own_chat(
    state: &AppState,
    headers: &HeaderMap,
    id: &str,
) -> Result<ConversationId, Error> {
    enabled(state)?;
    let owner = browser::owner(state, headers).await?;
    let not_found = || Error(StatusCode::NOT_FOUND, "not_found", "Conversation not found");
    let conversation = ConversationId(id.parse().map_err(|_| not_found())?);
    state
        .store
        .push_conversation_name(&owner, &conversation)
        .await
        .map_err(try_again)?
        .ok_or_else(not_found)?;
    Ok(conversation)
}

/// Whether this chat's answers are muted, on every device of the owner.
pub async fn mute_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    RoutePath(id): RoutePath<String>,
) -> Result<Response, Error> {
    let conversation = own_chat(&state, &headers, &id).await?;
    let muted = enabled(&state)?.muted().map_err(try_again)?;
    Ok(no_store(Json(
        serde_json::json!({ "muted": muted.contains(&conversation) }),
    )))
}

/// Mute or unmute this chat's answers. Approvals still notify: work waits
/// for them.
pub async fn set_mute(
    State(state): State<AppState>,
    headers: HeaderMap,
    RoutePath(id): RoutePath<String>,
    body: Result<Json<MuteBody>, JsonRejection>,
) -> Result<Response, Error> {
    let conversation = own_chat(&state, &headers, &id).await?;
    let Ok(Json(MuteBody { muted })) = body else {
        return Err(Error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Muting needs muted: true or false",
        ));
    };
    enabled(&state)?
        .set_muted(&conversation, muted)
        .map_err(try_again)?;
    Ok(no_store(Json(serde_json::json!({ "muted": muted }))))
}

#[cfg(test)]
#[path = "push_http_tests.rs"]
mod tests;
