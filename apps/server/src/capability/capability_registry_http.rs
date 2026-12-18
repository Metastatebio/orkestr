use crate::*;

#[cfg(target_os = "linux")]
mod dispatch;
mod github;
mod records;
use axum::{
    extract::{rejection::JsonRejection, ConnectInfo, Path, Query},
    routing::put,
    Extension,
};
use orkestr_v2_contracts::capability::{registry::*, view::*, CapabilityId, PackageVersion};
use orkestr_v2_store_sqlite::{capability_registry::RegistryViewer, ResourceError};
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
        .merge(chat_routes())
        .route(
            "/api/v2/capabilities/train/lifecycle",
            post(train_lifecycle),
        )
        .layer(DefaultBodyLimit::max(REGISTRY_BODY_MAX))
}

async fn owner_browser(state: &AppState, headers: &HeaderMap) -> Result<String, Error> {
    Ok(browser_session(state, headers).await?.1)
}

async fn browser_session(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<(OwnerId, String), Error> {
    if headers.contains_key(AGENT_TIMER_GRANT_HEADER) {
        return Err(unauthorized());
    }
    let owner = browser::owner(state, headers).await?;
    // The Store checks the exact session and its authority in the read transaction.
    Ok((owner, browser::credential(headers)?))
}

pub(crate) fn failure(error: ResourceError) -> Error {
    match error {
        ResourceError::Unauthorized => unauthorized(),
        ResourceError::NotFound => Error(StatusCode::NOT_FOUND, "not_found", "Not found"),
        ResourceError::Invalid => Error(
            StatusCode::BAD_REQUEST,
            "capability_invalid",
            "Invalid capability request",
        ),
        ResourceError::Conflict("capability_lock_operations_disabled") => Error(
            StatusCode::CONFLICT,
            "capability_lock_operations_disabled",
            "Capability lock operations not enabled (wave 2)",
        ),
        ResourceError::Conflict("capability_event_producer_unregistered") => Error(
            StatusCode::CONFLICT,
            "capability_event_producer_unregistered",
            "A hook subscription has no registered Core event producer",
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

pub(crate) fn body<T>(value: Result<Json<T>, JsonRejection>) -> Result<T, Error> {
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
    let signed = body(input)?;
    let request: CapabilityTrainAction =
        serde_json::from_str(&signed.payload).map_err(|_| failure(ResourceError::Invalid))?;
    state
        .store
        .check_capability_action(&request.action)
        .map_err(failure)?;
    let records = records::host_records().map_err(failure)?;
    let issuers = records.issuers().map_err(failure)?;
    Ok(reply(
        state
            .store
            .apply_capability_train_action(
                &issuers,
                &signed,
                github::verify_review_source,
                |action, replacing| records.verify(action, replacing),
                || records.guard_issuer_epoch(&issuers),
            )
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

#[derive(Clone, Copy)]
struct BrokerPeer(bool);

type DiscoveryPeer = Option<Extension<ConnectInfo<BrokerPeer>>>;

enum ChatPrincipal {
    Browser(String),
    Agent(String),
}

impl ChatPrincipal {
    async fn authenticate(
        state: &AppState,
        headers: &HeaderMap,
        peer: DiscoveryPeer,
    ) -> Result<Self, Error> {
        match peer {
            Some(Extension(ConnectInfo(BrokerPeer(true)))) => {
                Ok(Self::Agent(crate::agent_timers_http::grant(headers)?))
            }
            Some(_) => Err(unauthorized()),
            None => Ok(Self::Browser(owner_browser(state, headers).await?)),
        }
    }

    fn viewer(&self) -> RegistryViewer<'_> {
        match self {
            Self::Browser(credential) => RegistryViewer::OwnerBrowser(credential),
            Self::Agent(grant) => RegistryViewer::RunningAgent(grant),
        }
    }
}

fn chat_routes() -> Router<AppState> {
    Router::new()
        .route(CHAT_REGISTRY_PATH, get(chat_status))
        .route(CHAT_VIEW_PATH, get(chat_view))
        .route(CHAT_CAPS_PATH, get(chat_caps))
}

async fn chat_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    peer: DiscoveryPeer,
    Path(id): Path<String>,
    Query(page): Query<Page>,
) -> Result<Response, Error> {
    let principal = ChatPrincipal::authenticate(&state, &headers, peer).await?;
    let conversation = crate::conversation_resources_http::conversation(&id)?;
    Ok(reply(
        state
            .store
            .chat_capabilities(principal.viewer(), &conversation, page.after)
            .await
            .map_err(failure)?,
    ))
}

async fn chat_view(
    State(state): State<AppState>,
    headers: HeaderMap,
    peer: DiscoveryPeer,
    Path(id): Path<String>,
    Query(page): Query<Page>,
) -> Result<Response, Error> {
    let principal = ChatPrincipal::authenticate(&state, &headers, peer).await?;
    let conversation = crate::conversation_resources_http::conversation(&id)?;
    Ok(reply(
        state
            .store
            .chat_capability_view(principal.viewer(), &conversation, page.after)
            .await
            .map_err(failure)?,
    ))
}

async fn chat_caps(
    State(state): State<AppState>,
    headers: HeaderMap,
    peer: DiscoveryPeer,
    Path(id): Path<String>,
) -> Result<Response, Error> {
    if peer.is_none() {
        let (owner, credential) = browser_session(&state, &headers).await?;
        let conversation = crate::conversation_resources_http::conversation(&id)?;
        return Ok(reply(
            state
                .store
                .chat_caps_for_session(&credential, &owner, &conversation)
                .await
                .map_err(failure)?,
        ));
    }
    let principal = ChatPrincipal::authenticate(&state, &headers, peer).await?;
    let conversation = crate::conversation_resources_http::conversation(&id)?;
    let page = state
        .store
        .chat_capability_view(principal.viewer(), &conversation, 0)
        .await
        .map_err(failure)?;
    Ok(reply(page.caps_reply()))
}

#[cfg(target_os = "linux")]
mod broker_socket;

#[cfg(target_os = "linux")]
pub use broker_socket::serve_gateway_discovery;

pub(crate) fn selected_dispatch_version() -> Option<u32> {
    let selected = std::env::var("ORKESTR_V2_CAPABILITY_DISPATCH_VERSION")
        .ok()?
        .parse::<u32>()
        .ok()?;
    let supported = orkestr_v2_store_sqlite::capability_registry::read::DISPATCH_VERSION?;
    (selected == supported
        && std::env::var("ORKESTR_V2_CAPABILITY_GATEWAY_ENABLED").as_deref() == Ok("1"))
    .then_some(supported)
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
