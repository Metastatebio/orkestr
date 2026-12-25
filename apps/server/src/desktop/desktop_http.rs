//! Conversation desktop leases, issued by Core. The owner binds a conversation to a thread and
//! issues a grant for its Workers.

// Lease routes accept the owner or the grant (header `x-orkestr-desktop-grant`, machine requests
// only). When the owner shares all desks with all chats, an acquire of any desk needs no slug in
// the binding. Each lease has its own fencing version and token, an expiry, and ends when nobody
// heartbeats it for the idle window. Desk reservations ([`crate::desktop_reservation_http`]) are
// checked before the lease is issued and again where it is recorded, so every grant caller
// honours them.
use crate::archived_history_http::owner_credential;
use crate::conversation_resources_http::{conversation, failure, invalid};
use crate::desktop_host::RECENT;
use crate::desktop_reservation_http::refusal;
use crate::*;
use axum::extract::{rejection::JsonRejection, Path};
use orkestr_v2_store_sqlite::{DesktopCaller, NewLease, ResourceError};

/// A lease nobody heartbeats for this long ends when the desk is next asked for.
const IDLE_RELEASE_MS: i64 = 15 * 60 * 1000;

pub(crate) fn router() -> Router<AppState> {
    let base = "/api/v2/conversations/{id}";
    Router::new()
        .route(&format!("{base}/desktop-binding"), get(binding).put(bind))
        .route(
            &format!("{base}/desktop-binding/grant"),
            post(issue).delete(revoke),
        )
        .route(&format!("{base}/desktops"), get(list))
        .route(&format!("{base}/desktops/{{slug}}/acquire"), post(acquire))
        .route(
            &format!("{base}/desktops/{{slug}}/heartbeat"),
            post(heartbeat),
        )
        .route(&format!("{base}/desktops/{{slug}}/release"), post(release))
        .route("/api/v2/desktops/{slug}/lease-check", post(lease_check))
}

pub(crate) enum Caller {
    Owner(OwnerId, String),
    Grant(String),
}
impl Caller {
    pub(crate) fn store(&self) -> DesktopCaller<'_> {
        match self {
            Self::Owner(owner, credential) => DesktopCaller::Owner { credential, owner },
            Self::Grant(grant) => DesktopCaller::Grant(grant),
        }
    }
}
pub(crate) async fn caller(state: &AppState, headers: &HeaderMap) -> Result<Caller, Error> {
    let mut grants = headers.get_all(DESKTOP_GRANT_HEADER).iter();
    let Some(grant) = grants.next() else {
        let (owner, credential) = owner_credential(state, headers).await?;
        return Ok(Caller::Owner(owner, credential));
    };
    if grants.next().is_some()
        || [header::COOKIE, header::AUTHORIZATION, header::ORIGIN]
            .iter()
            .any(|h| headers.contains_key(h))
    {
        return Err(unauthorized());
    }
    let grant = grant.to_str().map_err(|_| unauthorized())?;
    Ok(Caller::Grant(grant.to_owned()))
}
fn json<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, Error> {
    body.map(|Json(v)| v).map_err(|_| invalid())
}

async fn binding(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, Error> {
    let (owner, credential) = owner_credential(&state, &headers).await?;
    let value = state
        .store
        .desktop_binding(&credential, &owner, &conversation(&id)?)
        .await
        .map_err(failure)?;
    Ok(Json(value).into_response())
}

/// An empty slug list binds only the thread.
async fn bind(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    request: Result<Json<DesktopBindingRequest>, JsonRejection>,
) -> Result<Response, Error> {
    let (owner, credential) = owner_credential(&state, &headers).await?;
    let conversation = conversation(&id)?;
    let request = json(request)?;
    if !request.is_valid() {
        return Err(invalid());
    }
    let value = state
        .store
        .bind_desktops(&credential, &owner, &conversation, &request)
        .await
        .map_err(failure)?;
    Ok(Json(value).into_response())
}

async fn issue(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, Error> {
    let (owner, credential) = owner_credential(&state, &headers).await?;
    let value = state
        .store
        .issue_desktop_grant(&credential, &owner, &conversation(&id)?)
        .await
        .map_err(failure)?;
    Ok((StatusCode::CREATED, Json(value)).into_response())
}

async fn revoke(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, Error> {
    let (owner, credential) = owner_credential(&state, &headers).await?;
    let value = state
        .store
        .revoke_desktop_grant(&credential, &owner, &conversation(&id)?)
        .await
        .map_err(failure)?;
    Ok(Json(value).into_response())
}

async fn list(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, Error> {
    let caller = caller(&state, &headers).await?;
    let value = state
        .store
        .desktop_leases(caller.store(), &conversation(&id)?)
        .await
        .map_err(failure)?;
    Ok(Json(value).into_response())
}

async fn acquire(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, slug)): Path<(String, String)>,
    request: Result<Json<DesktopAcquireRequest>, JsonRejection>,
) -> Result<Response, Error> {
    let caller = caller(&state, &headers).await?;
    let conversation = conversation(&id)?;
    let request = json(request)?;
    if !request.is_valid() || !desktop_slug_valid(&slug) {
        return Err(invalid());
    }
    let (store, scope) = (&state.store, caller.store());
    state.desktop_host.desk(&slug, RECENT).await?;
    // Checks the caller's binding reaches the desk before it may end anyone's idle lease.
    store
        .release_idle_desktop_lease(scope, &conversation, &slug, idle_cutoff())
        .await
        .map_err(failure)?;
    let mut prepared = store
        .prepare_desktop_acquire(scope, &conversation, &slug)
        .await
        .map_err(failure)?;
    // A system job's step leaves the chat no task (desk reservations still refuse it).
    prepared.system_step = request.system_step;
    // A desk another chat holds between its steps, one handed to the owner or one the owner
    // is viewing.
    let reservation = store
        .desktop_reservation(scope, &conversation, &slug)
        .await
        .map_err(failure)?;
    if reservation.verdict != DeskVerdict::Allowed {
        return Ok(refusal(&state, scope, &conversation, reservation, &[]).await);
    }
    let lease = NewLease {
        lease_id: format!("core:{}", uuid::Uuid::new_v4().simple()),
        fencing_token: browser::session_token(),
    };
    let _settled = state.desktop_host.settle(&slug).await;
    match store
        .record_desktop_acquired(
            scope,
            &conversation,
            &prepared,
            &slug,
            &lease,
            request.ttl_ms,
        )
        .await
    {
        Ok(granted) => Ok((StatusCode::CREATED, Json(granted)).into_response()),
        // Reserved or handed over since the check above.
        Err(ResourceError::Conflict(code @ ("desk_busy" | "desk_handed_to_owner"))) => {
            match store.desktop_reservation(scope, &conversation, &slug).await {
                Ok(reservation) if reservation.verdict != DeskVerdict::Allowed => {
                    Ok(refusal(&state, scope, &conversation, reservation, &[]).await)
                }
                _ => Err(failure(ResourceError::Conflict(code))),
            }
        }
        Err(error) => Err(failure(error)),
    }
}

/// A lease last heartbeated before this is idle.
pub(crate) fn idle_cutoff() -> i64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    now.saturating_sub(IDLE_RELEASE_MS)
}

fn lease_lost(error: ResourceError) -> Error {
    match error {
        ResourceError::Conflict("desktop_lease_lost") => Error(
            StatusCode::CONFLICT,
            "desktop_lease_lost",
            "Desktop lease is no longer held",
        ),
        other => failure(other),
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct LeaseCheck {
    fencing_token: String,
    #[serde(default)]
    fencing_version: Option<i64>,
}

/// Whether a live lease on the desk holds this token: for a held desk tool's child, which
/// has the token but no grant (it starts a stopped desk only under its own lease). The token is
/// the only credential accepted here; no cookie, bearer, grant or Origin.
async fn lease_check(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    request: Result<Json<LeaseCheck>, JsonRejection>,
) -> Result<Response, Error> {
    crate::machine_request(&headers)?;
    if [header::COOKIE, header::AUTHORIZATION]
        .iter()
        .any(|h| headers.contains_key(h))
        || headers.contains_key(DESKTOP_GRANT_HEADER)
    {
        return Err(unauthorized());
    }
    let request = json(request)?;
    if !desktop_slug_valid(&slug) || !fencing_token_valid(&request.fencing_token) {
        return Err(invalid());
    }
    let not_live = || {
        Error(
            StatusCode::NOT_FOUND,
            "desktop_lease_not_live",
            "No live lease on this desk holds that token",
        )
    };
    let lease = state
        .store
        .desktop_lease_by_token(&slug, &request.fencing_token, idle_cutoff())
        .await
        .map_err(|_| not_live())?;
    if request
        .fencing_version
        .is_some_and(|v| v != lease.fencing_version)
    {
        return Err(not_live());
    }
    Ok(Json(serde_json::json!({"live": true, "desktop_slug": slug,
        "fencing_version": lease.fencing_version, "expires_at": lease.expires_at}))
    .into_response())
}

async fn heartbeat(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, slug)): Path<(String, String)>,
    request: Result<Json<DesktopHeartbeatRequest>, JsonRejection>,
) -> Result<Response, Error> {
    let caller = caller(&state, &headers).await?;
    let conversation = conversation(&id)?;
    let request = json(request)?;
    if !request.is_valid() {
        return Err(invalid());
    }
    let store = &state.store;
    let token = request.fencing_token.as_str();
    let fence = store
        .desktop_fence(caller.store(), &conversation, &slug, token)
        .await
        .map_err(failure)?;
    let view = store
        .desktop_heartbeat(
            caller.store(),
            &conversation,
            &fence,
            idle_cutoff(),
            request.extend_ttl_ms,
        )
        .await
        .map_err(lease_lost)?;
    Ok(Json(view).into_response())
}

async fn release(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, slug)): Path<(String, String)>,
    request: Result<Json<DesktopReleaseRequest>, JsonRejection>,
) -> Result<Response, Error> {
    let caller = caller(&state, &headers).await?;
    let conversation = conversation(&id)?;
    let request = json(request)?;
    if !request.is_valid() {
        return Err(invalid());
    }
    let store = &state.store;
    let token = request.fencing_token.as_str();
    let fence = store
        .desktop_fence(caller.store(), &conversation, &slug, token)
        .await
        .map_err(failure)?;
    let reason = request.reason.as_deref().unwrap_or("released");
    let view = store
        .end_desktop_lease(
            caller.store(),
            &conversation,
            &fence,
            DesktopLeaseState::Released,
            reason,
        )
        .await
        .map_err(failure)?;
    Ok(Json(view).into_response())
}

#[cfg(test)]
#[path = "desktop_http_tests.rs"]
pub(crate) mod tests;
