//! The owner's list of every desk on the host: runtime state from the host's desk service,
//! holders from Core. Listing never acquires a lease.
use crate::archived_history_http::owner_credential;
use crate::conversation_resources_http::{conversation, failure, invalid};
use crate::desktop_host::{Desk, Verb, FRESH};
use crate::desktop_http::idle_cutoff;
use crate::*;
use axum::extract::{
    rejection::{JsonRejection, QueryRejection},
    Path, Query,
};
use orkestr_v2_contracts::{
    DesktopInventory, DesktopLeaseHolder, DesktopReservationKind, DesktopResource,
};
use orkestr_v2_store_sqlite::DesktopCaller;
use serde_json::json;
use std::time::Duration;

pub(crate) fn router() -> Router<AppState> {
    Router::new().route("/api/v2/desktops", get(list)).route(
        "/api/v2/conversations/{id}/desktops/{slug}/reset",
        post(reset),
    )
}
/// The host's desk with Core's live lease on it, if any.
pub(crate) fn resource(desk: &Desk, leases: &[DesktopLeaseHolder]) -> DesktopResource {
    let lease = leases.iter().find(|l| l.desktop_slug == desk.slug);
    DesktopResource {
        slug: desk.slug.clone(),
        label: desk.label.clone(),
        state: desk.state.clone(),
        lease_state: if lease.is_some() {
            "reserved"
        } else {
            "unreserved"
        }
        .into(),
        holder: lease.map(|l| l.chat.clone()),
        expires_at: lease.and_then(|l| l.expires_at.clone()),
        reservation: None,
        owner_viewer: None,
    }
}
#[derive(serde::Deserialize)]
struct InventoryQuery {
    #[serde(default)]
    refresh: bool,
}

async fn list(
    State(state): State<AppState>,
    headers: HeaderMap,
    query: Result<Query<InventoryQuery>, QueryRejection>,
) -> Result<Response, Error> {
    let (owner, credential) = owner_credential(&state, &headers).await?;
    let Query(query) = query.map_err(|_| invalid())?;
    let sample = state
        .desktop_host
        .desks(if query.refresh { Duration::ZERO } else { FRESH })
        .await?;
    // Holders are read after the host answered, with the credential checked again.
    let bindings = state
        .store
        .desktop_resource_bindings(&credential, &owner)
        .await
        .map_err(failure)?;
    let leases = state
        .store
        .owner_desktop_leases(&credential, &owner, idle_cutoff())
        .await
        .map_err(failure)?;
    let mut resources: Vec<_> = sample.desks.iter().map(|d| resource(d, &leases)).collect();
    // Alongside the lease of the current step, the reservation between steps and the owner's
    // viewing window.
    for view in state
        .store
        .owner_desktop_reservations(&credential, &owner)
        .await
        .map_err(failure)?
    {
        if let Some(desk) = resources.iter_mut().find(|desk| desk.slug == view.desk) {
            if view.kind == DesktopReservationKind::OwnerViewer {
                desk.owner_viewer = Some(view);
            } else {
                desk.reservation = Some(view);
            }
        }
    }
    Ok(Json(DesktopInventory {
        schema_version: 1,
        resources,
        bindings,
        observed_at_ms: sample.observed_at_ms,
    })
    .into_response())
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ResetRequest {
    fencing_token: String,
    confirm: bool,
}
async fn reset(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, slug)): Path<(String, String)>,
    request: Result<Json<ResetRequest>, JsonRejection>,
) -> Result<Response, Error> {
    let (owner, credential) = owner_credential(&state, &headers).await?;
    let Json(request) = request.map_err(|_| invalid())?;
    if !request.confirm
        || !desktop_slug_valid(&slug)
        || !fencing_token_valid(&request.fencing_token)
    {
        return Err(invalid());
    }
    let conversation = conversation(&id)?;
    let caller = DesktopCaller::Owner {
        credential: &credential,
        owner: &owner,
    };
    // Restarts a desk only under the chat's own live lease on it.
    let _settled = state.desktop_host.settle(&slug).await;
    state
        .store
        .desktop_lease_live(
            caller,
            &conversation,
            &slug,
            &request.fencing_token,
            idle_cutoff(),
        )
        .await
        .map_err(failure)?;
    state.desktop_host.act(&slug, Verb::Restart).await?;
    Ok(Json(json!({"reset":true})).into_response())
}
#[cfg(test)]
mod http_tests {
    use crate::conversation_resources_http::tests::{case, send};
    #[tokio::test]
    async fn global_inventory_and_reset_require_owner_and_reset_requires_a_fence() {
        let c = case().await;
        let (status, _) = send(&c.state, "GET", "/api/v2/desktops", &[], "").await;
        assert_eq!(status, 401);
        let auth = c.auth();
        let (status, _) = send(&c.state, "GET", "/api/v2/desktops", &[&auth], "").await;
        assert_eq!(status, 503);
        let path = c.path("/desktops/desk-a/reset");
        let (status, _) = send(
            &c.state,
            "POST",
            &path,
            &[],
            r#"{"fencing_token":"synthetic-fence-token","confirm":true}"#,
        )
        .await;
        assert_eq!(status, 401);
        let (status, _) = send(
            &c.state,
            "POST",
            &path,
            &[&auth],
            r#"{"fencing_token":"synthetic-fence-token","confirm":false}"#,
        )
        .await;
        assert_eq!(status, 400);
        let (status, _) = send(
            &c.state,
            "POST",
            &path,
            &[&auth],
            r#"{"fencing_token":"synthetic-fence-token","confirm":true}"#,
        )
        .await;
        assert_ne!(status, 200);
    }
}
