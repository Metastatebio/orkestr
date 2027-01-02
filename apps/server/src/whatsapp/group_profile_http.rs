//! The owner changes a chat's name or its WhatsApp group's picture.
// - `PUT /api/conversations/{id}/name`: rename the chat, then its group.
// - `PUT /api/conversations/{id}/group-picture`: the chat's Orkestr icon or a given PNG.
// Only the owner's own password sign-in may: other people can be in the group.

use crate::whatsapp::leaf_link::{LeafLinks, LinkError};
use crate::*;
use axum::extract::{rejection::JsonRejection, Path};
use base64::{engine::general_purpose::STANDARD, Engine};
use orkestr_v2_contracts::whatsapp_transport::group::{
    GroupCommand, GroupPictureMime, GroupResult, MAX_GROUP_PICTURE_CHARS,
};
use orkestr_v2_contracts::whatsapp_transport::{DispatchState, FailureCode, WireId};
use orkestr_v2_store_sqlite::{archive_conflicts::ARCHIVED_CONFLICT, ResourceError};
use std::time::Duration;

/// Below the request limit of these routes, so that the owner gets the answer.
const DEADLINE: Duration = Duration::from_secs(45);
/// Picture sides WhatsApp can use; the leaf's browser has to decode them.
const PNG_SIDES: std::ops::RangeInclusive<u32> = 192..=4096;

pub(crate) fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v2/conversations/{id}/name", axum::routing::put(name))
        .route(
            "/api/v2/conversations/{id}/group-picture",
            axum::routing::put(picture)
                .layer(DefaultBodyLimit::max(MAX_GROUP_PICTURE_CHARS + 1024)),
        )
}

fn invalid(message: &'static str) -> Error {
    Error(StatusCode::BAD_REQUEST, "invalid_chat_profile", message)
}
fn failure(error: ResourceError) -> Error {
    match error {
        ResourceError::Conflict(ARCHIVED_CONFLICT) => Error(
            StatusCode::CONFLICT,
            ARCHIVED_CONFLICT,
            "This chat is archived.",
        ),
        error => crate::conversation_resources_http::failure(error),
    }
}

/// Run one change and say what happened to the group.
async fn change(
    links: &LeafLinks,
    account: &str,
    chat_id: &str,
    command: impl FnOnce(WireId) -> GroupCommand,
) -> GroupChange {
    let Ok(chat_id) = WireId::try_from(chat_id.to_owned()) else {
        return GroupChange::Unavailable;
    };
    match links.group(account, command(chat_id), DEADLINE).await {
        Ok(GroupResult::Updated { .. }) => GroupChange::Changed,
        Ok(GroupResult::Failed {
            dispatch: DispatchState::Unknown,
            ..
        })
        | Err(LinkError::Unanswered | LinkError::Invalid) => GroupChange::Unknown,
        Ok(GroupResult::Failed {
            code: FailureCode::ProviderRejected,
            ..
        }) => GroupChange::Refused,
        _ => GroupChange::Unavailable,
    }
}

/// Give a group the Orkestr icon of a chat name.
pub(crate) async fn set_icon(
    links: &LeafLinks,
    account: &str,
    chat_id: &str,
    name: &str,
) -> GroupChange {
    change(links, account, chat_id, |chat_id| {
        GroupCommand::SetGroupPicture {
            chat_id,
            mime: GroupPictureMime::Svg,
            data: STANDARD.encode(thread_icons::svg(name)),
        }
    })
    .await
}

/// The chat's one group on an account Core owns, with the leaf sessions.
async fn group(
    state: &AppState,
    credential: &str,
    owner: &OwnerId,
    conversation: &ConversationId,
) -> Result<Result<(LeafLinks, String, String), GroupChange>, Error> {
    let mut groups = state
        .store
        .conversation_groups(credential, owner, conversation)
        .await
        .map_err(failure)?;
    Ok(match (groups.pop(), groups.is_empty()) {
        (None, _) => Err(GroupChange::NoGroup),
        (Some(_), false) => Err(GroupChange::SeveralGroups),
        (Some((account, chat_id, true)), true) => match state.whatsapp_leaf.as_ref() {
            Some(leaf) => Ok((leaf.links().clone(), account, chat_id)),
            None => Err(GroupChange::Unavailable),
        },
        (Some(_), true) => Err(GroupChange::Unavailable),
    })
}

pub(crate) async fn name(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<ConversationRename>, JsonRejection>,
) -> Result<Json<ConversationProfile>, Error> {
    let credential = browser::password_session(&state, &headers).await?;
    let owner = crate::owner(&state, &headers).await?;
    let conversation = crate::conversation_resources_http::conversation(&id)?;
    let refused = || invalid("A name has 1 to 100 characters on one line");
    let Json(request) = body.map_err(|_| refused())?;
    let name = request.name.trim().to_owned();
    if !whatsapp_chat_name_valid(&name) {
        return Err(refused());
    }
    let group = group(&state, &credential, &owner, &conversation).await?;
    state
        .store
        .rename_conversation(&credential, &owner, &conversation, &name)
        .await
        .map_err(failure)?;
    let group = match group {
        Ok((links, account, chat_id)) => {
            change(&links, &account, &chat_id, |chat_id| {
                GroupCommand::SetGroupSubject {
                    chat_id,
                    title: name.clone(),
                }
            })
            .await
        }
        Err(change) => change,
    };
    Ok(Json(ConversationProfile { name, group }))
}

/// A PNG by its signature and the size in its header.
fn png_usable(data: &str) -> bool {
    let side = |bytes: &[u8]| u32::from_be_bytes(bytes.try_into().unwrap());
    data.len() <= MAX_GROUP_PICTURE_CHARS
        && STANDARD.decode(data).is_ok_and(|png| {
            png.len() > 33
                && png.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR")
                && PNG_SIDES.contains(&side(&png[16..20]))
                && PNG_SIDES.contains(&side(&png[20..24]))
        })
}

pub(crate) async fn picture(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<GroupPictureRequest>, JsonRejection>,
) -> Result<Json<ConversationProfile>, Error> {
    let credential = browser::password_session(&state, &headers).await?;
    let owner = crate::owner(&state, &headers).await?;
    let conversation = crate::conversation_resources_http::conversation(&id)?;
    let refused =
        || invalid("The picture must be a PNG of at most 150 KB, 192 to 4096 pixels a side");
    let Json(request) = body.map_err(|_| refused())?;
    if request.png.as_deref().is_some_and(|png| !png_usable(png)) {
        return Err(refused());
    }
    let group = group(&state, &credential, &owner, &conversation).await?;
    let name = state
        .store
        .sidebar_name(&credential, &owner, &conversation)
        .await
        .map_err(failure)?
        .ok_or_else(|| failure(ResourceError::NotFound))?;
    let group = match (group, request.png) {
        (Ok((links, account, chat_id)), None) => set_icon(&links, &account, &chat_id, &name).await,
        (Ok((links, account, chat_id)), Some(data)) => {
            change(&links, &account, &chat_id, |chat_id| {
                GroupCommand::SetGroupPicture {
                    chat_id,
                    mime: GroupPictureMime::Png,
                    data,
                }
            })
            .await
        }
        (Err(change), _) => change,
    };
    Ok(Json(ConversationProfile { name, group }))
}
