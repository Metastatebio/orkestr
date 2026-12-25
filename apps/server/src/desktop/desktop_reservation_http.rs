//! Desk reservations over HTTP (`orkestr_v2_contracts::desk_verdict` and the
//! rules beside it). A chat's desktop grant, or the owner, reads a desk's
//! reservation with the verdict for the chat's next acquire, changes the
//! chat's own claim (`reserve`, `handoff`, `handback`, `unreserve`) and lists
//! every reservation by chat name. The owner frees a desk from Virtual Desks.
//! An acquire a reservation refuses answers `409 desk_busy` or
//! `desk_handed_to_owner` with the holder and up to three free desks.
use crate::archived_history_http::owner_credential;
use crate::conversation_resources_http::{conversation, failure, invalid};
use crate::desktop_host::RECENT;
use crate::desktop_http::caller;
use crate::*;
use axum::extract::{
    rejection::{JsonRejection, QueryRejection},
    Path, Query,
};
use orkestr_v2_store_sqlite::{DesktopCaller, ResourceError};
use serde_json::json;

pub(crate) fn router() -> Router<AppState> {
    let base = "/api/v2/conversations/{id}";
    Router::new()
        .route(
            &format!("{base}/desktops/{{slug}}/reservation"),
            get(read).post(change),
        )
        .route(&format!("{base}/desktop-reservations"), get(list))
        .route("/api/v2/desktops/{slug}/reservation", delete(clear))
        .route("/api/v2/desktops/{slug}/viewing", delete(end_viewing))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadQuery {
    /// Preferred free desks, comma-separated, best first.
    #[serde(default)]
    candidates: Option<String>,
}

fn candidates(list: Option<&str>) -> Result<Vec<String>, Error> {
    let desks: Vec<String> = list
        .unwrap_or("")
        .split(',')
        .filter(|desk| !desk.is_empty())
        .map(str::to_owned)
        .collect();
    if desks.len() > DESK_CANDIDATES_MAX || desks.iter().any(|desk| !desktop_slug_valid(desk)) {
        return Err(invalid());
    }
    Ok(desks)
}

/// Up to three desks `conversation` may use instead of `slug`: free in Core (no other chat's
/// claim, no handoff or owner viewing, no running step) and, when the list can be read, on this
/// host.
pub(crate) async fn free_desks(
    state: &AppState,
    caller: DesktopCaller<'_>,
    conversation: &ConversationId,
    slug: &str,
    preferred: &[String],
) -> Vec<String> {
    let Ok(desks) = state
        .store
        .desktop_free_candidates(caller, conversation, slug, preferred)
        .await
    else {
        return Vec::new();
    };
    let host = state.desktop_host.desks(RECENT).await.ok();
    desks
        .into_iter()
        .filter(|desk| {
            host.as_ref()
                .is_none_or(|host| host.desks.iter().any(|known| known.slug == *desk))
        })
        .take(DESK_FREE_DESKS_MAX)
        .collect()
}

/// `409` for a step a reservation refuses: the holder (never another chat's
/// id), up to three free desks for `desk_busy` (none for a chat's own
/// handoff: it continues there after its handback), and a text that says
/// nothing was done.
pub(crate) async fn refusal(
    state: &AppState,
    caller: DesktopCaller<'_>,
    conversation: &ConversationId,
    mut reservation: DesktopReservationState,
    preferred: &[String],
) -> Response {
    let desk = reservation.desk.clone();
    if reservation.verdict == DeskVerdict::DeskBusy {
        reservation.free_desks = free_desks(state, caller, conversation, &desk, preferred).await;
    }
    let message = reservation
        .holder
        .as_ref()
        .map(|holder| desk_refusal_hint(reservation.verdict, holder, &reservation.free_desks))
        .unwrap_or_default();
    (
        StatusCode::CONFLICT,
        Json(json!({
            "code": reservation.verdict.code(),
            "message": message,
            "request_id": crate::observability::request_id()
                .unwrap_or_else(|| Uuid::new_v4().to_string()),
            "retryable": false,
            "desk": desk,
            "holder": reservation.holder,
            "free_desks": reservation.free_desks,
        })),
    )
        .into_response()
}

async fn read(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, slug)): Path<(String, String)>,
    query: Result<Query<ReadQuery>, QueryRejection>,
) -> Result<Response, Error> {
    let caller = caller(&state, &headers).await?;
    let conversation = conversation(&id)?;
    let Query(query) = query.map_err(|_| invalid())?;
    let preferred = candidates(query.candidates.as_deref())?;
    let mut reservation = state
        .store
        .desktop_reservation(caller.store(), &conversation, &slug)
        .await
        .map_err(failure)?;
    if reservation.verdict == DeskVerdict::DeskBusy || query.candidates.is_some() {
        reservation.free_desks =
            free_desks(&state, caller.store(), &conversation, &slug, &preferred).await;
    }
    Ok(Json(reservation).into_response())
}

async fn change(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, slug)): Path<(String, String)>,
    request: Result<Json<DesktopReservationRequest>, JsonRejection>,
) -> Result<Response, Error> {
    let caller = caller(&state, &headers).await?;
    let conversation = conversation(&id)?;
    let Json(request) = request.map_err(|_| invalid())?;
    match state
        .store
        .change_desktop_reservation(caller.store(), &conversation, &slug, &request)
        .await
    {
        Ok(after) => Ok(Json(after).into_response()),
        Err(error @ ResourceError::Conflict("desk_busy" | "desk_handed_to_owner")) => {
            // Refused like a step: name the holder and the free desks.
            let current = state
                .store
                .desktop_reservation(caller.store(), &conversation, &slug)
                .await
                .map_err(failure)?;
            if current.verdict == DeskVerdict::Allowed {
                return Err(failure(error));
            }
            Ok(refusal(&state, caller.store(), &conversation, current, &[]).await)
        }
        Err(error) => Err(failure(error)),
    }
}

async fn list(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, Error> {
    let caller = caller(&state, &headers).await?;
    let value = state
        .store
        .desktop_reservations(caller.store(), &conversation(&id)?)
        .await
        .map_err(failure)?;
    Ok(Json(value).into_response())
}

/// The owner frees a desk: the chat's claim on it (a task or a handoff) ends
/// now. The owner's own viewing window stays (see `end_viewing`); lease rows
/// are untouched.
async fn clear(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(slug): Path<String>,
) -> Result<Response, Error> {
    let (owner, credential) = owner_credential(&state, &headers).await?;
    if !desktop_slug_valid(&slug) {
        return Err(invalid());
    }
    let ended = state
        .store
        .clear_desktop_reservations(&credential, &owner, &slug)
        .await
        .map_err(failure)?;
    Ok(Json(json!({"desk": slug, "ended": ended})).into_response())
}

/// The owner ends viewing a desk: the window ends now, so chats may take the desk again.
async fn end_viewing(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(slug): Path<String>,
) -> Result<Response, Error> {
    let (owner, credential) = owner_credential(&state, &headers).await?;
    if !desktop_slug_valid(&slug) {
        return Err(invalid());
    }
    let ended = state
        .store
        .end_owner_viewer(&credential, &owner, &slug)
        .await
        .map_err(failure)?;
    Ok(Json(json!({"desk": slug, "ended": ended})).into_response())
}

/// The owner opened the desk's view: until the window ends only the chat holding the desk's task
/// keeps working there (opened from a chat, `watching`, that chat unless another one holds the
/// desk). A failure here never withholds the view: the answer's `viewer_recorded` is false and
/// the page warns that chats were not kept off the desk.
pub(crate) async fn record_owner_viewer(
    state: &AppState,
    owner: &OwnerId,
    credential: &str,
    slug: &str,
    watching: Option<&ConversationId>,
) -> Option<i64> {
    state
        .store
        .record_owner_viewer(credential, owner, slug, watching)
        .await
        .ok()
        .map(|window| window.until_ms)
}

#[cfg(test)]
#[path = "desktop_reservation_http_tests.rs"]
mod tests;
