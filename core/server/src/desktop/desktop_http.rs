//! Conversation desktop leases, issued by Core for desks the host routes to Core and brokered by
//! the older runtime for the others. The owner binds a conversation to a thread and issues a
//! grant for its Workers.

// Which authority answers an acquire is the host's per-desk switch
// ([`crate::desktop_authority`]). Core issues the lease itself for a Core desk: its own fencing
// version and token, expiry, and idle release of a lease nobody heartbeats. Heartbeat and
// release follow the lease row, so a held lease keeps working while the switch moves.
//
// Brokered leases: the owner binds a conversation to
// one older-runtime thread and slugs and issues a conversation desktop grant for that
// conversation's Workers. Lease routes accept the owner or the grant (header
// `x-orkestr-desktop-grant`, machine requests only). When the owner shares all desks with all
// chats, an acquire of any desk needs no slug in the binding and no per-thread grant; the
// older runtime still decides the lease under its own access policy and stays the fencing
// authority. Desk reservations ([`crate::desktop_reservation_http`]) are checked before it is
// asked and again where the lease is recorded, so every grant caller honours them.
use crate::archived_history_http::owner_credential;
use crate::conversation_resources_http::{conversation, failure, invalid};
use crate::desktop_authority::{core_lease, Authority, CORE_LEASE_PREFIX, IDLE_RELEASE_MS};
use crate::desktop_broker::BrokerError;
use crate::desktop_reservation_http::refusal;
use crate::*;
use axum::extract::{rejection::JsonRejection, Path};
use orkestr_v2_store_sqlite::{CoreLease, DesktopCaller, ResourceError};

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
        .route("/api/v2/desktop-fences", get(fences))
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
fn broker(state: &AppState) -> Result<&desktop_broker::Broker, Error> {
    state.desktop_broker.as_deref().ok_or(Error(
        StatusCode::SERVICE_UNAVAILABLE,
        "desktop_broker_unconfigured",
        "Desktop broker is not configured",
    ))
}
fn broker_failure(error: BrokerError) -> Error {
    match error {
        BrokerError::Leased => Error(
            StatusCode::CONFLICT,
            "desktop_leased",
            "Desktop is leased by another holder",
        ),
        BrokerError::Lost => Error(
            StatusCode::CONFLICT,
            "desktop_lease_lost",
            "Desktop lease is no longer held",
        ),
        BrokerError::Denied => Error(
            StatusCode::FORBIDDEN,
            "desktop_denied_by_v1",
            "V1 denied the desktop",
        ),
        BrokerError::Unavailable => Error(
            StatusCode::SERVICE_UNAVAILABLE,
            "desktop_broker_unavailable",
            "Desktop broker unavailable",
        ),
    }
}
fn not_granted() -> Error {
    Error(
        StatusCode::FORBIDDEN,
        "desktop_not_granted_by_v1",
        "V1 does not grant this desktop to the bound thread",
    )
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

/// When V1 is reachable, the V1 thread must exist and every bound slug must
/// be granted to it. An empty slug list binds only the thread.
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
    if let Some(broker) = state.desktop_broker.as_deref() {
        let granted = broker
            .granted_slugs(&request.v1_thread_id)
            .await
            .map_err(broker_failure)?;
        if request.desktop_slugs.iter().any(|s| !granted.contains(s)) {
            return Err(not_granted());
        }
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
    let authority = state.desk_routing.authority(&slug).map_err(|e| e.error())?;
    if let Authority::Core {
        revision,
        idle_release_ms,
        fence_floor,
        ..
    } = authority
    {
        return core_acquire(
            &state,
            &caller,
            &conversation,
            &slug,
            &request,
            CoreIssue {
                revision,
                idle_release_ms,
                fence_floor,
            },
        )
        .await;
    }
    let broker = broker(&state)?;
    let store = &state.store;
    let mut prepared = match store
        .prepare_desktop_acquire(caller.store(), &conversation, &slug)
        .await
    {
        Err(ResourceError::Conflict("desktop_lease_held")) => {
            end_row_v1_no_longer_holds(store, broker, &caller, &conversation, &slug).await?;
            store
                .prepare_desktop_acquire(caller.store(), &conversation, &slug)
                .await
                .map_err(failure)?
        }
        prepared => prepared.map_err(failure)?,
    };
    // A system job's step leaves the chat no task (desk reservations still refuse it).
    prepared.system_step = request.system_step;
    // A desk another chat holds between its steps, one handed to the owner or
    // one the owner is viewing: refused before V1 is asked.
    let reservation = store
        .desktop_reservation(caller.store(), &conversation, &slug)
        .await
        .map_err(failure)?;
    if reservation.verdict != DeskVerdict::Allowed {
        return Ok(refusal(&state, caller.store(), &conversation, reservation, &[]).await);
    }
    let thread = prepared.v1_thread_id.clone();
    if !prepared.shared
        && !broker
            .granted_slugs(&thread)
            .await
            .map_err(broker_failure)?
            .contains(&slug)
    {
        return Err(not_granted());
    }
    let id = conversation.to_string();
    let grant = broker
        .acquire(
            &thread,
            &slug,
            request.ttl_ms,
            request.purpose.as_deref(),
            &id,
        )
        .await
        .map_err(broker_failure)?;
    match store
        .record_desktop_acquired(
            caller.store(),
            &conversation,
            &prepared,
            &slug,
            &grant,
            request.ttl_ms,
        )
        .await
    {
        Ok(granted) => Ok((StatusCode::CREATED, Json(granted)).into_response()),
        Err(error) => {
            // Never keep a V1 lease V2 did not record.
            let _ = broker
                .release(
                    &thread,
                    &slug,
                    &grant.fencing_token,
                    "orkestr_v2_unrecorded",
                )
                .await;
            // Reserved or handed over while V1 prepared the desk.
            if matches!(
                error,
                ResourceError::Conflict("desk_busy" | "desk_handed_to_owner")
            ) {
                if let Ok(reservation) = store
                    .desktop_reservation(caller.store(), &conversation, &slug)
                    .await
                {
                    if reservation.verdict != DeskVerdict::Allowed {
                        return Ok(refusal(
                            &state,
                            caller.store(),
                            &conversation,
                            reservation,
                            &[],
                        )
                        .await);
                    }
                }
            }
            Err(failure(error))
        }
    }
}

/// Acquire of a desk the host routes to Core: Core issues the lease itself. A Core lease
/// nobody heartbeats for the idle window is released first; the older runtime, while it still
/// runs, must hold no lease on the desk, so one desk never has two authorities.
/// What the switch says about issuing a Core lease for one desk.
struct CoreIssue {
    revision: i64,
    idle_release_ms: i64,
    fence_floor: i64,
}

async fn core_acquire(
    state: &AppState,
    caller: &Caller,
    conversation: &ConversationId,
    slug: &str,
    request: &DesktopAcquireRequest,
    issue: CoreIssue,
) -> Result<Response, Error> {
    let store = &state.store;
    // Checks the caller's binding reaches the desk before it may end anyone's idle lease.
    store
        .release_idle_core_desktop_lease(
            caller.store(),
            conversation,
            slug,
            idle_cutoff(issue.idle_release_ms),
        )
        .await
        .map_err(failure)?;
    let mut prepared = store
        .prepare_desktop_acquire(caller.store(), conversation, slug)
        .await
        .map_err(failure)?;
    prepared.system_step = request.system_step;
    let reservation = store
        .desktop_reservation(caller.store(), conversation, slug)
        .await
        .map_err(failure)?;
    if reservation.verdict != DeskVerdict::Allowed {
        return Ok(refusal(state, caller.store(), conversation, reservation, &[]).await);
    }
    if let Some(broker) = state.desktop_broker.as_deref() {
        match broker.active_lease(slug).await {
            Ok(None) => {}
            Ok(Some(_)) => {
                return Err(Error(
                    StatusCode::CONFLICT,
                    "desktop_leased_by_v1",
                    "The older runtime still holds a lease on this desk",
                ))
            }
            Err(_) => {
                return Err(Error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "desktop_authority_unverified",
                    "Could not confirm that the older runtime holds no lease on this desk",
                ))
            }
        }
    }
    let token = browser::session_token();
    let lease_id = format!(
        "{CORE_LEASE_PREFIX}r{}:{}",
        issue.revision,
        uuid::Uuid::new_v4().simple()
    );
    match store
        .record_core_desktop_acquired(
            caller.store(),
            conversation,
            &prepared,
            slug,
            CoreLease {
                lease_id: &lease_id,
                fencing_token: &token,
                fence_floor: issue.fence_floor,
            },
            request.ttl_ms,
        )
        .await
    {
        Ok(granted) => Ok((StatusCode::CREATED, Json(granted)).into_response()),
        Err(ResourceError::Conflict(code @ ("desk_busy" | "desk_handed_to_owner"))) => {
            match store
                .desktop_reservation(caller.store(), conversation, slug)
                .await
            {
                Ok(reservation) if reservation.verdict != DeskVerdict::Allowed => {
                    Ok(refusal(state, caller.store(), conversation, reservation, &[]).await)
                }
                _ => Err(failure(ResourceError::Conflict(code))),
            }
        }
        Err(error) => Err(failure(error)),
    }
}

/// Heartbeats older than this make a Core lease idle.
pub(crate) fn idle_cutoff(idle_release_ms: i64) -> i64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    now.saturating_sub(idle_release_ms)
}

/// The idle window for a Core lease row, whatever the switch says now: a lease keeps its
/// authority after the switch moves, and the default window applies once its desk left Core
/// or while the routing file cannot be used (a held lease never depends on it).
pub(crate) fn row_idle_release_ms(state: &AppState, slug: &str) -> i64 {
    match state.desk_routing.authority(slug) {
        Ok(Authority::Core {
            idle_release_ms, ..
        }) => idle_release_ms,
        _ => IDLE_RELEASE_MS,
    }
}

fn core_lease_lost(error: ResourceError) -> Error {
    match error {
        ResourceError::Conflict("desktop_lease_lost") => broker_failure(BrokerError::Lost),
        other => failure(other),
    }
}

/// The highest fencing version per desk (owner only). The host writes it as the fence floor of
/// desks that leave Core, so the older runtime's next lease on such a desk fences above it.
async fn fences(State(state): State<AppState>, headers: HeaderMap) -> Result<Response, Error> {
    let (owner, credential) = owner_credential(&state, &headers).await?;
    let rows = state
        .store
        .desktop_fences(&credential, &owner)
        .await
        .map_err(failure)?;
    let desks: serde_json::Map<String, serde_json::Value> = rows
        .into_iter()
        .map(|(slug, highest, active)| {
            (
                slug,
                serde_json::json!({"highest_fencing_version": highest, "core_lease_active": active}),
            )
        })
        .collect();
    Ok(Json(serde_json::json!({"schema_version": 1, "desks": desks})).into_response())
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct LeaseCheck {
    fencing_token: String,
    #[serde(default)]
    fencing_version: Option<i64>,
}

/// Whether a live Core lease on the desk holds this token: for a held desk tool's child, which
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
            "No live Core lease on this desk holds that token",
        )
    };
    let lease = state
        .store
        .core_desktop_lease_by_token(
            &slug,
            &request.fencing_token,
            idle_cutoff(row_idle_release_ms(&state, &slug)),
        )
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

/// The conversation's own active row blocks its acquire (`desktop_lease_held`).
/// That row may outlive its V1 lease: on 2026-11-26 V1 finished a release
/// after V2 had stopped waiting, so V2 kept the row and refused the same
/// chat's next two acquires of pa-3, and the chat moved to pa-4 (which the
/// owner was about to use). V1 is the lease authority: when V1 no longer holds
/// exactly that lease, the row ends as lost and the acquire goes ahead. When
/// V1 still holds it, or cannot be asked, the refusal stands.
async fn end_row_v1_no_longer_holds(
    store: &Store,
    broker: &desktop_broker::Broker,
    caller: &Caller,
    conversation: &ConversationId,
    slug: &str,
) -> Result<(), Error> {
    let held = || failure(ResourceError::Conflict("desktop_lease_held"));
    let Some(row) = store
        .held_desktop_lease(caller.store(), conversation, slug)
        .await
        .map_err(failure)?
    else {
        return Ok(());
    };
    let v1 = broker.active_lease(slug).await.map_err(|_| held())?;
    let same = v1.is_some_and(|lease| {
        lease.lease_id == row.v1_lease_id
            && lease.thread_id == row.v1_thread_id
            && lease.fencing_version == row.fencing_version
    });
    if same {
        return Err(held());
    }
    store
        .end_unheld_desktop_lease(
            caller.store(),
            conversation,
            slug,
            &row.v1_lease_id,
            row.fencing_version,
        )
        .await
        .map_err(failure)?;
    Ok(())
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
    // A lease keeps the authority that issued it, whatever the switch says now.
    if core_lease(&fence.v1_lease_id) {
        let idle = idle_cutoff(row_idle_release_ms(&state, &slug));
        let view = store
            .core_desktop_heartbeat(
                caller.store(),
                &conversation,
                &fence,
                idle,
                request.extend_ttl_ms,
            )
            .await
            .map_err(core_lease_lost)?;
        return Ok(Json(view).into_response());
    }
    let broker = broker(&state)?;
    if let Err(error) = broker.heartbeat(&fence.v1_thread_id, &slug, token).await {
        return Err(lost(store, &caller, &conversation, &fence, error).await);
    }
    let mut extended = None;
    if let Some(ttl) = request.extend_ttl_ms {
        // V1 heartbeat does not extend expiry; a same-thread acquire renews it
        // and must keep the exact fencing token and version.
        let id = conversation.to_string();
        match broker
            .acquire(&fence.v1_thread_id, &slug, ttl, None, &id)
            .await
        {
            Ok(renewed)
                if renewed.fencing_token == token
                    && renewed.fencing_version == fence.fencing_version =>
            {
                extended = Some((renewed.expires_at, ttl));
            }
            Ok(other) => {
                let _ = broker
                    .release(
                        &fence.v1_thread_id,
                        &slug,
                        &other.fencing_token,
                        "orkestr_v2_unrecorded",
                    )
                    .await;
                return Err(lost(store, &caller, &conversation, &fence, BrokerError::Lost).await);
            }
            Err(BrokerError::Leased) => {
                return Err(lost(store, &caller, &conversation, &fence, BrokerError::Lost).await)
            }
            Err(error) => return Err(broker_failure(error)),
        }
    }
    let view = store
        .record_desktop_heartbeat(caller.store(), &conversation, &fence, extended)
        .await
        .map_err(failure)?;
    Ok(Json(view).into_response())
}

/// V1 no longer recognises the token: end the V2 row so the slug is free.
async fn lost(
    store: &Store,
    caller: &Caller,
    conversation: &ConversationId,
    fence: &orkestr_v2_store_sqlite::DesktopFence,
    error: BrokerError,
) -> Error {
    if error == BrokerError::Lost {
        let _ = store
            .end_desktop_lease(
                caller.store(),
                conversation,
                fence,
                DesktopLeaseState::Lost,
                "v1_lease_lost",
            )
            .await;
    }
    broker_failure(error)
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
    if core_lease(&fence.v1_lease_id) {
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
        return Ok(Json(view).into_response());
    }
    let broker = broker(&state)?;
    let (state_after, reason) = match broker
        .release(&fence.v1_thread_id, &slug, token, reason)
        .await
    {
        Ok(()) => (DesktopLeaseState::Released, reason),
        Err(BrokerError::Lost) => (DesktopLeaseState::Lost, "v1_lease_lost"),
        // V2 keeps the lease active so the holder can retry the release.
        Err(error) => return Err(broker_failure(error)),
    };
    let view = store
        .end_desktop_lease(caller.store(), &conversation, &fence, state_after, reason)
        .await
        .map_err(failure)?;
    Ok(Json(view).into_response())
}

#[cfg(test)]
#[path = "desktop_http_tests.rs"]
pub(crate) mod tests;
