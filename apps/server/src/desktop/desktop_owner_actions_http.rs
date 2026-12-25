//! Owner Start, Stop and Link for the global Virtual Desks page, where a desk need not be
//! connected to any chat. Browser session only, so service credentials and chat agents cannot
//! reach them.

// Stop re-reads who holds the desk just before acting and requires a confirmation that matches
// what it finds. Leases are never changed from here. A desk reserved between steps also needs the
// confirmation, and a link opens the owner's viewing window
// ([`crate::desktop_reservation_http`]).
use crate::conversation_resources_http::{failure, invalid};
use crate::desktop_host::{Verb, RECENT};
use crate::desktop_http::idle_cutoff;
use crate::desktop_inventory_http::resource;
use crate::*;
use axum::extract::{rejection::JsonRejection, Path};
use orkestr_v2_contracts::{stop_needs_confirmation, DesktopResource, DesktopRuntime};
use serde_json::json;
use std::time::Duration;

pub(crate) fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v2/desktops/{slug}/start", post(start))
        .route("/api/v2/desktops/{slug}/stop", post(stop))
        .route("/api/v2/desktops/{slug}/link", post(link))
}

fn conflict(code: &'static str, message: &'static str) -> Error {
    Error(StatusCode::CONFLICT, code, message)
}

/// The desk as the host and Core see it now: runtime state and the live lease's holder.
async fn current(
    state: &AppState,
    owner: &OwnerId,
    credential: &str,
    slug: &str,
) -> Result<DesktopResource, Error> {
    let desk = state.desktop_host.desk(slug, Duration::ZERO).await?;
    let leases = state
        .store
        .owner_desktop_leases(credential, owner, idle_cutoff())
        .await
        .map_err(failure)?;
    Ok(resource(&desk, &leases))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyRequest {}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StopRequest {
    expected_lease_state: String,
    #[serde(default)]
    expected_holder: Option<String>,
    #[serde(default)]
    confirm_interruption: bool,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum StopCheck {
    Proceed,
    AlreadyStopped,
    ReservationChanged,
    ConfirmationRequired,
}

fn check_stop(desk: &DesktopResource, request: &StopRequest) -> StopCheck {
    let runtime = DesktopRuntime::from_state(&desk.state);
    if !runtime.can_stop() {
        return StopCheck::AlreadyStopped;
    }
    // The confirmation covers what the owner was shown, and nothing newer.
    if desk.lease_state != request.expected_lease_state || desk.holder != request.expected_holder {
        return StopCheck::ReservationChanged;
    }
    if stop_needs_confirmation(&desk.lease_state, runtime) && !request.confirm_interruption {
        return StopCheck::ConfirmationRequired;
    }
    StopCheck::Proceed
}

/// A chat can still reserve the desk between the last read and the stop; report it rather than
/// let it pass silently.
fn interrupted_holder(before: &DesktopResource, after: &DesktopResource) -> Option<String> {
    after
        .holder
        .clone()
        .filter(|_| before.holder != after.holder)
}

async fn start(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    request: Result<Json<EmptyRequest>, JsonRejection>,
) -> Result<Response, Error> {
    browser::owner(&state, &headers).await?;
    let Json(_) = request.map_err(|_| invalid())?;
    let desk = state.desktop_host.desk(&slug, Duration::ZERO).await?;
    if !DesktopRuntime::from_state(&desk.state).can_start() {
        return Err(conflict(
            "desktop_start_not_applicable",
            "This desk is not stopped; refresh the list",
        ));
    }
    let after = state.desktop_host.act(&slug, Verb::Start).await?;
    Ok(Json(json!({"started": true, "state": after})).into_response())
}

async fn stop(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    request: Result<Json<StopRequest>, JsonRejection>,
) -> Result<Response, Error> {
    let owner = browser::owner(&state, &headers).await?;
    let credential = browser::credential(&headers)?;
    let Json(request) = request.map_err(|_| invalid())?;
    let _settled = state.desktop_host.settle(&slug).await;
    let before = current(&state, &owner, &credential, &slug).await?;
    let confirm = || {
        conflict(
            "desktop_stop_confirmation_required",
            "This desk is reserved or unverified; confirm the interruption to stop it",
        )
    };
    match check_stop(&before, &request) {
        StopCheck::Proceed => {}
        StopCheck::AlreadyStopped => {
            return Err(conflict(
                "desktop_stop_not_applicable",
                "This desk is already stopped; refresh the list",
            ))
        }
        StopCheck::ReservationChanged => {
            return Err(conflict(
                "desktop_reservation_changed",
                "This desk's reservation changed since the list was loaded; review it and confirm again",
            ))
        }
        StopCheck::ConfirmationRequired => return Err(confirm()),
    }
    // Between a chat's steps no lease is held: its reservation, or the owner's viewing window,
    // still means the desk is in use.
    if !request.confirm_interruption {
        let held = state
            .store
            .owner_desktop_reservations(&credential, &owner)
            .await
            .map_err(failure)?;
        if held.iter().any(|r| r.desk == slug) {
            return Err(confirm());
        }
    }
    let stopped = state.desktop_host.act(&slug, Verb::Stop).await?;
    let after = current(&state, &owner, &credential, &slug).await.ok();
    Ok(Json(json!({
        "stopped": true,
        "state": stopped,
        "reservation_after_verified": after.is_some(),
        "interrupted_holder": after.and_then(|after| interrupted_holder(&before, &after)),
    }))
    .into_response())
}

/// The address of the desk's view for this owner's own session; it opens for nobody else.
async fn link(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    request: Result<Json<EmptyRequest>, JsonRejection>,
) -> Result<Response, Error> {
    let owner = browser::owner(&state, &headers).await?;
    let credential = browser::credential(&headers)?;
    let Json(_) = request.map_err(|_| invalid())?;
    state.desktop_host.desk(&slug, RECENT).await?;
    Ok(crate::desktop_open_http::opened(&state, &owner, &credential, &slug, None).await)
}

#[cfg(test)]
#[path = "desktop_owner_actions_http_tests.rs"]
mod tests;
