//! Owner routes of "New WhatsApp chat" (see `whatsapp_chats`).
// - `GET /api/whatsapp-chats`: availability, providers, owner numbers per group, provisions.
// - `POST /api/whatsapp-chats`: create, or continue the same request.
// - `POST /api/whatsapp-chats/{request}/archive`: mark a provision archived.
// - `GET /api/whatsapp-chats/{request}/members`: the group's members.
// All need Core to own the WhatsApp route; `whatsapp_chats_core` creates the chat.

use crate::archived_history_http::owner_credential;
use crate::*;
use axum::extract::{rejection::JsonRejection, Path};
use orkestr_v2_store_sqlite::ResourceError;

pub(crate) fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v2/whatsapp-chats", get(directory).post(create))
        .route("/api/v2/whatsapp-chats/{request}/archive", post(archive))
        .route(
            "/api/v2/whatsapp-chats/{request}/members",
            get(core_route::members),
        )
}

#[path = "whatsapp_chats_core.rs"]
mod core_route;

fn invalid() -> Error {
    Error(
        StatusCode::BAD_REQUEST,
        "invalid_whatsapp_chat",
        "Invalid WhatsApp chat request",
    )
}
fn unconfigured() -> Error {
    Error(
        StatusCode::NOT_FOUND,
        "whatsapp_chats_unconfigured",
        "New WhatsApp chats are not configured on this server",
    )
}
fn failure(error: ResourceError) -> Error {
    match error {
        ResourceError::Invalid => invalid(),
        ResourceError::Unauthorized => unauthorized(),
        ResourceError::NotFound => Error(StatusCode::NOT_FOUND, "not_found", "Not found"),
        ResourceError::Conflict("whatsapp_chat_conflict") => Error(
            StatusCode::CONFLICT,
            "whatsapp_chat_conflict",
            "This request id is already used for another chat",
        ),
        ResourceError::Conflict(code) => Error(StatusCode::CONFLICT, code, "Precondition refused"),
        ResourceError::Unavailable => Error(
            StatusCode::SERVICE_UNAVAILABLE,
            "store_unavailable",
            "Storage unavailable",
        ),
    }
}
fn request_key(value: &str) -> Result<String, Error> {
    Uuid::parse_str(value)
        .ok()
        .filter(|id| !id.is_nil() && id.hyphenated().to_string() == value)
        .map(|_| value.to_owned())
        .ok_or_else(invalid)
}

async fn directory(State(state): State<AppState>, headers: HeaderMap) -> Result<Response, Error> {
    let (owner, credential) = owner_credential(&state, &headers).await?;
    let provisions = state
        .store
        .whatsapp_chats(&credential, &owner)
        .await
        .map_err(failure)?;
    let mut providers = vec![ConversationProvider::Codex];
    if state.claude_turns {
        providers.push(ConversationProvider::Claude);
    }
    let available = state.whatsapp_chats.is_some() && core_route::route(&state).await?.is_some();
    Ok(Json(WhatsAppChatDirectory {
        available,
        providers,
        participants: state
            .whatsapp_chats
            .as_ref()
            .map_or(0, |c| c.participant_count()),
        provisions,
    })
    .into_response())
}

/// Create or continue. Answers the provision as far as it got: `201` when
/// the chat is ready, otherwise `202` with the
/// failed stage's `error`; a retry with the same id continues from there.
async fn create(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<WhatsAppChatRequest>, JsonRejection>,
) -> Result<Response, Error> {
    let owner = browser::owner(&state, &headers).await?;
    let Json(request) = body.map_err(|_| invalid())?;
    if !request.is_valid() {
        return Err(invalid());
    }
    let route = core_route::route(&state).await?.ok_or_else(unconfigured)?;
    let credential = browser::password_session(&state, &headers).await?;
    core_route::create(state, owner, credential, request, route).await
}

async fn archive(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(request): Path<String>,
    _body: Result<Json<serde_json::Value>, JsonRejection>,
) -> Result<Response, Error> {
    let (owner, credential) = owner_credential(&state, &headers).await?;
    let key = request_key(&request)?;
    let value = state
        .store
        .archive_whatsapp_chat(&credential, &owner, &key)
        .await
        .map_err(failure)?;
    Ok(Json(value).into_response())
}

#[cfg(test)]
#[path = "whatsapp_chats_http_tests.rs"]
mod tests;
