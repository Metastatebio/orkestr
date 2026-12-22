//! Read-only client for the existing, owner-enrolled German coordinator bridge.
use super::{chat_id, iso, keyed, name, number, Cursor, GERMAN};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use ring::hmac;
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::{path::PathBuf, time::Duration};

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    pub owner_id: String,
    pub base_url: String,
    pub token_file: PathBuf,
    pub owner_approved_at: String,
    #[serde(default)]
    pub assistant_author_ids: Vec<String>,
    #[serde(default = "label")]
    pub label: String,
}

fn label() -> String {
    "German".into()
}

fn origin(value: &str) -> Option<reqwest::Url> {
    let url = reqwest::Url::parse(value).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))
        && url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none())
    .then_some(url)
}
impl Config {
    pub(crate) fn valid(&self) -> bool {
        uuid::Uuid::parse_str(&self.owner_id).is_ok()
            && origin(&self.base_url).is_some()
            && self.token_file.is_absolute()
            && self.owner_approved_at.parse::<jiff::Timestamp>().is_ok()
            && self.assistant_author_ids.len() <= 16
            && self
                .assistant_author_ids
                .iter()
                .all(|id| valid_raw_chat(id) && !id.ends_with("@g.us"))
            && !self.label.trim().is_empty()
            && self.label.len() <= 80
    }
}

fn token(config: &Config) -> Result<String, &'static str> {
    use rustix::fs::{open, Mode, OFlags};
    let handle = open(
        &config.token_file,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(|_| "credential_unavailable")?;
    let file = std::fs::File::from(handle);
    let meta = file.metadata().map_err(|_| "credential_unavailable")?;
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.mode() & 0o077 != 0
        || meta.len() > 1024
        || ![0, rustix::process::geteuid().as_raw()].contains(&meta.uid())
    {
        return Err("credential_unavailable");
    }
    let mut value = String::new();
    file.take(1025)
        .read_to_string(&mut value)
        .map_err(|_| "credential_unavailable")?;
    let value = value.trim();
    if value.is_empty() || value.len() > 1024 || value.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err("credential_unavailable");
    }
    Ok(value.into())
}

fn valid_raw_chat(value: &str) -> bool {
    value.split_once('@').is_some_and(|(who, suffix)| {
        !who.is_empty()
            && who.len() <= 80
            && who
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
            && matches!(suffix, "c.us" | "g.us" | "lid")
    })
}

fn message_key_valid(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 200
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"@._:-".contains(&b))
}

fn source_time(value: &Value) -> i64 {
    match value.as_str() {
        Some(text) => text
            .parse::<i64>()
            .map(|n| if n < 100_000_000_000 { n * 1000 } else { n })
            .or_else(|_| text.parse::<jiff::Timestamp>().map(|t| t.as_millisecond()))
            .unwrap_or_default(),
        None => value
            .as_i64()
            .map(|n| if n < 100_000_000_000 { n * 1000 } else { n })
            .unwrap_or_default(),
    }
}

struct Bridge<'a> {
    config: &'a Config,
    client: reqwest::Client,
    base: reqwest::Url,
}
impl<'a> Bridge<'a> {
    fn new(config: &'a Config) -> Result<Self, &'static str> {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| "bridge_error")?;
        Ok(Self {
            config,
            client,
            base: origin(&config.base_url).ok_or("bridge_request_invalid")?,
        })
    }
    async fn get(
        &self,
        segments: &[&str],
        query: &[(&str, &str)],
        deadline: Duration,
    ) -> Result<Value, &'static str> {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|_| "bridge_request_invalid")?
            .pop_if_empty()
            .extend(segments);
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        let token = token(self.config)?;
        let mut response = self
            .client
            .get(url)
            .bearer_auth(token)
            .header("accept", "application/json")
            .timeout(deadline)
            .send()
            .await
            .map_err(|error| {
                if error.is_timeout() {
                    "bridge_timeout"
                } else {
                    "bridge_unreachable"
                }
            })?;
        let status = response.status();
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| "bridge_error")? {
            if body.len() + chunk.len() > 8 * 1024 * 1024 {
                return Err("bridge_error");
            }
            body.extend_from_slice(&chunk);
        }
        let payload: Value = serde_json::from_slice(&body).map_err(|_| "bridge_error")?;
        if status.is_success() && payload["ok"] == true {
            return Ok(payload);
        }
        Err(match payload["error"].as_str() {
            Some("coordinator_not_ready") => "bridge_not_ready",
            Some("coordinator_account_mismatch") => "identity_mismatch",
            Some("coordinator_unauthorized") => "bridge_unauthorized",
            Some("scoped_worker_invalid_cursor") => "history_cursor_lost",
            Some("scoped_worker_history_window_exceeded") => "history_window_exceeded",
            _ if matches!(status.as_u16(), 401 | 403) => "bridge_unauthorized",
            _ => "bridge_error",
        })
    }

    async fn health(&self) -> Result<(), &'static str> {
        let health = self
            .get(&["coordinator", "health"], &[], Duration::from_secs(3))
            .await?;
        if health["markSeen"] != false {
            return Err("bridge_marks_seen");
        }
        if health["identityMatches"] != true {
            return Err("identity_mismatch");
        }
        if health["ready"] != true {
            return Err("bridge_not_ready");
        }
        Ok(())
    }
}

struct Chat {
    raw: String,
    id: String,
    group: bool,
    name: Option<String>,
    last_ms: i64,
}

fn row(
    message: &Value,
    chat: &Chat,
    config: &Config,
    key: &hmac::Key,
) -> Option<(i64, String, Value)> {
    if message["fromMe"] != false {
        return None;
    }
    let raw_type = message["type"]
        .as_str()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let kind = match raw_type.as_str() {
        "gp2"
        | "e2e_notification"
        | "notification"
        | "notification_template"
        | "call_log"
        | "protocol"
        | "broadcast_notification"
        | "debug"
        | "unknown"
        | "newsletter_notification"
        | "pinned_message"
        | "keep_in_chat"
        | "reaction" => return None,
        "chat" => "text",
        "ptt" => "voice",
        "multi_vcard" => "contacts",
        "vcard" => "contact",
        "poll_creation" => "poll",
        "revoked" => "deleted",
        "ciphertext" => "undecrypted",
        value
            if !value.is_empty()
                && value.len() <= 24
                && value.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') =>
        {
            value
        }
        _ => "other",
    };
    let author = message["author"]
        .as_str()
        .unwrap_or(if chat.group { "" } else { &chat.raw });
    if config.assistant_author_ids.iter().any(|id| id == author) {
        return None;
    }
    let t = source_time(&message["timestamp"]);
    if t <= 0 {
        return None;
    }
    let raw = message["id"].as_str()?;
    let id = raw
        .split('_')
        .nth(2)
        .filter(|id| (6..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric()))
        .map(str::to_owned)
        .unwrap_or_else(|| format!("h{}", keyed(key, &["orkestr-wa-message-v1", raw], 12)));
    let position = format!("{}:{id}", chat.id);
    let text = message["body"].as_str().filter(|body| {
        matches!(kind, "text" | "image" | "video" | "document" | "poll")
            && !body.trim().is_empty()
            && !(body.len() >= 200
                && body.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || b"+/=".contains(&b) || b.is_ascii_whitespace()
                }))
    });
    let text = text.map(|text| text.encode_utf16().take(4001).collect::<Vec<_>>());
    let time = jiff::Timestamp::from_millisecond(t).ok()?;
    let berlin = format!(
        "{:.0}",
        time.to_zoned(jiff::tz::db().get("Europe/Berlin").ok()?)
    );
    Some((
        t,
        position,
        json!({
            "id":id,"account":"german","chat":{"id":chat.id,"name":chat.name,"kind":if chat.group{"group"}else{"direct"}},
            "sender":{"name":if chat.group {None}else{chat.name.as_deref()},"number":number(author),
             "ref":(!author.is_empty()).then(||format!("ws-{}",keyed(key,&["orkestr-wa-sender-v1","german",author],10)))},
            "receivedAt":{"utc":iso(t),"berlin":berlin.split('[').next()},"type":kind,
            "text":text.as_ref().map(|v|String::from_utf16_lossy(&v[..v.len().min(4000)])),"textTruncated":text.is_some_and(|v|v.len()>4000)
        }),
    ))
}

async fn scan(
    bridge: &Bridge<'_>,
    chat: &Chat,
    key: &hmac::Key,
    since: i64,
    max_pages: u32,
    deadline: tokio::time::Instant,
) -> Result<(Vec<(i64, String, Value)>, Option<i64>), &'static str> {
    let mut rows = Vec::new();
    let mut oldest = i64::MAX;
    let mut before = String::new();
    for _ in 0..max_pages {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining < Duration::from_millis(250) {
            return Err("bridge_timeout");
        }
        let mut query = vec![("limit", "50")];
        if !before.is_empty() {
            query.push(("before", &before));
        }
        let page = bridge
            .get(
                &["coordinator", "chats", &chat.raw, "messages"],
                &query,
                remaining.min(Duration::from_secs(10)),
            )
            .await?;
        let Some(messages) = page["messages"].as_array() else {
            return Err("bridge_error");
        };
        for message in messages {
            let time = source_time(&message["timestamp"]);
            if time > 0 {
                oldest = oldest.min(time);
            }
            if time >= since {
                if let Some(record) = row(message, chat, bridge.config, key) {
                    rows.push(record);
                }
            }
        }
        let next = page["nextCursor"]
            .as_str()
            .filter(|id| message_key_valid(id));
        if page["hasMore"] != true || messages.is_empty() || oldest < since || next.is_none() {
            return Ok((rows, None));
        }
        before = next.unwrap_or_default().into();
    }
    Ok((rows, Some(oldest)))
}

pub(super) struct Query<'a> {
    pub chat: Option<&'a str>,
    pub since: i64,
    pub cursor: Option<&'a Cursor>,
    pub limit: usize,
    pub now: i64,
}

pub(super) async fn read(
    config: &Config,
    key: &hmac::Key,
    query: Query<'_>,
    mut accounts: Vec<Value>,
) -> Result<Value, &'static str> {
    let Query {
        chat,
        since,
        cursor,
        limit,
        now,
    } = query;
    let bridge = Bridge::new(config)?;
    let result = bridge.health().await;
    accounts.retain(|entry| entry["account"] != "german");
    accounts.push(json!({"account":"german","label":config.label,"state":if result.is_ok(){"available"}else{"unavailable"},
        "source":"german_bridge_live","ownerApprovedAt":iso(source_time(&Value::String(config.owner_approved_at.clone())))}));
    let unavailable = |reason: &str, mut accounts: Vec<Value>| {
        if let Some(account) = accounts.last_mut() {
            account["reason"] = reason.into();
        }
        json!({"format":"orkestr-whatsapp-incoming-v1","account":"german","available":false,"reason":reason,
            "observedAt":iso(now),"since":iso(since),"timezone":"Europe/Berlin","chat":chat,"messages":[],
            "hasMore":false,"nextCursor":null,"coverage":null,"accounts":accounts,"limits":GERMAN})
    };
    if let Err(reason) = result {
        return Ok(unavailable(reason, accounts));
    }
    let list = match bridge
        .get(
            &["coordinator", "chats"],
            &[("limit", "100")],
            Duration::from_secs(25),
        )
        .await
    {
        Ok(list) => list,
        Err(reason) => return Ok(unavailable(reason, accounts)),
    };
    let chats: Vec<_> = list["chats"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|chat| {
            let raw = chat["chatId"].as_str().filter(|id| valid_raw_chat(id))?;
            Some(Chat {
                raw: raw.into(),
                id: format!(
                    "wa-{}",
                    keyed(key, &["orkestr-wa-chat-v1", "german", raw], 10)
                ),
                group: chat["isGroup"] == true || raw.ends_with("@g.us"),
                name: chat["label"].as_str().and_then(name),
                last_ms: source_time(&chat["lastMessageAt"]),
            })
        })
        .collect();
    let mut scan_chats = if let Some(id) = chat {
        if !chat_id(id) {
            return Err("whatsapp_chat_not_found");
        }
        vec![chats
            .iter()
            .find(|row| row.id == id)
            .ok_or("whatsapp_chat_not_found")?]
    } else {
        chats
            .iter()
            .filter(|chat| chat.last_ms == 0 || chat.last_ms >= since)
            .collect()
    };
    scan_chats.sort_by_key(|chat| {
        std::cmp::Reverse(if chat.last_ms == 0 {
            i64::MAX
        } else {
            chat.last_ms
        })
    });
    let not_scanned = scan_chats.len().saturating_sub(25);
    let mut floor = if not_scanned > 0 {
        if scan_chats[25].last_ms == 0 {
            now
        } else {
            scan_chats[25].last_ms
        }
    } else {
        since - 1
    };
    scan_chats.truncate(25);
    let list_cut = chat.is_none()
        && list["hasMore"] == true
        && chats.last().is_some_and(|chat| chat.last_ms >= since);
    if list_cut {
        floor = floor.max(chats.last().map(|chat| chat.last_ms).unwrap_or_default());
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut records = Vec::new();
    let mut truncated = Vec::new();
    let mut failed = Vec::new();
    for rows in scan_chats.chunks(4) {
        let futures = rows.iter().map(|row| async {
            let pages = if chat.is_some() { 10 } else { 3 };
            (*row, scan(&bridge, row, key, since, pages, deadline).await)
        });
        for (row, result) in futures_util::future::join_all(futures).await {
            match result {
                Ok((mut found, covered)) => {
                    if let Some(covered) = covered {
                        floor = floor.max(covered);
                        truncated.push(json!({"chat":{"id":row.id,"name":row.name},"coveredFrom":iso(covered)}));
                    }
                    records.append(&mut found);
                }
                Err(reason) => {
                    floor = floor.max(if row.last_ms == 0 { now } else { row.last_ms });
                    failed.push(json!({"chat":{"id":row.id,"name":row.name},"reason":reason}));
                }
            }
        }
    }
    if cursor.is_some_and(|cursor| floor > cursor.w) {
        return Err("whatsapp_cursor_expired");
    }
    records.retain(|(t, key, _)| {
        *t > floor && cursor.is_none_or(|cursor| (*t, key.as_str()) < (cursor.t, cursor.k.as_str()))
    });
    records.sort_by(|left, right| (right.0, &right.1).cmp(&(left.0, &left.1)));
    records.dedup_by(|left, right| left.1 == right.1);
    let has_more = records.len() > limit;
    records.truncate(limit);
    let next = if has_more {
        records
            .last()
            .and_then(|(t, key, _)| {
                serde_json::to_vec(&Cursor {
                    v: 1,
                    a: "german".into(),
                    c: chat.map(str::to_owned),
                    s: since,
                    w: floor,
                    t: *t,
                    k: key.clone(),
                })
                .ok()
            })
            .map(|wire| URL_SAFE_NO_PAD.encode(wire))
    } else {
        None
    };
    Ok(
        json!({"format":"orkestr-whatsapp-incoming-v1","account":"german","available":true,
        "observedAt":iso(now),"since":iso(since),"timezone":"Europe/Berlin","chat":chat,
        "messages":records.into_iter().map(|(_,_,message)|message).collect::<Vec<_>>(),"hasMore":has_more,"nextCursor":next,
        "coverage":{"source":"german_bridge_live","chatListObservedAt":iso(now),"complete":floor<since,"completeAfter":iso(floor.max(since)),
        "chatsScanned":scan_chats.len()-failed.len(),"activeChatsNotScanned":not_scanned+usize::from(list_cut),
        "moreActiveChatsBeyondList":list_cut,"truncatedChats":truncated,"failedChats":failed},"accounts":accounts,"limits":GERMAN}),
    )
}
