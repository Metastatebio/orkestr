use crate::*;
use axum::{
    extract::{Path, Query},
    http::HeaderValue,
    middleware::{self, Next},
    response::IntoResponse,
    Extension,
};
use orkestr_v2_contracts::capability::registry::REGISTRY_BODY_MAX;
use orkestr_v2_store_sqlite::capability_registry::read::{
    GrantCheck, Query as ReadQuery, ReadRequest, Route, DISPATCH_VERSION, TOKEN_HEADER,
};

fn routes() -> Router<AppState> {
    use Route::*;
    let collections = [
        ("/api/v2/capability-read/conversations", Conversations),
        ("/api/v2/capability-read/bindings", Bindings),
        ("/api/v2/capability-read/run-health", RunHealth),
        ("/api/v2/capability-read/deadline-cuts", DeadlineCuts),
        ("/api/v2/capability-read/windows", Windows),
        ("/api/v2/capability-read/window-queue", WindowQueue),
        ("/api/v2/capability-read/posts", Posts),
        ("/api/v2/capability-read/activity", Activity),
        ("/api/v2/capability-read/timers", Timers),
        ("/api/v2/capability-read/timer-pauses", TimerPauses),
    ];
    let chats = [
        ("/api/v2/capability-read/conversations/{id}", Conversation),
        ("/api/v2/capability-read/conversations/{id}/inputs", Inputs),
        (
            "/api/v2/capability-read/conversations/{id}/execution",
            Execution,
        ),
        (
            "/api/v2/capability-read/conversations/{id}/held-inputs",
            HeldInputs,
        ),
        (
            "/api/v2/capability-read/conversations/{id}/accepted-results",
            AcceptedResults,
        ),
        (
            "/api/v2/capability-read/conversations/{id}/handoff-status",
            HandoffStatus,
        ),
        (
            "/api/v2/capability-read/conversations/{id}/provider-policy",
            ProviderPolicy,
        ),
    ];
    let mut router = Router::new();
    for (path, route) in collections {
        router = router.route(path, get(collection).layer(Extension(route)));
    }
    for (path, route) in chats {
        router = router.route(path, get(chat).layer(Extension(route)));
    }
    router
        .route(
            "/api/v2/capability-read/conversations/{id}/messages/by-key/{request_key}",
            get(chat_selector).layer(Extension(Message)),
        )
        .route(
            "/api/v2/capability-read/conversations/{id}/payloads/{payload}",
            get(chat_selector).layer(Extension(ResultPayload)),
        )
        .route(
            "/api/v2/capability-read/timers/{namespace}",
            get(owner_selector).layer(Extension(Timer)),
        )
        .route(
            "/api/v2/capability-read/window-queue/{event}",
            get(owner_selector).layer(Extension(QueueEntry)),
        )
        .route(
            "/api/v2/capability-read/conversations/{id}/grant-check",
            post(grant_check),
        )
        .layer(DefaultBodyLimit::max(REGISTRY_BODY_MAX))
}

pub(crate) fn router() -> Router<AppState> {
    routes().layer(middleware::from_fn(guard))
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
pub(crate) struct RunnerPeer(pub bool);

#[cfg(target_os = "linux")]
pub(crate) fn private_router() -> Router<AppState> {
    routes()
        .merge(crate::app_links_http::effect_router())
        .route(
            "/internal/v1/capability-effects/deadline-continuation",
            post(continue_deadline).layer(DefaultBodyLimit::max(1024)),
        )
        .layer(middleware::from_fn(private_guard))
}

#[cfg(target_os = "linux")]
async fn continue_deadline(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<
        orkestr_v2_store_sqlite::capability_registry::read::deadline_effect::ContinuationRequest,
    >,
) -> Result<Response, Error> {
    let token = read_token(&headers)?;
    let receipt = state
        .store
        .continue_capability_deadline(token, request)
        .await
        .map_err(capability_registry_http::failure)?;
    Ok(Json(receipt).into_response())
}

#[cfg(target_os = "linux")]
async fn private_guard(request: axum::extract::Request, next: Next) -> Response {
    use axum::extract::ConnectInfo;
    let mut response = if matches!(
        request.extensions().get::<ConnectInfo<RunnerPeer>>(),
        Some(ConnectInfo(RunnerPeer(true)))
    ) {
        next.run(request).await
    } else {
        unauthorized().into_response()
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn guard(request: axum::extract::Request, next: Next) -> Response {
    let mut response = if request.headers().contains_key(TOKEN_HEADER) {
        let message = if DISPATCH_VERSION.is_none() {
            "Capability reads are not enabled until attested dispatch (W1-04b)"
        } else {
            "Capability reads require the attested local dispatch socket"
        };
        Error(
            StatusCode::SERVICE_UNAVAILABLE,
            "capability_read_dispatch_not_enabled",
            message,
        )
        .into_response()
    } else {
        next.run(request).await
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

pub(super) fn read_token(headers: &HeaderMap) -> Result<&str, Error> {
    if [header::AUTHORIZATION, header::COOKIE, header::ORIGIN]
        .iter()
        .any(|name| headers.contains_key(name))
        || headers.contains_key(AGENT_TIMER_GRANT_HEADER)
    {
        return Err(unauthorized());
    }
    let mut values = headers.get_all(TOKEN_HEADER).iter();
    let token = values
        .next()
        .and_then(|value| value.to_str().ok())
        .ok_or_else(unauthorized)?;
    if values.next().is_some() {
        return Err(unauthorized());
    }
    Ok(token)
}

async fn collection(
    State(state): State<AppState>,
    Extension(route): Extension<Route>,
    headers: HeaderMap,
    Query(query): Query<ReadQuery>,
) -> Result<Response, Error> {
    respond(
        &state,
        &headers,
        ReadRequest {
            route,
            query,
            chat: None,
            selector: None,
            grant: None,
        },
    )
    .await
}

async fn chat(
    State(state): State<AppState>,
    Extension(route): Extension<Route>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<ReadQuery>,
) -> Result<Response, Error> {
    respond(
        &state,
        &headers,
        ReadRequest {
            route,
            query,
            chat: Some(conversation_resources_http::conversation(&id)?),
            selector: None,
            grant: None,
        },
    )
    .await
}

async fn chat_selector(
    State(state): State<AppState>,
    Extension(route): Extension<Route>,
    headers: HeaderMap,
    Path((id, selector)): Path<(String, String)>,
    Query(query): Query<ReadQuery>,
) -> Result<Response, Error> {
    respond(
        &state,
        &headers,
        ReadRequest {
            route,
            query,
            chat: Some(conversation_resources_http::conversation(&id)?),
            selector: Some(selector),
            grant: None,
        },
    )
    .await
}

async fn owner_selector(
    State(state): State<AppState>,
    Extension(route): Extension<Route>,
    headers: HeaderMap,
    Path(selector): Path<String>,
    Query(query): Query<ReadQuery>,
) -> Result<Response, Error> {
    respond(
        &state,
        &headers,
        ReadRequest {
            route,
            query,
            chat: None,
            selector: Some(selector),
            grant: None,
        },
    )
    .await
}

async fn grant_check(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<ReadQuery>,
    input: Result<Json<GrantCheck>, axum::extract::rejection::JsonRejection>,
) -> Result<Response, Error> {
    let grant = capability_registry_http::body(input)?;
    respond(
        &state,
        &headers,
        ReadRequest {
            route: Route::GrantCheck,
            query,
            chat: Some(conversation_resources_http::conversation(&id)?),
            selector: None,
            grant: Some(grant),
        },
    )
    .await
}

async fn respond(
    state: &AppState,
    headers: &HeaderMap,
    request: ReadRequest,
) -> Result<Response, Error> {
    let token = read_token(headers)?;
    let value = state
        .store
        .capability_read(token, &request)
        .await
        .map_err(capability_registry_http::failure)?;
    Ok(Json(value).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn routes_require_read_tokens_and_set_no_store_on_refusals() {
        use axum::body::Body;
        use tower::ServiceExt;
        let mut lab = crate::conversation_resources_http::tests::case().await;
        lab.state.store = lab.state.store.with_capability_lock_operations(true);
        let app = crate::router(lab.state.clone());
        let chat = lab.conversation.clone();
        let routes = [
            ("GET", "conversations".into()),
            ("GET", format!("conversations/{chat}")),
            ("GET", "bindings?state=ready".into()),
            ("GET", "run-health".into()),
            ("GET", "deadline-cuts".into()),
            ("GET", "windows".into()),
            ("GET", "window-queue?after_position=0".into()),
            ("GET", format!("conversations/{chat}/inputs?human=true")),
            ("GET", "posts?author=operator".into()),
            ("GET", "activity".into()),
            (
                "GET",
                format!("conversations/{chat}/messages/by-key/synthetic"),
            ),
            ("GET", "timers?state=enabled".into()),
            ("GET", "timer-pauses?min_days=3".into()),
            ("POST", format!("conversations/{chat}/grant-check")),
            ("GET", format!("conversations/{chat}/provider-policy")),
            ("GET", format!("conversations/{chat}/execution")),
            ("GET", format!("conversations/{chat}/held-inputs")),
            ("GET", format!("conversations/{chat}/accepted-results")),
            ("GET", format!("conversations/{chat}/payloads/{chat}")),
            ("GET", format!("conversations/{chat}/handoff-status")),
            ("GET", format!("timers/{chat}")),
            ("GET", format!("window-queue/{chat}")),
        ];
        for (method, path) in routes {
            for (field, value, expected) in [
                (
                    header::AUTHORIZATION.as_str(),
                    format!("Bearer {}", lab.bearer),
                    StatusCode::UNAUTHORIZED,
                ),
                (
                    TOKEN_HEADER,
                    "0".repeat(64),
                    StatusCode::SERVICE_UNAVAILABLE,
                ),
            ] {
                let body = if method == "POST" {
                    Body::from(format!(
                        r#"{{"kind":"local-files","file_sha256":"{}"}}"#,
                        "0".repeat(64)
                    ))
                } else {
                    Body::empty()
                };
                let response = app
                    .clone()
                    .oneshot(
                        axum::http::Request::builder()
                            .method(method)
                            .uri(format!("/api/v2/capability-read/{path}"))
                            .header(header::HOST, "127.0.0.1:19882")
                            .header(header::CONTENT_TYPE, "application/json")
                            .header(field, value)
                            .body(body)
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), expected, "{method} {path}");
                assert_eq!(
                    response.headers().get(header::CACHE_CONTROL).unwrap(),
                    "no-store"
                );
                if field == TOKEN_HEADER {
                    let bytes = axum::body::to_bytes(response.into_body(), 4096)
                        .await
                        .unwrap();
                    let error: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                    assert_eq!(error["code"], "capability_read_dispatch_not_enabled");
                }
            }
        }
        drop(app);
        lab.state.store.close().await;
        std::fs::remove_dir_all(&lab.root).unwrap();
    }

    #[test]
    fn read_extractor_requires_a_single_unmixed_token() {
        let mut headers = HeaderMap::new();
        assert!(read_token(&headers).is_err());
        headers.insert(TOKEN_HEADER, HeaderValue::from_static("synthetic"));
        assert_eq!(read_token(&headers).ok(), Some("synthetic"));
        for name in [
            header::AUTHORIZATION,
            header::COOKIE,
            header::ORIGIN,
            header::HeaderName::from_static(AGENT_TIMER_GRANT_HEADER),
        ] {
            headers.insert(&name, HeaderValue::from_static("synthetic"));
            assert!(read_token(&headers).is_err());
            headers.remove(&name);
        }
        headers.append(TOKEN_HEADER, HeaderValue::from_static("duplicate"));
        assert!(read_token(&headers).is_err());
    }
}
