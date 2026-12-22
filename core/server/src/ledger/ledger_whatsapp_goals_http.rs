use super::*;
use orkestr_v2_contracts::ledger::whatsapp_goals::{
    WhatsappGoalCommandRequest, WhatsappGoalSource, WhatsappGoals, WhatsappGoalsFooter,
};

#[derive(serde::Serialize)]
struct GoalsResponse<'a> {
    #[serde(flatten)]
    page: &'a WhatsappGoals,
    summary: &'a WhatsappGoalsFooter,
}

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/api/v2/conversations/{id}/ledger/whatsapp/goals",
            get(goals),
        )
        .route(
            "/api/v2/conversations/{id}/ledger/whatsapp/goals/commands",
            post(command),
        )
        .route(
            "/api/v2/conversations/{id}/ledger/whatsapp/goals/sources",
            post(source),
        )
}

async fn goals(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, Error> {
    let (owner, credential) = owner_credential(&state, &headers).await?;
    let page = state
        .store
        .ledger_whatsapp_goals(&credential, &owner, &conversation(&id)?)
        .await
        .map_err(adapter_failure)?;
    let response = GoalsResponse {
        page: &page,
        summary: &page.footer,
    };
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(response)).into_response())
}

/// Register the owner's goal action as a retired Core message. The returned
/// `message_id` is the `source_message_id` of the matching `/commands` call.
async fn source(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    request: Result<Json<WhatsappGoalSource>, JsonRejection>,
) -> Result<Response, Error> {
    let (owner, credential) = owner_credential(&state, &headers).await?;
    let (message_id, duplicate) = state
        .store
        .ledger_whatsapp_goal_source(&credential, &owner, &conversation(&id)?, &body(request)?)
        .await
        .map_err(adapter_failure)?;
    let status = if duplicate {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    Ok((
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({"message_id": message_id})),
    )
        .into_response())
}

async fn command(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    request: Result<Json<WhatsappGoalCommandRequest>, JsonRejection>,
) -> Result<Response, Error> {
    let (owner, credential) = owner_credential(&state, &headers).await?;
    let envelope = body(request)?.into();
    let receipt = state
        .store
        .ledger_whatsapp_goal_command(&credential, &owner, &conversation(&id)?, &envelope)
        .await
        .map_err(adapter_failure)?;
    let status = if receipt.duplicate {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    Ok((status, [(header::CACHE_CONTROL, "no-store")], Json(receipt)).into_response())
}

pub(super) fn adapter_failure(error: ResourceError) -> Error {
    if matches!(error, ResourceError::Unauthorized) {
        Error(
            StatusCode::FORBIDDEN,
            "adapter_required",
            "Adapter session required",
        )
    } else {
        failure(error)
    }
}
