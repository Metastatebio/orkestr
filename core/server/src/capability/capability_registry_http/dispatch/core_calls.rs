use super::*;
use orkestr_v2_store_sqlite::capability_registry::core_calls::{CoreCallSettlement, MAX_RESULT};

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route("/internal/v1/capability-calls/claim", post(claim))
        .route("/internal/v1/capability-calls/settle", post(settle))
        .layer(DefaultBodyLimit::max(MAX_RESULT + 1024))
}

fn broker(
    headers: &HeaderMap,
    peer: DiscoveryPeer,
    policy: &Policy,
) -> Result<DispatchBroker, Error> {
    root_only(headers, peer)?;
    if headers.contains_key(AGENT_TIMER_GRANT_HEADER) || headers.contains_key(SETTLE_TOKEN_HEADER) {
        return Err(unauthorized());
    }
    let mut values = headers.get_all(BROKER_HEADER).iter();
    let bearer = values
        .next()
        .and_then(|value| value.to_str().ok())
        .filter(|value| hex64(value));
    let bearer = bearer
        .filter(|_| values.next().is_none())
        .ok_or_else(unauthorized)?;
    let digest = broker_digest(bearer);
    let entry = policy
        .brokers
        .iter()
        .find(|entry| entry.digest.as_str() == digest && entry.purpose == PURPOSE && !entry.revoked)
        .ok_or_else(unauthorized)?;
    policy.authenticate(bearer, &entry.owner)
}

async fn claim(
    State(state): State<AppState>,
    Extension(records): Extension<RecordSource>,
    headers: HeaderMap,
    peer: DiscoveryPeer,
) -> Result<Response, Error> {
    let records = records.open()?;
    let (policy, _guard) = records.dispatch_policy().map_err(failure)?;
    let broker = broker(&headers, peer, &policy)?;
    let claim = state
        .store
        .claim_core_call(&broker.owner)
        .await
        .map_err(failure)?;
    Ok(reply(serde_json::json!({"claim": claim})))
}

async fn settle(
    State(state): State<AppState>,
    Extension(records): Extension<RecordSource>,
    headers: HeaderMap,
    peer: DiscoveryPeer,
    value: Result<Json<CoreCallSettlement>, JsonRejection>,
) -> Result<Response, Error> {
    let custody = records.open()?;
    let (policy, _guard) = custody.dispatch_policy().map_err(failure)?;
    let broker = broker(&headers, peer, &policy)?;
    let value = body(value)?;
    let unit = format!("orkestr-cap-{}.service", value.id);
    if !records.unit_stopped(&unit).await {
        return Err(failure(ResourceError::Conflict(
            "core_call_stop_unverified",
        )));
    }
    state
        .store
        .settle_core_call(&broker.owner, value)
        .await
        .map_err(failure)?;
    Ok(reply(serde_json::json!({"settled": true})))
}
