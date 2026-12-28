//! `GET /api/conversations/{id}/message-times`: durable event times of owner inputs and
//! accepted replies, and whether a reply reached WhatsApp. Observation only.
use crate::archived_history_http::owner_credential;
use crate::whatsapp::egress::replies::reply_effects;
use crate::*;
use axum::extract::{rejection::QueryRejection, Path, Query};
use orkestr_v2_store_sqlite::ResourceError;

pub(crate) fn router() -> Router<AppState> {
    Router::new().route("/api/v2/conversations/{id}/message-times", get(read))
}

#[derive(Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Page {
    after: Option<i64>,
    limit: Option<u32>,
}

fn invalid() -> Error {
    Error(
        StatusCode::BAD_REQUEST,
        "invalid_input",
        "Invalid message times request",
    )
}

fn failure(error: ResourceError) -> Error {
    match error {
        ResourceError::Unauthorized => unauthorized(),
        ResourceError::NotFound => {
            Error(StatusCode::NOT_FOUND, "not_found", "Conversation not found")
        }
        ResourceError::Invalid => invalid(),
        _ => Error(
            StatusCode::SERVICE_UNAVAILABLE,
            "store_unavailable",
            "Message times unavailable",
        ),
    }
}

pub(crate) async fn read(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    query: Result<Query<Page>, QueryRejection>,
) -> Result<Response, Error> {
    let (owner, credential) = owner_credential(&state, &headers).await?;
    let conversation = Uuid::parse_str(&id)
        .ok()
        .filter(|id| !id.is_nil())
        .map(ConversationId)
        .ok_or_else(invalid)?;
    let Query(page) = query.map_err(|_| invalid())?;
    let after = page.after.unwrap_or(0);
    let limit = page
        .limit
        .unwrap_or(MESSAGE_TIMES_PAGE_MAX)
        .min(MESSAGE_TIMES_PAGE_MAX);
    let (rows, more) = state
        .store
        .message_times(&credential, &owner, &conversation, after, limit)
        .await
        .map_err(failure)?;
    let effects: Vec<Vec<String>> = rows
        .iter()
        .map(|r| match &r.answers {
            Some(input) => reply_effects(input, &r.event_id),
            None => Vec::new(),
        })
        .collect();
    let outcomes = state
        .store
        .whatsapp_outcomes(&credential, &owner, &conversation, &effects.concat())
        .await
        .map_err(failure)?;
    let times: Vec<MessageTime> = rows
        .into_iter()
        .zip(&effects)
        .filter_map(|(r, effects)| {
            let sent = effects.iter().find_map(|effect| outcomes.get(effect));
            Some(MessageTime {
                sequence: r.sequence,
                kind: if r.reply {
                    MessageTimeKind::Reply
                } else {
                    MessageTimeKind::Input
                },
                at_ms: crate::live_map::timestamp_ms(&r.occurred_at).filter(|t| *t > 0)?,
                whatsapp: sent.map(|sent| {
                    if *sent {
                        WhatsappMark::Sent
                    } else {
                        WhatsappMark::NotSent
                    }
                }),
            })
        })
        .collect();
    let next_after = more.then(|| times.last().map(|t| t.sequence)).flatten();
    let page = MessageTimesPage {
        conversation_id: conversation,
        times,
        next_after,
    };
    if !page.is_valid() {
        return Err(Error(
            StatusCode::SERVICE_UNAVAILABLE,
            "store_unavailable",
            "Message times unavailable",
        ));
    }
    crate::observability::rows(page.times.len());
    Ok(Json(page).into_response())
}

#[cfg(test)]
#[path = "message_times_http_tests.rs"]
mod tests;
