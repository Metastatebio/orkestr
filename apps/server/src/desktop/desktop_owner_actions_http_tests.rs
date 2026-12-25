use super::*;
use crate::conversation_resources_http::tests::{case, send, Case};
use crate::desktop_host::tests::{serve as serve_host, FakeHost};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::{Arc as StdArc, Mutex as StdMutex};

const STOP_FREE: &str = r#"{"expected_lease_state":"unreserved"}"#;

/// The owner's chat, bound to a running `desk-a`.
async fn setup() -> (Case, StdArc<StdMutex<FakeHost>>) {
    let mut c = case().await;
    let (host, client) = serve_host(FakeHost::default().desk("desk-a", "active", 16001)).await;
    c.state.desktop_host = client;
    let (status, _) = send(
        &c.state,
        "PUT",
        &c.path("/desktop-binding"),
        &[&c.auth()],
        r#"{"expected_revision":0,"v1_thread_id":"thread-a","desktop_slugs":["desk-a"]}"#,
    )
    .await;
    assert_eq!(status, 200);
    (c, host)
}

/// The chat takes the desk; the name the owner sees as its holder.
async fn reserve(c: &Case) -> String {
    let path = c.path("/desktops/desk-a/acquire");
    let body = r#"{"ttl_ms":600000}"#;
    let (status, value) = send(&c.state, "POST", &path, &[&c.auth()], body).await;
    assert_eq!(status, 201, "{value}");
    let (_, list) = send(&c.state, "GET", "/api/v2/desktops", &[&c.auth()], "").await;
    let desk = &list["resources"][0];
    assert_eq!(desk["lease_state"], "reserved", "{list}");
    assert!(desk["expires_at"].as_str().is_some());
    desk["holder"].as_str().unwrap().to_owned()
}

fn actions(host: &StdArc<StdMutex<FakeHost>>) -> Vec<String> {
    host.lock().unwrap().actions.clone()
}

/// The owner's browser session: cookie, same origin and CSRF token.
fn browser(c: &Case) -> [String; 3] {
    [
        format!("Cookie: orkestr_v2_session={}", c.cookie),
        "Origin: http://127.0.0.1:19882".into(),
        format!(
            "x-orkestr-csrf: {:x}",
            Sha256::digest(format!("orkestr-v2-browser-csrf-v1:{}", c.cookie).as_bytes())
        ),
    ]
}

async fn post(c: &Case, path: &str, headers: &[String], body: &str) -> (u16, Value) {
    let headers: Vec<&str> = headers.iter().map(String::as_str).collect();
    send(&c.state, "POST", path, &headers, body).await
}

async fn stop_with(c: &Case, body: &str) -> (u16, Value) {
    post(c, "/api/v2/desktops/desk-a/stop", &browser(c), body).await
}

mod request_validation {
    use super::*;

    #[tokio::test]
    async fn only_the_owner_browser_with_csrf_acts() {
        let (c, host) = setup().await;
        let routes = [
            ("/api/v2/desktops/desk-a/start", "{}"),
            ("/api/v2/desktops/desk-a/stop", STOP_FREE),
            ("/api/v2/desktops/desk-a/link", "{}"),
        ];
        let [cookie, origin, csrf] = browser(&c);
        for (path, body) in routes {
            let (status, _) = post(&c, path, &[], body).await;
            assert_eq!(status, 401, "{path} without a credential");
            // A valid owner Bearer is how service credentials authenticate.
            let (status, _) = post(&c, path, &[c.auth()], body).await;
            assert_eq!(status, 401, "{path} with a Bearer credential");
            let (status, value) = post(&c, path, &[cookie.clone(), origin.clone()], body).await;
            assert_eq!(
                (status, value["code"].as_str()),
                (403, Some("csrf_rejected")),
                "{path} without CSRF"
            );
            let foreign = "Origin: https://other.example.test".to_string();
            let (status, _) = post(&c, path, &[cookie.clone(), foreign, csrf.clone()], body).await;
            assert_eq!(status, 403, "{path} from another origin");
        }
        assert_eq!(host.lock().unwrap().lists, 0);
        assert!(actions(&host).is_empty());
        c.finish().await;
    }

    #[tokio::test]
    async fn unknown_desks_and_extra_fields_change_nothing() {
        let (c, host) = setup().await;
        let headers = browser(&c);
        for (path, body, expected) in [
            ("/api/v2/desktops/UPPER/stop", STOP_FREE, 404),
            ("/api/v2/desktops/desk-b/link", "{}", 404),
            ("/api/v2/desktops/desk-a/start", r#"{"force":true}"#, 400),
            (
                "/api/v2/desktops/desk-a/link",
                r#"{"threadId":"other"}"#,
                400,
            ),
            (
                "/api/v2/desktops/desk-a/stop",
                r#"{"expected_lease_state":"unreserved","force":true}"#,
                400,
            ),
        ] {
            let (status, _) = post(&c, path, &headers, body).await;
            assert_eq!(status, expected, "{path} {body}");
        }
        assert!(actions(&host).is_empty());
        c.finish().await;
    }
}

#[tokio::test]
async fn a_free_desk_stops_and_starts_and_only_in_the_state_that_allows_it() {
    let (c, host) = setup().await;
    let start = "/api/v2/desktops/desk-a/start";
    let (status, value) = post(&c, start, &browser(&c), "{}").await;
    assert_eq!(
        (status, value["code"].as_str()),
        (409, Some("desktop_start_not_applicable"))
    );
    let (status, value) = stop_with(&c, STOP_FREE).await;
    assert_eq!(
        (status, value),
        (
            200,
            json!({"stopped": true, "state": "inactive",
                "reservation_after_verified": true, "interrupted_holder": null})
        )
    );
    let (status, value) = stop_with(&c, STOP_FREE).await;
    assert_eq!(
        (status, value["code"].as_str()),
        (409, Some("desktop_stop_not_applicable"))
    );
    let (status, value) = post(&c, start, &browser(&c), "{}").await;
    assert_eq!((status, value["state"].as_str()), (200, Some("active")));
    assert_eq!(actions(&host), ["stop desk-a", "start desk-a"]);
    // A runtime the host cannot name needs the confirmation too.
    host.lock().unwrap().desks[0]["state"] = json!("unknown");
    let (status, value) = stop_with(&c, STOP_FREE).await;
    assert_eq!(
        (status, value["code"].as_str()),
        (409, Some("desktop_stop_confirmation_required"))
    );
    c.finish().await;
}

#[tokio::test]
async fn a_reserved_desk_stops_only_with_a_confirmation_naming_its_current_holder() {
    let (c, host) = setup().await;
    let holder = reserve(&c).await;
    let body = |holder: &str, confirm: bool| {
        json!({"expected_lease_state": "reserved", "expected_holder": holder,
            "confirm_interruption": confirm})
        .to_string()
    };
    for (body, code) in [
        (STOP_FREE.to_owned(), "desktop_reservation_changed"),
        (body(&holder, false), "desktop_stop_confirmation_required"),
        (body("Another chat", true), "desktop_reservation_changed"),
    ] {
        let (status, value) = stop_with(&c, &body).await;
        assert_eq!(
            (status, value["code"].as_str()),
            (409, Some(code)),
            "{body}"
        );
    }
    assert!(actions(&host).is_empty());
    let (status, value) = stop_with(&c, &body(&holder, true)).await;
    assert_eq!(status, 200, "{value}");
    // The confirmed holder is no surprise.
    assert_eq!(value["interrupted_holder"], Value::Null);
    assert_eq!(actions(&host), ["stop desk-a"]);
    c.finish().await;
}

#[tokio::test]
async fn a_lease_taken_while_a_stop_waits_keeps_the_desk_running() {
    let (c, host) = setup().await;
    // Something settles the desk: first the chat, then the owner's stop wait for it.
    let settled = c.state.desktop_host.settle("desk-a").await;
    let (state, path, auth) = (
        c.state.clone(),
        c.path("/desktops/desk-a/acquire"),
        c.auth(),
    );
    let acquire =
        tokio::spawn(
            async move { send(&state, "POST", &path, &[&auth], r#"{"ttl_ms":60000}"#).await },
        );
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(!acquire.is_finished());
    let (stopped, ()) = tokio::join!(stop_with(&c, STOP_FREE), async {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        drop(settled);
    });
    assert_eq!(acquire.await.unwrap().0, 201);
    assert_eq!(
        (stopped.0, stopped.1["code"].as_str()),
        (409, Some("desktop_reservation_changed"))
    );
    assert!(actions(&host).is_empty());
    c.finish().await;
}

#[test]
fn a_holder_that_appears_during_the_stop_is_reported() {
    let desk = |holder: Option<&str>| DesktopResource {
        slug: "desk-a".into(),
        label: "Desk A".into(),
        state: "active".into(),
        lease_state: "unreserved".into(),
        holder: holder.map(str::to_owned),
        expires_at: None,
        reservation: None,
        owner_viewer: None,
    };
    for (before, after, reported) in [
        (None, Some("Chat two"), Some("Chat two")),
        (Some("Chat one"), Some("Chat one"), None),
        (Some("Chat one"), None, None),
    ] {
        assert_eq!(
            interrupted_holder(&desk(before), &desk(after)).as_deref(),
            reported
        );
    }
}

#[tokio::test]
async fn a_link_is_the_owners_own_view_and_keeps_chats_off_a_free_stop() {
    let (c, host) = setup().await;
    let (status, value) = post(&c, "/api/v2/desktops/desk-a/link", &browser(&c), "{}").await;
    assert_eq!(status, 200, "{value}");
    assert_eq!(value["url"], crate::desktop_proxy_http::view_url("desk-a"));
    assert_eq!(value["viewer_recorded"], true);
    let (status, value) = stop_with(&c, STOP_FREE).await;
    assert_eq!(
        (status, value["code"].as_str()),
        (409, Some("desktop_stop_confirmation_required"))
    );
    assert!(actions(&host).is_empty());
    c.finish().await;
}
