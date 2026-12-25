//! The owner opens a desk's view from a chat. No lease, start or other change of the desk.
use crate::archived_history_http::owner_credential;
use crate::conversation_resources_http::{conversation, failure};
use crate::desktop_host::RECENT;
use crate::*;
use axum::extract::Path;
use orkestr_v2_store_sqlite::DesktopCaller;
use serde_json::json;

pub(crate) fn router() -> Router<AppState> {
    Router::new().route(
        "/api/v2/conversations/{id}/desktops/{slug}/open",
        post(open),
    )
}

/// The address of a desk's view and the owner's viewing window, which this opens. `watching` is
/// the chat whose desk the owner watches: that chat keeps working there.
pub(crate) async fn opened(
    state: &AppState,
    owner: &OwnerId,
    credential: &str,
    slug: &str,
    watching: Option<&ConversationId>,
) -> Response {
    let until = crate::desktop_reservation_http::record_owner_viewer(
        state, owner, credential, slug, watching,
    )
    .await;
    Json(json!({"url": crate::desktop_proxy_http::view_url(slug),
        "viewer_until_ms": until, "viewer_recorded": until.is_some()}))
    .into_response()
}

async fn open(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, slug)): Path<(String, String)>,
) -> Result<Response, Error> {
    let (owner, credential) = owner_credential(&state, &headers).await?;
    let conversation = conversation(&id)?;
    let caller = DesktopCaller::Owner {
        credential: &credential,
        owner: &owner,
    };
    state
        .store
        .desktop_reach(caller, &conversation, &slug)
        .await
        .map_err(failure)?;
    state.desktop_host.desk(&slug, RECENT).await?;
    Ok(opened(&state, &owner, &credential, &slug, Some(&conversation)).await)
}
