//! Short-lived links of the file tools, and the pages they open.
use axum::{
    http::{header, HeaderValue, StatusCode},
    response::{Html, IntoResponse, Response},
    Json,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

pub(super) const LINK_TTL: Duration = Duration::from_secs(15 * 60);
const LINKS_MAX: usize = 64;

/// What a link stands for, and when it ends.
pub(super) type Entry<T> = (Instant, T);

/// Links by the hash of their secret. They live in memory only: after a restart
/// the assistant asks for a new one.
pub(crate) struct Links<T>(pub(super) Mutex<HashMap<String, Entry<T>>>);

impl<T> Default for Links<T> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<T> Links<T> {
    /// The secret of a new link.
    pub(super) fn put(&self, value: T) -> String {
        let secret = crate::browser::session_token();
        let mut links = self.0.lock().unwrap_or_else(|e| e.into_inner());
        links.retain(|_, (expires, _)| *expires > Instant::now());
        if links.len() >= LINKS_MAX {
            let oldest = links.iter().min_by_key(|(_, (expires, _))| *expires);
            if let Some(oldest) = oldest.map(|(key, _)| key.clone()) {
                links.remove(&oldest);
            }
        }
        links.insert(hash(&secret), (Instant::now() + LINK_TTL, value));
        secret
    }

    pub(super) fn open(&self, key: &str) -> bool {
        let links = self.0.lock().unwrap_or_else(|e| e.into_inner());
        links
            .get(key)
            .is_some_and(|(expires, _)| *expires > Instant::now())
    }

    /// Read or change what an open link stands for.
    pub(super) fn with<R>(&self, key: &str, read: impl FnOnce(&mut T) -> R) -> Option<R> {
        let mut links = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let (expires, value) = links.get_mut(key)?;
        (*expires > Instant::now()).then(|| read(value))
    }

    /// The first whole transfer uses the link up; one that failed gives it back.
    pub(super) fn take(&self, key: &str) -> Option<Entry<T>> {
        let mut links = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let link = links.remove(key)?;
        (link.0 > Instant::now()).then_some(link)
    }

    pub(super) fn give_back(&self, key: String, link: Entry<T>) {
        let mut links = self.0.lock().unwrap_or_else(|e| e.into_inner());
        links.insert(key, link);
    }
}

pub(super) fn hash(secret: &str) -> String {
    format!("{:x}", Sha256::digest(secret))
}

pub(super) fn refused(status: StatusCode, code: &'static str, detail: &str) -> Response {
    (status, Json(json!({"error":code,"detail":detail}))).into_response()
}

pub(super) fn no_link() -> Response {
    refused(
        StatusCode::GONE,
        "link_used_or_expired",
        "This link was used or has expired. Ask the assistant for a new one.",
    )
}

/// A page for the owner, or an assistant without a shell. It is the same for
/// every link: the secret stays in the browser.
pub(super) fn page(html: &str) -> Response {
    let nonce = &crate::browser::session_token()[..32];
    let mut response = Html(html.replace("{nonce}", nonce)).into_response();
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
