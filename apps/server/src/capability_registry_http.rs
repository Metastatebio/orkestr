use super::*;

mod github;
use axum::{
    extract::{rejection::JsonRejection, Path, Query},
    routing::put,
};
use orkestr_v2_contracts::capability::{registry::*, CapabilityId, PackageVersion};
use orkestr_v2_store_sqlite::{
    capability_registry::{CapabilityIssuers, RegistryViewer},
    ResourceError,
};
use serde::Deserialize;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Page {
    #[serde(default)]
    after: i64,
}

pub(crate) fn router() -> Router<AppState> {
    Router::new()
        .route(REGISTRY_PATH, get(directory).post(propose))
        .route(
            "/api/v2/capabilities/{id}/{version}/lifecycle",
            post(lifecycle),
        )
        .route("/api/v2/capabilities/{id}/{version}/audit", get(audit))
        .route(
            "/api/v2/capabilities/{id}/{version}/grants/{conversation}",
            put(grant),
        )
        .route(CHAT_REGISTRY_PATH, get(chat_status))
        .route(
            "/api/v2/capabilities/train/lifecycle",
            post(train_lifecycle),
        )
        .layer(DefaultBodyLimit::max(REGISTRY_BODY_MAX))
}

async fn owner_browser(state: &AppState, headers: &HeaderMap) -> Result<String, Error> {
    if headers.contains_key(AGENT_TIMER_GRANT_HEADER) {
        return Err(unauthorized());
    }
    browser::owner(state, headers).await?;
    // The Store rechecks password-session authority in the same transaction.
    browser::credential(headers)
}

fn failure(error: ResourceError) -> Error {
    match error {
        ResourceError::Unauthorized => unauthorized(),
        ResourceError::NotFound => Error(StatusCode::NOT_FOUND, "not_found", "Not found"),
        ResourceError::Invalid => Error(
            StatusCode::BAD_REQUEST,
            "capability_invalid",
            "Invalid capability request",
        ),
        ResourceError::Conflict(code) => Error(
            StatusCode::CONFLICT,
            code,
            "Capability precondition refused",
        ),
        ResourceError::Unavailable => Error(
            StatusCode::SERVICE_UNAVAILABLE,
            "store_unavailable",
            "Storage unavailable",
        ),
    }
}

fn body<T>(value: Result<Json<T>, JsonRejection>) -> Result<T, Error> {
    value.map(|Json(body)| body).map_err(|error| {
        Error(
            error.status(),
            "capability_invalid",
            "Invalid capability request",
        )
    })
}

fn reply(value: impl serde::Serialize) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Json(value)).into_response()
}

async fn directory(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(page): Query<Page>,
) -> Result<Response, Error> {
    let owner = owner_browser(&state, &headers).await?;
    Ok(reply(
        state
            .store
            .capability_registry(&owner, page.after)
            .await
            .map_err(failure)?,
    ))
}

async fn propose(
    State(state): State<AppState>,
    headers: HeaderMap,
    input: Result<Json<CapabilityProposal>, JsonRejection>,
) -> Result<Response, Error> {
    let owner = owner_browser(&state, &headers).await?;
    let proposal = body(input)?;
    let saved = state
        .store
        .propose_capability(&owner, &proposal)
        .await
        .map_err(failure)?;
    Ok((StatusCode::CREATED, reply(saved)).into_response())
}

async fn lifecycle(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, revision)): Path<(CapabilityId, PackageVersion)>,
    input: Result<Json<LifecycleAction>, JsonRejection>,
) -> Result<Response, Error> {
    let owner = owner_browser(&state, &headers).await?;
    let action = body(input)?;
    Ok(reply(
        state
            .store
            .change_capability_lifecycle(&owner, &id, &revision, &action)
            .await
            .map_err(failure)?,
    ))
}

impl AppState {
    /// Public verification keys supplied by trusted server startup.
    pub fn with_capability_issuers(mut self, config: &str) -> Result<Self, &'static str> {
        self.capability_issuers = Some(Arc::new(CapabilityIssuers::from_config(config)?));
        Ok(self)
    }

    pub async fn reconcile_capability_invocations(&self) {
        match self.store.reconcile_expired_capability_calls().await {
            Ok(_) | Err(ResourceError::Conflict("capability_maintenance")) => (),
            Err(_) => eprintln!("capability registry: invocation reconciliation failed"),
        }
    }
}

async fn train_lifecycle(
    State(state): State<AppState>,
    input: Result<Json<SignedCapabilityAction>, JsonRejection>,
) -> Result<Response, Error> {
    let issuers = state
        .capability_issuers
        .as_deref()
        .ok_or_else(unauthorized)?;
    let signed = body(input)?;
    Ok(reply(
        state
            .store
            .apply_capability_train_action(issuers, &signed, github::verify_review_source)
            .await
            .map_err(failure)?,
    ))
}

async fn grant(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, revision, conversation)): Path<(CapabilityId, PackageVersion, String)>,
    input: Result<Json<CapabilityGrantChange>, JsonRejection>,
) -> Result<Response, Error> {
    let owner = owner_browser(&state, &headers).await?;
    let conversation = crate::conversation_resources_http::conversation(&conversation)?;
    let change = body(input)?;
    Ok(reply(
        state
            .store
            .change_capability_grant(&owner, &id, &revision, &conversation, change)
            .await
            .map_err(failure)?,
    ))
}

async fn chat_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(page): Query<Page>,
) -> Result<Response, Error> {
    let conversation = crate::conversation_resources_http::conversation(&id)?;
    let credential;
    let viewer = if headers.contains_key(AGENT_TIMER_GRANT_HEADER) {
        credential = crate::agent_timers_http::grant(&headers)?;
        RegistryViewer::RunningAgent(&credential)
    } else {
        credential = owner_browser(&state, &headers).await?;
        RegistryViewer::OwnerBrowser(&credential)
    };
    Ok(reply(
        state
            .store
            .chat_capabilities(viewer, &conversation, page.after)
            .await
            .map_err(failure)?,
    ))
}

async fn audit(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, revision)): Path<(CapabilityId, PackageVersion)>,
    Query(page): Query<Page>,
) -> Result<Response, Error> {
    let owner = owner_browser(&state, &headers).await?;
    Ok(reply(
        state
            .store
            .capability_audit(&owner, &id, &revision, page.after)
            .await
            .map_err(failure)?,
    ))
}

#[cfg(test)]
mod tests;
