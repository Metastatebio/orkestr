//! Desk reservations over HTTP, with a replay of the 2026-11-26 collision.
use super::*;
use crate::conversation_resources_http::tests::{case, send, Case};
use crate::desktop_http::tests::hosted;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// One tool step, as the desk tools take it.
const ACQUIRE: &str = r#"{"ttl_ms":120000,"purpose":"desk-form-click"}"#;

struct Chat {
    id: ConversationId,
    grant: String,
}
impl Chat {
    fn path(&self, rest: &str) -> String {
        format!("/api/v2/conversations/{}{rest}", self.id)
    }
    fn header(&self) -> String {
        format!("{DESKTOP_GRANT_HEADER}: {}", self.grant)
    }
}

/// A chat bound to its own thread, no desk listed: all desks are shared.
async fn chat(c: &Case, name: &str, thread: &str) -> Chat {
    let id = c
        .state
        .store
        .create_conversation_authenticated(
            &c.bearer,
            &ConversationInput {
                client_request_id: format!("reservation-{name}"),
                name: name.into(),
            },
        )
        .await
        .unwrap()
        .0
        .conversation_id;
    let path = format!("/api/v2/conversations/{id}");
    let auth = c.auth();
    let bind = json!({"expected_revision": 0, "v1_thread_id": thread, "desktop_slugs": []});
    let (status, value) = send(
        &c.state,
        "PUT",
        &format!("{path}/desktop-binding"),
        &[&auth],
        &bind.to_string(),
    )
    .await;
    assert_eq!(status, 200, "{value}");
    let (status, issued) = send(
        &c.state,
        "POST",
        &format!("{path}/desktop-binding/grant"),
        &[&auth],
        "",
    )
    .await;
    assert_eq!(status, 201, "{issued}");
    Chat {
        id,
        grant: issued["grant"].as_str().unwrap().to_owned(),
    }
}

async fn setup(desks: &[&str]) -> (Case, Chat, Chat) {
    let mut c = case().await;
    hosted(&mut c, desks).await;
    let on = r#"{"expected_revision":0,"share_all_desks":true}"#;
    let (status, _) = send(&c.state, "PUT", "/api/v2/desktop-sharing", &[&c.auth()], on).await;
    assert_eq!(status, 200);
    let a = chat(&c, "chat-a", "v1-a").await;
    let b = chat(&c, "chat-b", "v1-b").await;
    (c, a, b)
}

/// One tool step: acquire and, when granted, release.
async fn step(c: &Case, chat: &Chat, desk: &str) -> (u16, Value) {
    let grant = chat.header();
    let path = chat.path(&format!("/desktops/{desk}/acquire"));
    let (status, value) = send(&c.state, "POST", &path, &[&grant], ACQUIRE).await;
    if status == 201 {
        let token = value["fencing_token"].as_str().unwrap();
        let release = json!({"fencing_token": token, "reason": "hold_finished"}).to_string();
        let path = chat.path(&format!("/desktops/{desk}/release"));
        let (released, _) = send(&c.state, "POST", &path, &[&grant], &release).await;
        assert_eq!(released, 200);
    }
    (status, value)
}

async fn reservation(c: &Case, chat: &Chat, desk: &str, body: Value) -> (u16, Value) {
    let path = chat.path(&format!("/desktops/{desk}/reservation"));
    send(
        &c.state,
        "POST",
        &path,
        &[&chat.header()],
        &body.to_string(),
    )
    .await
}

async fn look(c: &Case, chat: &Chat, rest: &str) -> (u16, Value) {
    send(&c.state, "GET", &chat.path(rest), &[&chat.header()], "").await
}

/// The owner's browser session: cookie, same origin and CSRF token.
fn browser(c: &Case) -> Vec<String> {
    vec![
        format!("Cookie: orkestr_v2_session={}", c.cookie),
        "Origin: http://127.0.0.1:19882".into(),
        format!(
            "x-orkestr-csrf: {:x}",
            Sha256::digest(format!("orkestr-v2-browser-csrf-v1:{}", c.cookie).as_bytes())
        ),
    ]
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// 2026-11-26, replayed with the reservations in Core. Chat A worked on pa-4
/// one lease per step and handed it to the owner for a sign-in; chat B worked
/// on pa-3. B moved to pa-4 while it was handed over, and later acted on pa-4
/// while the owner was connected through Virtual Desks. Every one of those
/// steps is now refused where any tool takes the lease.
#[tokio::test]
async fn the_pa4_collision_is_refused_at_the_acquire_for_every_tool() {
    let (c, a, b) = setup(&["pa", "pa-3", "pa-4"]).await;
    // 18:40-19:31: A's steps on pa-4; B's own desk is pa-3.
    for _ in 0..3 {
        assert_eq!(step(&c, &a, "pa-4").await.0, 201);
    }
    assert_eq!(step(&c, &b, "pa-3").await.0, 201);
    // Between A's steps no other chat takes pa-4.
    let (status, refused) = step(&c, &b, "pa-4").await;
    assert_eq!(
        (status, refused["code"].as_str()),
        (409, Some("desk_busy")),
        "{refused}"
    );
    assert_eq!(
        (
            refused["holder"]["kind"].as_str(),
            refused["holder"]["chat"].as_str()
        ),
        (Some("task"), Some("chat-a"))
    );
    assert!(refused["holder"].get("conversation_id").is_none());
    assert!(!refused.to_string().contains(&a.id.to_string()));
    assert_eq!(refused["free_desks"], json!(["pa-3"]));
    let message = refused["message"].as_str().unwrap();
    assert!(
        message.contains("nothing was done") && message.ends_with("Free now: pa-3."),
        "{message}"
    );

    // 19:20: A hands pa-4 to the owner with a sign-in link (30 minutes).
    let until = now_ms() + 30 * 60_000;
    let (status, handed) =
        reservation(&c, &a, "pa-4", json!({"op": "handoff", "until_ms": until})).await;
    assert_eq!(
        (
            status,
            handed["verdict"].as_str(),
            handed["reservation"]["until_ms"].as_i64()
        ),
        (200, Some("desk_handed_to_owner"), Some(until)),
        "{handed}"
    );
    // No chat acts on it, A neither.
    let (status, own) = step(&c, &a, "pa-4").await;
    assert_eq!(
        (status, own["code"].as_str(), own["free_desks"].clone()),
        (409, Some("desk_handed_to_owner"), json!([]))
    );
    assert!(own["message"].as_str().unwrap().contains("handback"));
    // 19:35: B, kept off pa-3 by a stale row before #658, moves to pa-4.
    let (status, refused) = step(&c, &b, "pa-4").await;
    assert_eq!(
        (
            status,
            refused["code"].as_str(),
            refused["holder"]["kind"].as_str()
        ),
        (409, Some("desk_busy"), Some("owner_handoff"))
    );
    assert!(refused["message"]
        .as_str()
        .unwrap()
        .contains("handed over by chat-a"));
    assert_eq!(refused["free_desks"], json!(["pa-3"]));

    // The owner is done: A hands back and goes on; B still waits.
    let (status, back) = reservation(&c, &a, "pa-4", json!({"op": "handback"})).await;
    assert_eq!(
        (
            status,
            back["verdict"].as_str(),
            back["reservation"]["kind"].as_str()
        ),
        (200, Some("allowed"), Some("task"))
    );
    assert_eq!(step(&c, &a, "pa-4").await.0, 201);
    assert_eq!(step(&c, &b, "pa-4").await.0, 409);
    // A finishes. 19:51: the owner opens pa-4 through Virtual Desks.
    assert_eq!(
        reservation(&c, &a, "pa-4", json!({"op": "unreserve"}))
            .await
            .0,
        200
    );
    let headers = browser(&c);
    let headers: Vec<&str> = headers.iter().map(String::as_str).collect();
    let (status, link) = send(
        &c.state,
        "POST",
        "/api/v2/desktops/pa-4/link",
        &headers,
        "{}",
    )
    .await;
    assert_eq!(status, 200, "{link}");
    assert!(link["viewer_until_ms"].as_i64().unwrap() > now_ms());
    assert_eq!(link["viewer_recorded"], true);
    // 19:51:36: steps on pa-4 while the owner is connected are refused, for
    // every chat without the desk's task, and reserving is no way around it.
    for chat in [&b, &a] {
        let (status, refused) = step(&c, chat, "pa-4").await;
        assert_eq!(
            (status, refused["holder"]["kind"].as_str()),
            (409, Some("owner_viewer"))
        );
        assert!(refused["message"]
            .as_str()
            .unwrap()
            .contains("owner is viewing pa-4"));
        let (status, refused) = reservation(&c, chat, "pa-4", json!({"op": "reserve"})).await;
        assert_eq!((status, refused["code"].as_str()), (409, Some("desk_busy")));
    }

    // The owner's Virtual Desks list shows holder, kind and until.
    let (status, inventory) = send(&c.state, "GET", "/api/v2/desktops", &[&c.auth()], "").await;
    assert_eq!(status, 200);
    let desk = |slug: &str| {
        inventory["resources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|desk| desk["slug"] == slug)
            .unwrap()
            .clone()
    };
    assert_eq!(desk("pa-4")["owner_viewer"]["kind"], "owner_viewer");
    assert!(desk("pa-4")["owner_viewer"]["until_ms"].as_i64().is_some());
    let task = desk("pa-3")["reservation"].clone();
    assert_eq!(
        (
            task["kind"].as_str(),
            task["chat"].as_str(),
            task["conversation_id"].as_str()
        ),
        (
            Some("task"),
            Some("chat-b"),
            Some(b.id.to_string().as_str())
        )
    );
    assert!(desk("pa")["reservation"].is_null() && desk("pa")["owner_viewer"].is_null());

    // Nor can B hand it over: its handback would make it the holder.
    let (status, refused) = reservation(&c, &b, "pa-4", json!({"op": "handoff"})).await;
    assert_eq!((status, refused["code"].as_str()), (409, Some("desk_busy")));

    // Free desk ends a chat's claim only (pa-4 has none now); a chat's grant cannot.
    let free = "/api/v2/desktops/pa-4/reservation";
    let (status, _) = send(&c.state, "DELETE", free, &[&b.header()], "").await;
    assert_eq!(status, 401);
    let (status, freed) = send(&c.state, "DELETE", free, &[&c.auth()], "").await;
    assert_eq!((status, freed["ended"].as_u64()), (200, Some(0)));
    assert_eq!(
        step(&c, &b, "pa-4").await.0,
        409,
        "the owner still views pa-4"
    );
    // End viewing: chats may take the desk again; once ended there is nothing left to end.
    let viewing = "/api/v2/desktops/pa-4/viewing";
    let (status, _) = send(&c.state, "DELETE", viewing, &[&b.header()], "").await;
    assert_eq!(status, 401);
    for ended in [true, false] {
        let (status, value) = send(&c.state, "DELETE", viewing, &[&c.auth()], "").await;
        assert_eq!(
            (status, value),
            (200, json!({"desk": "pa-4", "ended": ended}))
        );
    }
    assert_eq!(step(&c, &b, "pa-4").await.0, 201);
    c.finish().await;
}

/// What the host's idle stop reads: the latest lease of any chat, running or ended.
#[tokio::test]
async fn a_reservation_read_tells_when_the_desk_was_last_leased() {
    let (c, a, b) = setup(&["pa-3"]).await;
    let path = "/desktops/pa-3/reservation";
    let (_, never) = look(&c, &b, path).await;
    // Said, not left out: the idle stop treats a missing answer as unknown.
    assert_eq!(
        never.get("lease"),
        Some(&serde_json::Value::Null),
        "{never}"
    );
    let before = now_ms();
    let acquire = a.path("/desktops/pa-3/acquire");
    let (status, granted) = send(&c.state, "POST", &acquire, &[&a.header()], ACQUIRE).await;
    assert_eq!(status, 201);
    let (_, running) = look(&c, &b, path).await;
    assert_eq!(running["lease"]["active"], true);
    let release = json!({"fencing_token": granted["fencing_token"]}).to_string();
    let end = a.path("/desktops/pa-3/release");
    let (status, _) = send(&c.state, "POST", &end, &[&a.header()], &release).await;
    assert_eq!(status, 200);
    let (_, ended) = look(&c, &b, path).await;
    assert_eq!(ended["lease"]["active"], false);
    assert!(ended["lease"]["last_activity_ms"].as_i64().unwrap() >= before);
    c.finish().await;
}

#[tokio::test]
async fn a_chat_changes_only_its_own_reservation_and_sees_other_chats_by_name() {
    let (c, a, b) = setup(&["pa-3", "pa-4", "spare"]).await;
    let (status, reserved) =
        reservation(&c, &a, "pa-4", json!({"op": "reserve", "minutes": 45})).await;
    assert_eq!(
        (
            status,
            reserved["reservation"]["kind"].as_str(),
            reserved["reservation"]["mine"].as_bool()
        ),
        (200, Some("task"), Some(true)),
        "{reserved}"
    );
    let (status, seen) = look(&c, &b, "/desktops/pa-4/reservation?candidates=spare,pa-4").await;
    assert_eq!(
        (
            status,
            seen["verdict"].as_str(),
            seen["holder"]["chat"].as_str()
        ),
        (200, Some("desk_busy"), Some("chat-a"))
    );
    assert_eq!(seen["holder"]["mine"].as_bool(), Some(false));
    assert!(seen["holder"].get("conversation_id").is_none());
    assert_eq!(seen["free_desks"], json!(["spare"]));
    let (status, mine) = look(&c, &a, "/desktops/pa-4/reservation").await;
    assert_eq!(
        (status, mine["verdict"].as_str(), mine["free_desks"].clone()),
        (200, Some("allowed"), json!([]))
    );
    let (status, list) = look(&c, &b, "/desktop-reservations").await;
    assert_eq!(status, 200);
    assert_eq!(list["reservations"].as_array().unwrap().len(), 1);
    assert_eq!(list["reservations"][0]["chat"], "chat-a");
    assert!(!list.to_string().contains(&a.id.to_string()));
    // Another chat's claim is not B's to end; bad input is refused.
    let (status, value) = reservation(&c, &b, "pa-4", json!({"op": "unreserve"})).await;
    assert_eq!(
        (status, value["code"].as_str()),
        (409, Some("reservation_of_another_chat"))
    );
    // A system job's step (a sync on the chat's desk) is refused like any
    // step but leaves the chat no reservation.
    let path = a.path("/desktops/spare/acquire");
    let body = r#"{"ttl_ms":120000,"purpose":"google-password-sync","system_step":true}"#;
    let (status, granted) = send(&c.state, "POST", &path, &[&a.header()], body).await;
    assert_eq!(status, 201, "{granted}");
    let (_, seen) = look(&c, &a, "/desktops/spare/reservation").await;
    assert!(seen["reservation"].is_null(), "{seen}");
    let path = b.path("/desktops/pa-4/acquire");
    let body = r#"{"ttl_ms":120000,"system_step":true}"#;
    let (status, refused) = send(&c.state, "POST", &path, &[&b.header()], body).await;
    assert_eq!((status, refused["code"].as_str()), (409, Some("desk_busy")));
    c.finish().await;
}

#[tokio::test]
async fn malformed_reservation_requests_leave_the_existing_reservation_unchanged() {
    let (c, a, b) = setup(&["pa-4"]).await;
    let (status, _) = reservation(&c, &a, "pa-4", json!({"op": "reserve", "minutes": 45})).await;
    assert_eq!(status, 200);
    let path = "/desktops/pa-4/reservation";
    let (status, before) = look(&c, &a, path).await;
    assert_eq!(status, 200);
    assert_eq!(before["reservation"]["mine"], true);

    for body in [
        r#"{"op":"reserve","minutes":121}"#,
        r#"{"op":"steal"}"#,
        r#"{"op":"reserve","until_ms":1}"#,
        r#"{"op":"unreserve""#,
    ] {
        let (status, value) = send(&c.state, "POST", &a.path(path), &[&a.header()], body).await;
        assert_eq!(
            (status, value["code"].as_str()),
            (400, Some("invalid_input")),
            "{body}: {value}"
        );
    }
    for query in ["candidates=../x", "unknown=pa-4"] {
        let (status, value) = look(&c, &b, &format!("{path}?{query}")).await;
        assert_eq!(
            (status, value["code"].as_str()),
            (400, Some("invalid_input")),
            "{query}: {value}"
        );
    }
    // A grant never comes with owner credentials.
    let (status, _) = send(
        &c.state,
        "GET",
        &b.path(path),
        &[&b.header(), &c.auth()],
        "",
    )
    .await;
    assert_eq!(status, 401);
    let (status, after) = look(&c, &a, path).await;
    assert_eq!(status, 200);
    assert_eq!(after["reservation"], before["reservation"]);
    c.finish().await;
}
