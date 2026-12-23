use super::{all_observation, integer, quota::iso, string, Call};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use orkestr_v2_store_sqlite::mcp_oauth::{Access, Principal};
use ring::hmac;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fmt::Write as _;
mod german;
pub(crate) use german::Config as GermanConfig;

const ORKESTR:&[&str]=&[
    "Messages the Orkestr number admitted in WhatsApp groups bound to your threads, from the participants you listed for each group. Your own messages and the Orkestr number's replies are not incoming and are left out.",
    "Messages from unlisted group members are dropped by the relay before anything is recorded and cannot be read here; 1:1 chats with the Orkestr number are not recorded.",
    "The record starts at recordsSince, when WhatsApp moved to this service. Earlier messages are missing or incomplete here: finding none before recordsSince does not mean that none were sent. If recordsSince is null, the coverage is unknown. Times are WhatsApp's message times (1 s precision).",
    "Media is reported by type only: nothing is downloaded and no media link is given.",
];
const GERMAN:&[&str]=&[
    "Live, read-only reading of your German WhatsApp account through its bridge: it never sends, reacts or marks anything read.",
    "Without chat: the newest 150 messages of each of the 25 most recently active chats; the answer is complete only after coverage.completeAfter. With chat: the newest 500 messages of that chat, which must be among the 100 most recently active chats.",
    "Group senders are given as masked number and reference only (the bridge returns no group sender names); a direct chat's sender is named after the chat.",
    "Your own messages, Orkestr assistant replies and system notices (group changes, calls, encryption notices) are left out. Media is reported by type only.",
    "Every page reads the window again. If new messages moved it past the listing's start, the next page answers whatsapp_cursor_expired: start again without cursor.",
];

#[derive(Deserialize, Serialize)]
struct Cursor {
    v: u8,
    a: String,
    c: Option<String>,
    s: i64,
    w: i64,
    t: i64,
    k: String,
}

fn chat_id(value: &str) -> bool {
    value.strip_prefix("wa-").is_some_and(|s| {
        s.len() == 20
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn cursor_key(value: &str) -> bool {
    value.split_once(':').is_some_and(|(chat, key)| {
        chat_id(chat)
            && (6..=64).contains(&key.len())
            && key.bytes().all(|b| b.is_ascii_alphanumeric())
    })
}

fn keyed(key: &hmac::Key, parts: &[&str], bytes: usize) -> String {
    hmac::sign(key, parts.join("\0").as_bytes()).as_ref()[..bytes]
        .iter()
        .fold(String::new(), |mut output, byte| {
            let _ = write!(output, "{byte:02x}");
            output
        })
}

fn mask_digits(digits: &str) -> String {
    format!("+{}…{}", &digits[..2], &digits[digits.len() - 2..])
}
fn number(value: &str) -> Option<String> {
    let digits = value.strip_suffix("@c.us")?;
    ((6..=20).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| mask_digits(digits))
}

fn name(label: &str) -> Option<String> {
    let label = label.trim().chars().take(80).collect::<String>();
    if label.is_empty() {
        return None;
    }
    let digits = |text: &str| {
        text.chars()
            .filter(char::is_ascii_digit)
            .collect::<String>()
    };
    let phone = |ch: char| ch.is_ascii_digit() || matches!(ch, ' ' | '.' | '(' | ')' | '-');
    if label.chars().all(phone) {
        let digits = digits(&label);
        if digits.len() >= 6 {
            return Some(mask_digits(&digits));
        }
    }
    let mut output = String::new();
    let mut remaining = label.as_str();
    while let Some((before, after)) = remaining.split_once('+') {
        output.push_str(before);
        let end = after.find(|ch| !phone(ch)).unwrap_or(after.len());
        let candidate = &after[..end];
        let number = digits(candidate);
        if number.len() >= 6 {
            output.push_str(&mask_digits(&number));
            if candidate.ends_with(' ') {
                output.push(' ');
            }
        } else {
            output.push('+');
            output.push_str(candidate);
        }
        remaining = &after[end..];
    }
    output.push_str(remaining);
    Some(output)
}

fn allowed(p: &Principal, account: &str) -> bool {
    all_observation(p) && p.grant.whatsapp_read.iter().any(|entry| entry == account)
}

pub(super) async fn read(cx: &Call, p: &Principal, input: &Value) -> Result<Value, &'static str> {
    let account = string(input, "account");
    if !allowed(p, account) {
        return Err("bridge_whatsapp_not_granted");
    }
    let chat = input["chat"].as_str().filter(|s| !s.is_empty());
    let now = crate::mcp_oauth::now_ms();
    let since = match string(input, "since") {
        "" => None,
        time => Some(
            time.parse::<jiff::Timestamp>()
                .ok()
                .map(|t| t.as_millisecond())
                .filter(|&t| t > 0 && t <= now + 60_000)
                .ok_or("whatsapp_since_invalid")?,
        ),
    };
    let cursor = match string(input, "cursor") {
        "" => None,
        encoded => {
            let value: Cursor = URL_SAFE_NO_PAD
                .decode(encoded)
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .ok_or("whatsapp_cursor_invalid")?;
            if value.v != 1
                || !matches!(value.a.as_str(), "orkestr" | "german")
                || value.t <= 0
                || value.s < 0
                || value.w < value.s - 1
                || !cursor_key(&value.k)
                || value.c.as_deref().is_some_and(|id| !chat_id(id))
            {
                return Err("whatsapp_cursor_invalid");
            }
            if value.a != account
                || value.c.as_deref() != chat
                || since.is_some_and(|since| since != value.s)
            {
                return Err("whatsapp_cursor_mismatch");
            }
            Some(value)
        }
    };
    let since = cursor
        .as_ref()
        .map(|cursor| cursor.s)
        .or(since)
        .unwrap_or(now - 7 * 24 * 3600 * 1000);
    let limit = integer(input, "limit", 20) as usize;
    let runtime = crate::mcp_oauth::runtime(&cx.state).ok_or("bridge_grant_revoked")?;
    let config = &runtime.config;
    if account == "german" {
        if let (Some(source), Some(ref_key)) = (&config.german_whatsapp, &config.whatsapp_ref_key) {
            if source.owner_id == p.grant.owner_id {
                let key = hmac::Key::new(
                    hmac::HMAC_SHA256,
                    &decode_key(ref_key).ok_or("bridge_error")?,
                );
                let mut accounts = Vec::new();
                if p.grant.whatsapp_read.iter().any(|entry| entry == "orkestr") {
                    accounts.push(json!({"account":"orkestr","state":"not_connected","reason":"not_enrolled"}));
                }
                let result = german::read(
                    source,
                    &key,
                    german::Query {
                        chat,
                        since,
                        cursor: cursor.as_ref(),
                        limit,
                        now,
                    },
                    accounts,
                )
                .await?;
                if !allowed(&cx.current().await.ok_or("bridge_grant_revoked")?, account) {
                    return Err("bridge_whatsapp_not_granted");
                }
                return Ok(result);
            }
        }
    }
    let mut messages = Vec::new();
    let mut coverage = Value::Null;
    let mut available = false;
    let mut floor = since - 1;
    let mut newest = None;
    let mut records_since = None;
    if let (Some(key), Some(transport)) = (&config.whatsapp_ref_key, &config.whatsapp_account_id) {
        if account == "orkestr" {
            let key = hmac::Key::new(hmac::HMAC_SHA256, &decode_key(key).ok_or("bridge_error")?);
            let visible = cx
                .state
                .store
                .mcp_bridge_conversations(&p.grant, Access::Observe)
                .await
                .map_err(|_| "bridge_error")?;
            let rows = cx
                .state
                .store
                .mcp_whatsapp_group_messages(
                    &p.grant.owner_id,
                    transport,
                    since,
                    cursor.as_ref().map_or(i64::MAX, |value| value.t),
                )
                .await
                .map_err(|_| "bridge_error")?;
            let current = cx.current().await.ok_or("bridge_grant_revoked")?;
            if !allowed(&current, account) {
                return Err("bridge_whatsapp_not_granted");
            }
            let still_visible = cx
                .state
                .store
                .mcp_bridge_conversations(&current.grant, Access::Observe)
                .await
                .map_err(|_| "bridge_error")?;
            available = true;
            newest = rows.first().map(|row| row.observed_ms);
            // An unreadable owner or cut leaves the coverage unknown.
            records_since = cx
                .state
                .store
                .mcp_whatsapp_records_since(transport)
                .await
                .ok()
                .flatten();
            if rows.len() > 10_000 {
                floor = rows[9_999].observed_ms;
                if cursor.as_ref().is_some_and(|cursor| floor > cursor.w) {
                    return Err("whatsapp_cursor_expired");
                }
            }
            for row in rows
                .into_iter()
                .take(10_000)
                .filter(|row| row.observed_ms > floor)
            {
                let Some(thread) = visible.iter().find(|t| {
                    t.conversation_id == row.conversation_id
                        && still_visible.iter().any(|live| live == *t)
                }) else {
                    continue;
                };
                let id = format!(
                    "wa-{}",
                    keyed(&key, &["orkestr-wa-chat-v1", account, &row.chat_id], 10)
                );
                if chat.is_some_and(|query| query != id) {
                    continue;
                }
                let sender = format!(
                    "ws-{}",
                    keyed(&key, &["orkestr-wa-sender-v1", account, &row.sender_id], 10)
                );
                let provider_key = row
                    .provider_message_id
                    .split('_')
                    .nth(2)
                    .filter(|key| {
                        (6..=64).contains(&key.len())
                            && key.bytes().all(|b| b.is_ascii_alphanumeric())
                    })
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        format!(
                            "h{}",
                            keyed(
                                &key,
                                &["orkestr-wa-message-v1", &row.provider_message_id],
                                12
                            )
                        )
                    });
                let key = format!("{id}:{provider_key}");
                if cursor.as_ref().is_some_and(|cursor| {
                    (row.observed_ms, key.as_str()) >= (cursor.t, cursor.k.as_str())
                }) {
                    continue;
                }
                let stamp = jiff::Timestamp::from_millisecond(row.observed_ms)
                    .map_err(|_| "bridge_error")?;
                let local = stamp.to_zoned(
                    jiff::tz::db()
                        .get("Europe/Berlin")
                        .map_err(|_| "bridge_error")?,
                );
                let ts = format!("{local:.0}");
                let berlin = ts.split('[').next().unwrap_or(&ts);
                let body = row
                    .text
                    .split_once("\n\n")
                    .map_or(row.text.as_str(), |(_, text)| text)
                    .trim();
                let text: Vec<u16> = body.encode_utf16().take(4001).collect();
                messages.push((row.observed_ms,key,json!({
                    "id":provider_key,"account":account,"chat":{"id":id,"name":name(&thread.name),"kind":"group","threadId":thread.v1_thread_id},
                    "sender":{"name":name(&row.author_label),"number":number(&row.sender_id),"ref":sender},
                    "receivedAt":{"utc":iso(row.observed_ms),"berlin":berlin},"type":row.media_kind.as_deref().unwrap_or("text"),
                    "text":(!text.is_empty()).then(||String::from_utf16_lossy(&text[..text.len().min(4000)])),"textTruncated":text.len()>4000
                })));
            }
            // Without a cut under current Core ownership nothing proves the coverage.
            let complete_after = records_since.map(|start| start.max(floor).max(since));
            coverage = json!({"source":"orkestr_relay_journal","complete":floor<since && complete_after==Some(since),
                "completeAfter":complete_after.and_then(iso),"known":records_since.is_some(),
                "groupsInScope":if chat.is_some(){1}else{still_visible.len()}});
        }
    }
    messages.sort_by(|left, right| (right.0, &right.1).cmp(&(left.0, &left.1)));
    let has_more = messages.len() > limit;
    messages.truncate(limit);
    let next = if has_more {
        messages
            .last()
            .and_then(|(t, key, _)| {
                serde_json::to_vec(&Cursor {
                    v: 1,
                    a: account.into(),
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
    let accounts:Vec<_>=["orkestr","german"].into_iter().filter(|name|p.grant.whatsapp_read.iter().any(|allowed|allowed==name))
        .map(|name|if name==account && available {
            json!({"account":name,"label":"Orkestr","state":"available","source":"orkestr_relay_journal","recordsSince":records_since.and_then(iso),
                "lastRecordedAt":newest.and_then(iso),"lastRecordedAgeSeconds":newest.map(|t|(now-t).max(0)/1000),
                "staleAfterSeconds":600,"stale":newest.is_none_or(|t|now-t>600_000)})
        } else {json!({"account":name,"state":"not_connected","reason":"not_enrolled"})}).collect();
    let mut result = json!({"format":"orkestr-whatsapp-incoming-v1","account":account,"available":available,"observedAt":iso(now),
        "since":iso(since),"timezone":"Europe/Berlin","chat":chat,"messages":messages.into_iter().map(|(_,_,value)|value).collect::<Vec<_>>(),
        "hasMore":has_more,"nextCursor":next,"coverage":coverage,"accounts":accounts,"limits":if account=="german" {GERMAN}else{ORKESTR}});
    if !available {
        result["reason"] = "not_enrolled".into();
    }
    Ok(result)
}

fn decode_key(value: &str) -> Option<Vec<u8>> {
    if value.len() != 64 {
        return None;
    }
    value
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            std::str::from_utf8(pair)
                .ok()
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        })
        .collect()
}
