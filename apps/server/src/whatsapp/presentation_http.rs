//! Owner route to correct how messages of one WhatsApp chat are presented:
//! the debug footer, the reply prefix and work notices.

// - `GET /api/v2/conversations/{id}/whatsapp-presentation`: the stored values
//   and their revision.
// - `PUT` on the same path: replace the three values at the expected revision.
use crate::*;
use axum::extract::{rejection::JsonRejection, Path};
use orkestr_v2_store_sqlite::whatsapp_egress::{
    ChatPresentation, PresentationEdit, PresentationRefusal,
};
use serde::{Deserialize, Deserializer};
use serde_json::json;

pub(crate) fn router() -> Router<AppState> {
    Router::new().route(
        "/api/v2/conversations/{id}/whatsapp-presentation",
        get(read).put(correct),
    )
}

/// Every field is required: a forgotten one must not clear a value.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Correction {
    expected_revision: i64,
    footer_suppressed: bool,
    #[serde(deserialize_with = "present")]
    reply_prefix: Option<String>,
    work_notices: bool,
}

fn present<'de, D: Deserializer<'de>>(value: D) -> Result<Option<String>, D::Error> {
    Option::deserialize(value)
}

fn failure(refusal: PresentationRefusal) -> Error {
    use PresentationRefusal as R;
    let conflict = |code, message| Error(StatusCode::CONFLICT, code, message);
    match refusal {
        R::Unauthorized => unauthorized(),
        R::NotFound => Error(
            StatusCode::NOT_FOUND,
            "not_found",
            "WhatsApp chat not found",
        ),
        R::Ambiguous => conflict(
            "whatsapp_chat_ambiguous",
            "This conversation has more than one WhatsApp chat",
        ),
        R::NotCore => conflict(
            "whatsapp_route_not_core",
            "Core does not send for this WhatsApp chat",
        ),
        R::RevisionChanged => conflict(
            "whatsapp_presentation_changed",
            "The settings changed; read them again",
        ),
        R::SendOpen => conflict(
            "whatsapp_send_open",
            "A message of this chat is still being sent; try again",
        ),
        R::Invalid => invalid(),
        R::Unavailable => Error(
            StatusCode::SERVICE_UNAVAILABLE,
            "store_unavailable",
            "Storage unavailable",
        ),
    }
}

fn invalid() -> Error {
    Error(
        StatusCode::BAD_REQUEST,
        "invalid_whatsapp_presentation",
        "Invalid WhatsApp presentation settings",
    )
}

fn conversation(id: &str) -> Result<ConversationId, Error> {
    Uuid::parse_str(id)
        .map(ConversationId)
        .map_err(|_| failure(PresentationRefusal::NotFound))
}

fn body(shown: ChatPresentation) -> Response {
    Json(json!({
        "revision": shown.revision,
        "owner_only": shown.owner_only,
        "footer_suppressed": shown.footer_suppressed,
        "reply_prefix": shown.reply_prefix,
        "work_notices": shown.work_notices,
    }))
    .into_response()
}

async fn read(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, Error> {
    browser::password_session(&state, &headers).await?;
    let owner = browser::owner(&state, &headers).await?;
    let shown = state
        .store
        .whatsapp_presentation(&owner, &conversation(&id)?)
        .await
        .map_err(failure)?;
    Ok(body(shown))
}

async fn correct(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    request: Result<Json<Correction>, JsonRejection>,
) -> Result<Response, Error> {
    let credential = browser::password_session(&state, &headers).await?;
    let Json(request) = request.map_err(|_| invalid())?;
    let edit = PresentationEdit {
        footer_suppressed: request.footer_suppressed,
        reply_prefix: request.reply_prefix,
        work_notices: request.work_notices,
    };
    let shown = state
        .store
        .correct_whatsapp_presentation(
            &credential,
            &conversation(&id)?,
            request.expected_revision,
            &edit,
        )
        .await
        .map_err(failure)?;
    Ok(body(shown))
}
