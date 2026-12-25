use super::*;
use crate::conversation_resources_http::tests::{case, send, Case};
use crate::desktop_host::tests::{serve as serve_host, FakeHost};
use serde_json::json;

/// A host with these desks running.
pub(crate) async fn hosted(c: &mut Case, slugs: &[&str]) {
    let host = slugs
        .iter()
        .fold(FakeHost::default(), |h, slug| h.desk(slug, "active", 16001));
    c.state.desktop_host = serve_host(host).await.1;
}

#[tokio::test]
async fn a_worker_grant_acquires_heartbeats_and_releases_without_owner_authority() {
    let mut case = case().await;
    hosted(&mut case, &["sales-nav", "linkedin"]).await;
    let auth = case.auth();
    let (status, _) = send(
        &case.state,
        "PUT",
        &case.path("/desktop-binding"),
        &[&auth],
        r#"{"expected_revision":0,"v1_thread_id":"v1-parent","desktop_slugs":["sales-nav"]}"#,
    )
    .await;
    assert_eq!(status, 200);
    let (status, issued) = send(
        &case.state,
        "POST",
        &case.path("/desktop-binding/grant"),
        &[&auth],
        "",
    )
    .await;
    assert_eq!(status, 201);
    let grant = format!(
        "{DESKTOP_GRANT_HEADER}: {}",
        issued["grant"].as_str().unwrap()
    );
    // Not combined with owner credentials, and not owner authority.
    let list = case.path("/desktops");
    assert_eq!(
        send(&case.state, "GET", &list, &[&grant, &auth], "")
            .await
            .0,
        401
    );
    let settings = case.path("/settings");
    assert_eq!(
        send(&case.state, "GET", &settings, &[&grant], "").await.0,
        401
    );
    let call = |slug: &str, action: &str, body: String| {
        let (state, grant) = (case.state.clone(), grant.clone());
        let path = case.path(&format!("/desktops/{slug}/{action}"));
        async move { send(&state, "POST", &path, &[&grant], &body).await }
    };
    let acquire = || r#"{"ttl_ms":600000,"purpose":"sales navigator"}"#.to_owned();
    let (status, refused) = call("linkedin", "acquire", acquire()).await;
    assert_eq!(
        (status, refused["code"].as_str()),
        (409, Some("desktop_not_granted"))
    );
    let (status, granted) = call("sales-nav", "acquire", acquire()).await;
    assert_eq!(status, 201, "{granted}");
    let token = granted["fencing_token"].as_str().unwrap().to_owned();
    assert_eq!(
        (
            granted["lease"]["v1_thread_id"].as_str(),
            granted["lease"]["fencing_version"].as_i64()
        ),
        (Some("v1-parent"), Some(1))
    );
    let (status, held) = call("sales-nav", "acquire", acquire()).await;
    assert_eq!(
        (status, held["code"].as_str()),
        (409, Some("desktop_lease_held"))
    );
    // Listing never exposes the token.
    let (_, listed) = send(&case.state, "GET", &list, &[&grant], "").await;
    assert!(!listed.to_string().contains(&token));
    let wrong = json!({"fencing_token": "99999999-0000-4000-8000-000000000000"}).to_string();
    let (status, value) = call("sales-nav", "heartbeat", wrong).await;
    assert_eq!(
        (status, value["code"].as_str()),
        (409, Some("desktop_fence_rejected"))
    );
    let beat = json!({"fencing_token": token, "extend_ttl_ms": 900000}).to_string();
    let (status, value) = call("sales-nav", "heartbeat", beat).await;
    assert_eq!((status, value["state"].as_str()), (200, Some("active")));
    let release = json!({"fencing_token": token, "reason": "done"}).to_string();
    let (status, value) = call("sales-nav", "release", release).await;
    assert_eq!(
        (
            status,
            value["state"].as_str(),
            value["end_reason"].as_str()
        ),
        (200, Some("released"), Some("done"))
    );
    case.finish().await;
}

#[tokio::test]
async fn no_desk_is_leased_while_the_host_service_is_silent() {
    let mut case = case().await;
    hosted(&mut case, &[]).await;
    case.state = case
        .state
        .clone()
        .with_desktop_host(case.root.join("nobody-listens.sock"));
    let (status, value) = send(
        &case.state,
        "POST",
        &case.path("/desktops/sales-nav/acquire"),
        &[&case.auth()],
        r#"{"ttl_ms":600000}"#,
    )
    .await;
    assert_eq!(
        (status, value["code"].as_str()),
        (503, Some("desktop_inventory_unavailable"))
    );
    case.finish().await;
}

#[path = "desktop_sharing_http_tests.rs"]
mod sharing_tests;
