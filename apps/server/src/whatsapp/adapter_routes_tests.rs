//! Core routes every conversation route the WhatsApp adapter may call. The
//! adapter tests keep the same contract equal to the adapter's allowlist.
use crate::conversation_resources_http::tests::{case, send};
use crate::timer::running_turn_fixture as fixture;
use axum::body::{to_bytes, Body};
use axum::http::{header, Request};
use serde_json::Value;
use tower::ServiceExt;

const CONTRACT: &str =
    include_str!("../../../../checks/tests/contracts/whatsapp/v1/adapter-core-routes.json");

#[tokio::test]
async fn core_refuses_malformed_adapter_post_bodies() {
    use crate::conversation_resources_http::tests::{case, send};

    let case = case().await;
    let contract: Value = serde_json::from_str(CONTRACT).unwrap();
    let malformed = contract["malformed_bodies"].as_array().unwrap();
    assert!(!malformed.is_empty());
    let auth = case.auth();
    for row in malformed {
        let path = case.path(row["path"].as_str().unwrap());
        let (status, error) = send(
            &case.state,
            "POST",
            &path,
            &[&auth],
            row["body"].as_str().unwrap(),
        )
        .await;
        assert_eq!(
            (status, error["code"].as_str()),
            (400, Some("invalid_input")),
            "{}: {error}",
            row["name"]
        );
    }
    case.finish().await;
}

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
    let case = fixture::running().await;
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
        let unrouted = matches!(status, 405 | 410)
            || (status == 404 && value["message"] == "Endpoint not found");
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

#[tokio::test]
async fn adapter_query_strings_have_the_documented_core_outcomes() {
    let case = case().await;
    let (status, body) = send(
        &case.state,
        "PUT",
        &case.path("/settings?include_goal_footer=true"),
        &[&case.auth()],
        r#"{"expected_revision":0,"provider":"codex","honor_no_reply":true,"goal_footer":true}"#,
    )
    .await;
    assert_eq!((status, body["goal_footer"].as_bool()), (200, Some(true)));

    let contract: Value = serde_json::from_str(CONTRACT).unwrap();
    let sample = uuid::Uuid::new_v4().to_string();
    for kind in ["accepted", "core_refused", "core_ignores"] {
        for route in contract["query_strings"][kind].as_array().unwrap() {
            let resource = route["path"].as_str().unwrap();
            let query = route["query"].as_str().unwrap().replace("{uuid}", &sample);
            let path = case.path(&format!("{resource}?{query}"));
            let request = Request::builder()
                .method(route["method"].as_str().unwrap())
                .uri(&path)
                .header(header::HOST, "127.0.0.1:19882")
                .header(
                    header::COOKIE,
                    format!("orkestr_v2_session={}", case.cookie),
                )
                .body(Body::empty())
                .unwrap();
            let response = crate::router(case.state.clone())
                .oneshot(request)
                .await
                .unwrap();
            assert_eq!(
                u64::from(response.status().as_u16()),
                route["core_status"].as_u64().unwrap_or(200),
                "{kind} {path}",
            );
            if resource == "/events" {
                assert_eq!(
                    response.headers()[header::CONTENT_TYPE],
                    "text/event-stream"
                );
                continue;
            }
            let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
            let value: Value = serde_json::from_slice(&bytes).unwrap();
            if let Some(fields) = route["core_fields"].as_object() {
                for (field, expected) in fields {
                    assert_eq!(value.get(field), Some(expected), "{kind} {path}: {field}");
                }
            }
            if let Some(fields) = route["core_omits"].as_array() {
                for field in fields {
                    assert!(
                        value.get(field.as_str().unwrap()).is_none(),
                        "{kind} {path}: {value}"
                    );
                }
            }
            if query == "include_default_model=true" {
                assert_eq!(
                    value["default_model"],
                    orkestr_v2_store_sqlite::codex_default_model()
                );
            }
        }
    }
    case.finish().await;
}
