//! Owner reads over all his chats, by the rule connected assistants have too:
//! the host's peer-note tool answers a chat's `list` and `read` from them.
//!
//! - `GET /api/v2/chats`: every chat that is neither hidden nor archived.
//! - `GET /api/v2/chats/{id}/messages?after=ID&limit=N`: the newest messages, or
//!   those after `after`. Results of host tools are left out.

use crate::archived_history_http::owner_credential;
use crate::*;
use axum::extract::{rejection::QueryRejection, Path, Query};
use orkestr_v2_store_sqlite::ResourceError;

pub(crate) fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v2/chats", get(list))
        .route("/api/v2/chats/{id}/messages", get(messages))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Page {
    #[serde(default)]
    after: String,
    #[serde(default = "page_size")]
    limit: u32,
}
fn page_size() -> u32 {
    30
}

fn failure(error: ResourceError) -> Error {
    let (status, code, message) = match error {
        ResourceError::Unauthorized => return unauthorized(),
        ResourceError::Invalid => (
            StatusCode::BAD_REQUEST,
            "invalid_chat_request",
            "Invalid chat request",
        ),
        ResourceError::NotFound => (StatusCode::NOT_FOUND, "not_found", "Chat not found"),
        ResourceError::Conflict(_) => (
            StatusCode::CONFLICT,
            "chat_message_unknown",
            "That chat has no such message; read it again without one",
        ),
        ResourceError::Unavailable => (
            StatusCode::SERVICE_UNAVAILABLE,
            "store_unavailable",
            "Storage unavailable",
        ),
    };
    Error(status, code, message)
}

async fn list(State(state): State<AppState>, headers: HeaderMap) -> Result<Response, Error> {
    let (owner, credential) = owner_credential(&state, &headers).await?;
    let chats = state
        .store
        .chats(&credential, &owner)
        .await
        .map_err(failure)?;
    Ok(Json(serde_json::json!({ "chats": chats })).into_response())
}

async fn messages(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    page: Result<Query<Page>, QueryRejection>,
) -> Result<Response, Error> {
    let (owner, credential) = owner_credential(&state, &headers).await?;
    let Query(page) = page.map_err(|_| failure(ResourceError::Invalid))?;
    let history = state
        .store
        .chat_history(&credential, &owner, &id, &page.after, page.limit)
        .await
        .map_err(failure)?;
    Ok(Json(history).into_response())
}

#[cfg(test)]
#[path = "chats_http_tests.rs"]
mod tests;
