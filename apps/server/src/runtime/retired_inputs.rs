//! An authenticated owner can retire an exact unstarted input without execution.
use crate::*;
use axum::extract::{rejection::JsonRejection, Path};
use orkestr_v2_application::runtime::RuntimeStoreError;

fn invalid() -> Error {
    Error(
        StatusCode::BAD_REQUEST,
        "invalid_input_retirement",
        "Invalid owner input retirement",
    )
}

/// What became of one accepted input: `{"state","reason"}`. Changes nothing.
pub(crate) async fn state(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, input)): Path<(String, String)>,
) -> Result<Response, Error> {
    browser::owner(&state, &headers).await?;
    let conversation = ConversationId(Uuid::parse_str(&id).map_err(|_| invalid())?);
    let message = MessageId(Uuid::parse_str(&input).map_err(|_| invalid())?);
    let credential = browser::credential(&headers)?;
    let found = state
        .store
        .input_state_for_browser(&credential, &conversation, &message)
        .await
        .map_err(|error| match error {
            RuntimeStoreError::Unauthorized => unauthorized(),
            RuntimeStoreError::NotFound => {
                Error(StatusCode::NOT_FOUND, "input_not_found", "Input not found")
            }
            _ => Error(
                StatusCode::SERVICE_UNAVAILABLE,
                "status_unavailable",
                "Input status unavailable",
            ),
        })?;
    Ok(Json(found).into_response())
}

pub(crate) async fn retire(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, input)): Path<(String, String)>,
    body: Result<Json<OwnerInputRetirementRequest>, JsonRejection>,
) -> Result<Response, Error> {
    browser::owner(&state, &headers).await?;
    browser::guard(
        &state,
        &axum::http::Method::POST,
        "retire_owner_input",
        &headers,
    )
    .await?;
    let conversation = ConversationId(Uuid::parse_str(&id).map_err(|_| invalid())?);
    let message = MessageId(Uuid::parse_str(&input).map_err(|_| invalid())?);
    let Json(request) = body.map_err(|_| invalid())?;
    if conversation.0.is_nil() || message.0.is_nil() || !request.is_valid() {
        return Err(invalid());
    }
    let credential = browser::credential(&headers)?;
    let receipt = state
        .store
        .retire_owner_input_for_browser(&credential, &conversation, &message, &request)
        .await
        .map_err(|error| match error {
            RuntimeStoreError::Unauthorized => unauthorized(),
            RuntimeStoreError::NotFound => {
                Error(StatusCode::NOT_FOUND, "not_found", "Owner input not found")
            }
            RuntimeStoreError::Conflict => Error(
                StatusCode::CONFLICT,
                "input_retirement_conflict",
                "Input is already claimed, admitted, queued for execution or retired",
            ),
            RuntimeStoreError::InvalidInput => invalid(),
            _ => Error(
                StatusCode::SERVICE_UNAVAILABLE,
                "input_retirement_unavailable",
                "Input retirement unavailable",
            ),
        })?;
    Ok((
        if receipt.duplicate {
            StatusCode::OK
        } else {
            StatusCode::CREATED
        },
        Json(receipt),
    )
        .into_response())
}

/// The owner starts a message that never ran. It goes back in line once.
pub(crate) async fn start(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(input): Path<(String, String)>,
) -> Result<StatusCode, Error> {
    start_or_drop(state, headers, input, None).await
}

/// The attempt of the message that the owner saw when he dropped it.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Drop {
    attempt: String,
}

/// The owner drops a message that never ran, unless it was started meanwhile.
pub(crate) async fn drop(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(input): Path<(String, String)>,
    body: Result<Json<Drop>, JsonRejection>,
) -> Result<StatusCode, Error> {
    let Json(drop) = body.map_err(|_| invalid())?;
    start_or_drop(state, headers, input, Some(drop.attempt)).await
}

async fn start_or_drop(
    state: AppState,
    headers: HeaderMap,
    (id, input): (String, String),
    drop: Option<String>,
) -> Result<StatusCode, Error> {
    browser::owner(&state, &headers).await?;
    browser::guard(
        &state,
        &axum::http::Method::POST,
        if drop.is_some() {
            "drop_owner_input"
        } else {
            "start_owner_input"
        },
        &headers,
    )
    .await?;
    let conversation = ConversationId(Uuid::parse_str(&id).map_err(|_| invalid())?);
    let message = MessageId(Uuid::parse_str(&input).map_err(|_| invalid())?);
    let credential = browser::credential(&headers)?;
    let store = &state.store;
    let done = match &drop {
        Some(attempt) => {
            store
                .drop_input_for_browser(&credential, &conversation, &message, attempt)
                .await
        }
        None => {
            store
                .start_input_for_browser(&credential, &conversation, &message)
                .await
        }
    };
    started_or_dropped(&state, done)
}

/// The owner starts a turn again that broke. It goes on once, in its own session.
pub(crate) async fn start_turn_again(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, run)): Path<(String, String)>,
) -> Result<StatusCode, Error> {
    browser::owner(&state, &headers).await?;
    let post = axum::http::Method::POST;
    browser::guard(&state, &post, "start_turn_again", &headers).await?;
    let conversation = ConversationId(Uuid::parse_str(&id).map_err(|_| invalid())?);
    let run = RunId(Uuid::parse_str(&run).map_err(|_| invalid())?);
    let credential = browser::credential(&headers)?;
    let now = jiff::Timestamp::now().as_millisecond();
    let store = &state.store;
    let done = store.start_turn_again_for_browser(&credential, &conversation, &run, now);
    started_or_dropped(&state, done.await)
}

fn started_or_dropped(
    state: &AppState,
    done: Result<bool, RuntimeStoreError>,
) -> Result<StatusCode, Error> {
    match done {
        Ok(true) => {
            if let Some(wake) = state.ledger_dispatch_wake() {
                wake();
            }
            Ok(StatusCode::NO_CONTENT)
        }
        Ok(false) => Err(Error(
            StatusCode::CONFLICT,
            "input_changed",
            "This changed meanwhile. Look at the list again.",
        )),
        Err(RuntimeStoreError::Unauthorized) => Err(unauthorized()),
        Err(RuntimeStoreError::NotFound) => Err(Error(
            StatusCode::NOT_FOUND,
            "input_not_found",
            "Input not found",
        )),
        Err(_) => Err(Error(
            StatusCode::SERVICE_UNAVAILABLE,
            "input_unavailable",
            "This did not work now. Try again.",
        )),
    }
}

/// ORK-798: the owner settles one exact automatic result that sits in a
/// closed window and can never run (a lapsed claim, or a finished Fast run).
/// Only the owner's own browser session; the receipt is immutable.
pub(crate) async fn settle_stale(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, input)): Path<(String, String)>,
    body: Result<Json<StaleInputSettlementRequest>, JsonRejection>,
) -> Result<Response, Error> {
    browser::owner(&state, &headers).await?;
    browser::guard(
        &state,
        &axum::http::Method::POST,
        "settle_stale_input",
        &headers,
    )
    .await?;
    let conversation = ConversationId(Uuid::parse_str(&id).map_err(|_| invalid())?);
    let message = MessageId(Uuid::parse_str(&input).map_err(|_| invalid())?);
    let Json(request) = body.map_err(|_| invalid())?;
    if conversation.0.is_nil() || message.0.is_nil() || !request.is_valid() {
        return Err(invalid());
    }
    let credential = browser::credential(&headers)?;
    let receipt = state
        .store
        .settle_stale_input_for_browser(&credential, &conversation, &message, &request)
        .await
        .map_err(|error| match error {
            RuntimeStoreError::Unauthorized => unauthorized(),
            RuntimeStoreError::NotFound => {
                Error(StatusCode::NOT_FOUND, "not_found", "Owner input not found")
            }
            RuntimeStoreError::Conflict => Error(
                StatusCode::CONFLICT,
                "stale_input_settlement_conflict",
                "Input is not a stale automatic result in a closed window",
            ),
            RuntimeStoreError::InvalidInput => invalid(),
            _ => Error(
                StatusCode::SERVICE_UNAVAILABLE,
                "stale_input_settlement_unavailable",
                "Stale input settlement unavailable",
            ),
        })?;
    Ok((
        if receipt.duplicate {
            StatusCode::OK
        } else {
            StatusCode::CREATED
        },
        Json(receipt),
    )
        .into_response())
}

#[cfg(test)]
#[path = "tests/stale_inputs_http_tests.rs"]
mod stale_tests;
#[cfg(test)]
#[path = "tests/retired_inputs_http_tests.rs"]
mod tests;
