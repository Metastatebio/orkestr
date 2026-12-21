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

fn sample_route(route: &Value, prefix: &str, sample: &str) -> String {
    let path = route["path"]
        .as_str()
        .unwrap()
        .replace("{uuid}", sample)
        .replace("{key}", "sample-key");
    format!("{prefix}{path}")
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
        let path = sample_route(route, &prefix, &sample);
        let (status, value) = unauthenticated(&case.state, method, &path).await;
        // Unrouted paths reach the API fallback; a wrong method gets 405.
        let unrouted = status == 405 || (status == 404 && value["message"] == "Endpoint not found");
        assert!(!unrouted, "{method} {path}: {status} {value}");
        checked += 1;
    }
    assert!(checked > 30, "{checked}");
    let wrong_methods = contract["wrong_method_routes"].as_array().unwrap();
    assert!(!wrong_methods.is_empty());
    for route in wrong_methods {
        let method = route["method"].as_str().unwrap();
        let path = sample_route(route, &prefix, &sample);
        let (status, value) = unauthenticated(&case.state, method, &path).await;
        assert_eq!(status, 405, "{method} {path}: {value}");
    }
    case.finish().await;
}
