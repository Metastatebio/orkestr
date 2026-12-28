//! The owner's choice for one chat: take part or not, footer or not.
use crate::task_center_http::{output, session};
use crate::*;
use axum::extract::{
    rejection::{JsonRejection, QueryRejection},
    Query,
};
use orkestr_v2_contracts::task_center::*;

pub(crate) fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/api/v2/task-center/enrollment-policy",
            get(policy).put(set_policy),
        )
        .layer(DefaultBodyLimit::max(64 * 1024))
}

fn query(
    value: Result<Query<EnrollmentPolicyQuery>, QueryRejection>,
) -> Result<ConversationId, Error> {
    let Query(query) = value.map_err(|_| ledger_http::invalid())?;
    if query.conversation.0.is_nil() {
        return Err(ledger_http::invalid());
    }
    Ok(query.conversation)
}

async fn policy(
    State(state): State<AppState>,
    headers: HeaderMap,
    conversation: Result<Query<EnrollmentPolicyQuery>, QueryRejection>,
) -> Result<Response, Error> {
    let (owner, credential) = session(&state, &headers).await?;
    state
        .store
        .task_center_enrollment_policy(&credential, &owner, &query(conversation)?)
        .await
        .map(output)
        .map_err(ledger_http::failure)
}

async fn set_policy(
    State(state): State<AppState>,
    headers: HeaderMap,
    conversation: Result<Query<EnrollmentPolicyQuery>, QueryRejection>,
    body: Result<Json<EnrollmentPolicyUpdate>, JsonRejection>,
) -> Result<Response, Error> {
    let (owner, credential) = session(&state, &headers).await?;
    let request = ledger_http::body(body)?;
    if request.conversation != query(conversation)? {
        return Err(ledger_http::invalid());
    }
    state
        .store
        .update_task_center_enrollment_policy(&credential, &owner, &request)
        .await
        .map(output)
        .map_err(ledger_http::failure)
}
