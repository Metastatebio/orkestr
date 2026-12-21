//! Core routes every conversation route the WhatsApp adapter may call. The
//! adapter tests keep the same contract equal to the adapter's allowlist.
use crate::timer_capabilities_http::tests::fixture;
use axum::body::{to_bytes, Body};
use axum::http::{header, Request};
use serde_json::Value;
use tower::ServiceExt;

const CONTRACT: &str =
    include_str!("../../../../tests/contracts/whatsapp/v1/adapter-core-routes.json");

async fn unauthenticated(state: &crate::AppState, method: &str, path: &str) -> (u16, Value) {
    let body = if method == "POST" {
        Body::from("{}")
    } else {
        Body::empty()
    };
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, "127.0.0.1:19882")
        .header(header::CONTENT_TYPE, "application/json")
        .body(body)
        .unwrap();
    let response = crate::router(state.clone()).oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn core_routes_every_adapter_conversation_route() {
    let case = fixture::running(false).await;
    let contract: Value = serde_json::from_str(CONTRACT).unwrap();
    let prefix = contract["prefix"]
        .as_str()
        .unwrap()
        .replace("{id}", &case.conversation.to_string());
    let sample = uuid::Uuid::new_v4().to_string();
    let routes = ["routes", "dynamic_routes"]
        .iter()
        .flat_map(|list| contract[list].as_array().unwrap().iter());
    let mut checked = 0;
    for route in routes {
        let method = route["method"].as_str().unwrap();
        let path = route["path"]
            .as_str()
            .unwrap()
            .replace("{uuid}", &sample)
            .replace("{key}", "sample-key");
        let path = format!("{prefix}{path}");
        let (status, value) = unauthenticated(&case.state, method, &path).await;
        // Unrouted paths reach the API fallback; a wrong method gets 405.
        let unrouted = status == 405 || (status == 404 && value["message"] == "Endpoint not found");
        assert!(!unrouted, "{method} {path}: {status} {value}");
        checked += 1;
    }
    assert!(checked > 30, "{checked}");
    case.finish().await;
}

#[tokio::test]
async fn adapter_query_strings_reach_the_same_core_routes() {
    let case = fixture::running(false).await;
    let contract: Value = serde_json::from_str(CONTRACT).unwrap();
    let prefix = contract["prefix"]
        .as_str()
        .unwrap()
        .replace("{id}", &case.conversation.to_string());
    for route in contract["query_strings"]["accepted"].as_array().unwrap() {
        let method = route["method"].as_str().unwrap();
        let bare = format!("{prefix}{}", route["path"].as_str().unwrap());
        let query = route["query"]
            .as_str()
            .unwrap()
            .replace("{uuid}", &case.conversation.to_string());
        let with_query = format!("{bare}?{query}");
        let (baseline, _) = unauthenticated(&case.state, method, &bare).await;
        let (status, body) = unauthenticated(&case.state, method, &with_query).await;
        assert_eq!(status, baseline, "{method} {with_query}: {body}");
        assert!(
            status != 405 && !(status == 404 && body["message"] == "Endpoint not found"),
            "{method} {with_query}: {status} {body}"
        );
    }
    case.finish().await;
}
