//! "New WhatsApp chat": the WhatsApp Web leaf creates the group (`create_group`, idempotent
//! per request id) and Core enrolls the chat's binding. The stored stage integers keep their
//! order from the time of the older runtime:
//!
//! | Stage | Here |
//! | --- | --- |
//! | 0 `conversation` | the conversation keyed by the request id |
//! | 1 `settings` | provider, model and effort |
//! | 2 `v1_thread` | nothing is created |
//! | 3 `group` | the leaf reported the group of this request |
//! | 4 `adapter_binding` | agent-timer grant, rules file and the Core binding (ingress binding, owner aliases, egress binding) |
//! | 5 `relay_pending` | passed over |
//! | 6 `ready` | the binding is enrolled and the group is known |
//!
//! A provision stores the Core binding id as `remote_thread_id` and
//! `whatsapp-core:<binding id>` as `v1_thread_id`. No thread id of the older runtime contains
//! `:`, so the two never collide. Its owner aliases are the configured principals and the
//! owner's WhatsApp addresses added to the group, all with participant `owner` and label
//! `Owner`, and no member aliases.
use super::{failure, invalid, request_key, unconfigured};
use crate::archived_history_http::owner_credential;
use crate::whatsapp::group_profile_http::set_icon;
use crate::whatsapp::leaf_link::{LeafLinks, LinkError};
use crate::whatsapp_chats::{self as chats, StageError, WhatsAppChats};
use crate::*;
use axum::extract::Path;
use orkestr_v2_application::StoreError;
use orkestr_v2_contracts::whatsapp_transport::group::{GroupCommand, GroupMember, GroupResult};
use orkestr_v2_contracts::whatsapp_transport::{DispatchState, WireId};
use orkestr_v2_store_sqlite::whatsapp_switch::{
    ManifestAlias, ManifestBinding, ManifestChatKind, ManifestRole,
};
use orkestr_v2_store_sqlite::{ResourceError, WhatsAppChatIdentity};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::time::Duration;

/// Prefix of `v1_thread_id` for provisions of the Core route.
pub(crate) const THREAD_PREFIX: &str = "whatsapp-core:";
/// The leaf may settle an earlier attempt by reading groups back first.
const GROUP_DEADLINE: Duration = Duration::from_secs(90);
const MEMBERS_DEADLINE: Duration = Duration::from_secs(30);
/// Participant and label of a new chat's owner aliases.
pub(crate) const OWNER_PARTICIPANT: &str = "owner";
pub(crate) const OWNER_LABEL: &str = "Owner";

/// The configured account while Core owns its route, with its leaf sessions.
pub(crate) struct CoreRoute {
    pub account: String,
    pub links: LeafLinks,
}

fn store_unavailable() -> Error {
    failure(ResourceError::Unavailable)
}

/// `Some` while the route selector's account belongs to Core.
pub(crate) async fn route(state: &AppState) -> Result<Option<CoreRoute>, Error> {
    let Some(leaf) = state.whatsapp_leaf.as_ref() else {
        return Ok(None);
    };
    let Some(account) = leaf.account() else {
        return Ok(None);
    };
    let report = state
        .store
        .whatsapp_route_report(account)
        .await
        .map_err(|_| store_unavailable())?;
    Ok(
        (report.owner.as_deref() == Some("core")).then(|| CoreRoute {
            account: account.to_owned(),
            links: leaf.links().clone(),
        }),
    )
}

/// Whether the provision was begun by Core, not by the retired adapter route.
pub(crate) fn is_core(provision: &WhatsAppChatProvision) -> bool {
    provision
        .v1_thread_id
        .strip_prefix(THREAD_PREFIX)
        .is_some_and(|binding| binding == provision.remote_thread_id)
}

/// The Core binding of a new chat.
pub(crate) fn binding(
    config: &WhatsAppChats,
    conversation: &str,
    binding_id: &str,
    chat_id: &str,
) -> ManifestBinding {
    ManifestBinding {
        binding_id: binding_id.to_owned(),
        chat_id: chat_id.to_owned(),
        chat_kind: ManifestChatKind::Group,
        conversation_id: conversation.to_owned(),
        pending_limit: config.max_outstanding_inputs() as u16,
        attachments_enabled: config.attachments(),
        instructions_path: None,
        label_owner: false,
        egress_policy: None,
        // Every form is the one owner. An address named in both lists counts once.
        aliases: config
            .allowed_principals()
            .iter()
            .chain(config.participants())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|sender| ManifestAlias {
                sender_id: sender.clone(),
                participant_id: OWNER_PARTICIPANT.into(),
                role: ManifestRole::Owner,
                label: OWNER_LABEL.into(),
            })
            .collect(),
    }
}

/// Whether a message the owner types in WhatsApp can reach the binding: the
/// leaf reports senders only as `@c.us` or `@lid`.
fn has_owner_address(binding: &ManifestBinding) -> bool {
    binding.aliases.iter().any(|alias| {
        alias.role == ManifestRole::Owner
            && (alias.sender_id.ends_with("@c.us") || alias.sender_id.ends_with("@lid"))
    })
}

fn wire(value: &str) -> Result<WireId, StageError> {
    WireId::try_from(value.to_owned()).map_err(|_| StageError("whatsapp_group_failed"))
}

/// Stage 3: the leaf creates the request's group, or reports the one it
/// already created for this request id.
pub(crate) async fn create_group(
    route: &CoreRoute,
    config: &WhatsAppChats,
    request_key: &str,
    name: &str,
) -> Result<String, StageError> {
    let participants = config
        .participants()
        .iter()
        .map(|p| wire(p))
        .collect::<Result<Vec<_>, _>>()?;
    let command = GroupCommand::CreateGroup {
        request_id: wire(request_key)?,
        title: name.to_owned(),
        admins: participants.clone(),
        participants,
    };
    if !command.is_valid() {
        return Err(StageError("whatsapp_group_failed"));
    }
    match route
        .links
        .group(&route.account, command, GROUP_DEADLINE)
        .await
    {
        Ok(GroupResult::Created { chat_id, .. }) => Ok(chat_id.as_str().to_owned()),
        Ok(GroupResult::Failed {
            dispatch: DispatchState::Unknown,
            ..
        }) => Err(StageError("whatsapp_group_outcome_unknown")),
        Ok(_) => Err(StageError("whatsapp_group_failed")),
        Err(LinkError::NoSession) => Err(StageError("whatsapp_leaf_unavailable")),
        // Written without a result: the leaf journal settles it on the retry.
        Err(LinkError::Unanswered | LinkError::Invalid) => {
            Err(StageError("whatsapp_group_unconfirmed"))
        }
    }
}

/// Stage 4 and `ready`: enroll the chat's binding (a replay changes nothing).
pub(crate) async fn enroll(
    state: &AppState,
    route: &CoreRoute,
    owner: &OwnerId,
    binding: &ManifestBinding,
) -> Result<(), StageError> {
    match state
        .store
        .enroll_whatsapp_binding(&route.account, owner, binding)
        .await
    {
        Ok(_) => bind_egress(state, binding).await,
        Err(StoreError::Conflict | StoreError::NotFound) => {
            Err(StageError("whatsapp_binding_refused"))
        }
        Err(StoreError::Archived) => Err(StageError("conversation_archived")),
        Err(StoreError::Invalid) => Err(StageError("whatsapp_binding_invalid")),
        Err(_) => Err(StageError("store_unavailable")),
    }
}

/// A chat created after the cut needs its own egress route and grant, or its
/// output stays silent: bind it into the running authority (a start binds the
/// open cut's members instead).
async fn bind_egress(state: &AppState, binding: &ManifestBinding) -> Result<(), StageError> {
    let Some(shared) = state.whatsapp_leaf.as_ref().and_then(|leaf| leaf.egress()) else {
        return Ok(());
    };
    let conversation = binding
        .conversation_id
        .parse()
        .map_err(|_| StageError("whatsapp_binding_invalid"))?;
    shared
        .add_binding(
            &binding.binding_id,
            orkestr_v2_contracts::ConversationId(conversation),
        )
        .await
        .map_err(|_| StageError("whatsapp_egress_bind_failed"))
}

/// Create or continue. Answers `201` once the chat is ready, otherwise `202` with the failed stage's code.
pub(super) async fn create(
    state: AppState,
    owner: OwnerId,
    credential: String,
    request: WhatsAppChatRequest,
    route: CoreRoute,
) -> Result<Response, Error> {
    let Some(config) = state.whatsapp_chats.clone() else {
        return Err(unconfigured());
    };
    if request.provider == ConversationProvider::Claude && !state.claude_turns {
        return Err(Error(
            StatusCode::CONFLICT,
            "provider_unavailable",
            "Claude turns are not installed on this server",
        ));
    }
    let _running = config.lock.lock().await;
    // Stage 0: the conversation, keyed by the request id.
    let (conversation, _) = state
        .store
        .create_conversation_authenticated(
            &credential,
            &ConversationInput {
                client_request_id: request.client_request_id.clone(),
                name: request.name.clone(),
            },
        )
        .await
        .map_err(|error| match error {
            orkestr_v2_application::runtime::RuntimeStoreError::Conflict => Error(
                StatusCode::CONFLICT,
                "whatsapp_chat_conflict",
                "This request id is already used for another chat",
            ),
            orkestr_v2_application::runtime::RuntimeStoreError::Unauthorized => unauthorized(),
            _ => invalid(),
        })?;
    let binding_id = Uuid::new_v4().to_string();
    let mut provision = state
        .store
        .begin_whatsapp_chat(
            &credential,
            &owner,
            &WhatsAppChatIdentity {
                request_key: request.client_request_id.clone(),
                conversation_id: conversation.conversation_id.clone(),
                name: request.name.clone(),
                v1_thread_id: format!("{THREAD_PREFIX}{binding_id}"),
                remote_thread_id: binding_id,
                workspace: request.workspace.clone(),
            },
        )
        .await
        .map_err(failure)?;
    let key = provision.client_request_id.clone();
    let advance = |stage: WhatsAppChatStage, chat: Option<String>, error: Option<&'static str>| {
        let (store, credential, owner, key) = (
            state.store.clone(),
            credential.clone(),
            owner.clone(),
            key.clone(),
        );
        async move {
            store
                .advance_whatsapp_chat(&credential, &owner, &key, stage, chat.as_deref(), error)
                .await
                .map_err(failure)
        }
    };
    let outcome: Result<(), (WhatsAppChatStage, StageError)> = async {
        use WhatsAppChatStage as S;
        if provision.stage < S::Settings {
            let current = state
                .store
                .conversation_settings(&credential, &owner, &provision.conversation_id)
                .await
                .map_err(|_| (S::Conversation, StageError("settings_unavailable")))?;
            if current.revision == 0 {
                let mut settings = request.settings();
                if settings.provider == ConversationProvider::Codex && settings.model.is_none() {
                    settings.model = Some(orkestr_v2_store_sqlite::codex_default_model());
                }
                state
                    .store
                    .update_conversation_settings(
                        &credential,
                        &owner,
                        &provision.conversation_id,
                        &settings,
                    )
                    .await
                    .map_err(|_| (S::Conversation, StageError("settings_refused")))?;
            }
            provision = advance(S::Settings, None, None)
                .await
                .map_err(|_| (S::Conversation, StageError("store_unavailable")))?;
        }
        // Begun on the adapter route and no group recorded: that route may
        // still have created one, so an operator decides.
        if !is_core(&provision) && provision.chat_id.is_none() {
            return Err((provision.stage, StageError("whatsapp_route_changed")));
        }
        // Checked before the group exists: a chat that would refuse its owner's
        // messages is never created, nor reported ready.
        if provision.stage < S::Ready && !has_owner_address(&binding(&config, "", "", "")) {
            return Err((
                provision.stage,
                StageError("whatsapp_owner_address_missing"),
            ));
        }
        if provision.stage < S::V1Thread {
            provision = advance(S::V1Thread, None, None)
                .await
                .map_err(|_| (S::Settings, StageError("store_unavailable")))?;
        }
        if provision.chat_id.is_none()
            && !orkestr_v2_store_sqlite::whatsapp_switch::whatsapp_chat_enrollable(
                &state.store,
                &owner,
                &route.account,
            )
            .await
            .unwrap_or(false)
        {
            // Refuse before the group exists: no orphan chat.
            return Err((S::V1Thread, StageError("whatsapp_default_policy_missing")));
        }
        if provision.chat_id.is_none() {
            let chat = create_group(&route, &config, &key, &provision.name)
                .await
                .map_err(|e| (S::V1Thread, e))?;
            provision = advance(S::Group, Some(chat), None)
                .await
                .map_err(|_| (S::V1Thread, StageError("whatsapp_group_not_recorded")))?;
        }
        let chat_id = provision.chat_id.clone().expect("group recorded above");
        let conversation = provision.conversation_id.to_string();
        let core_binding = binding(
            &config,
            &conversation,
            &provision.remote_thread_id,
            &chat_id,
        );
        if provision.stage < S::AdapterBinding {
            // The agent timer grant before the rules that name it, issued
            // once, kept on a retry. The new group holds only the owner's numbers:
            // owner-only timer caps, unless the owner already chose a cap.
            if let Some(path) = chats::timer_grant_path(&config, &conversation) {
                use crate::conversation_grants::{install, Grant, Revoked};
                let refused = |_| (S::Group, StageError("agent_timer_grant_failed"));
                let grant = install(
                    &state.store,
                    &credential,
                    &owner,
                    &provision.conversation_id,
                    &path,
                    Revoked::Reissue,
                )
                .await
                .map_err(|e| (S::Group, e))?;
                if !matches!(grant, Grant::Present | Grant::Issued) {
                    return Err((S::Group, StageError("agent_timer_grant_failed")));
                }
                state
                    .store
                    .default_agent_timer_limits_owner_only(
                        &credential,
                        &owner,
                        &provision.conversation_id,
                    )
                    .await
                    .map_err(refused)?;
            }
            chats::write_rules(
                &config,
                &conversation,
                &provision.v1_thread_id,
                &chat_id,
                &provision.name,
            )
            .map_err(|e| (S::Group, e))?;
            enroll(&state, &route, &owner, &core_binding)
                .await
                .map_err(|e| (S::Group, e))?;
            provision = advance(S::AdapterBinding, None, None)
                .await
                .map_err(|_| (S::Group, StageError("store_unavailable")))?;
        }
        if provision.stage < S::Ready {
            // A provision that reached its binding elsewhere is ready only
            // once Core holds the same binding.
            enroll(&state, &route, &owner, &core_binding)
                .await
                .map_err(|e| (provision.stage, e))?;
            provision = advance(S::Ready, None, None)
                .await
                .map_err(|_| (S::AdapterBinding, StageError("store_unavailable")))?;
            tokio::spawn(new_group_icon(
                route.links.clone(),
                route.account.clone(),
                config.clone(),
                chat_id,
                provision.name.clone(),
            ));
        }
        Ok(())
    }
    .await;
    let status = match outcome {
        Ok(()) => StatusCode::CREATED,
        Err((stage, StageError(code))) => {
            if let Ok(value) = advance(stage, None, Some(code)).await {
                provision = value;
            }
            StatusCode::ACCEPTED
        }
    };
    if !provision.is_valid() {
        return Err(failure(ResourceError::Unavailable));
    }
    Ok((status, Json(provision)).into_response())
}

/// One member of a new chat's group and whether it is an owner account.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ChatMember {
    pub participant_id: String,
    pub admin: bool,
    pub owner: bool,
}

/// `GET /api/v2/whatsapp-chats/{request}/members`.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ChatMembers {
    /// The chat's present name; the provision keeps the one it was created with.
    #[serde(default)]
    pub name: String,
    pub chat_id: String,
    pub creator_id: Option<String>,
    pub members: Vec<ChatMember>,
    /// Every member is the creating account or a configured owner number.
    pub owner_only: bool,
    /// The chat accepts messages from an owner's WhatsApp address.
    #[serde(default)]
    pub owner_sender: bool,
    /// The status footer is shown; `None` while the chat has no stored policy.
    #[serde(default)]
    pub status_footer: Option<bool>,
    /// The line with goals, tasks and questions is shown.
    #[serde(default)]
    pub task_line: Option<bool>,
}

/// The owner-only test of the finish helper on the leaf's metadata: owner
/// accounts are the configured owner numbers and the group's creator, the
/// account Core created the group with.
pub(crate) fn chat_members(
    config: &WhatsAppChats,
    chat_id: &str,
    creator: Option<&WireId>,
    members: &[GroupMember],
) -> ChatMembers {
    let owner = |id: &str| {
        config.participants().iter().any(|p| p == id) || creator.is_some_and(|c| c.as_str() == id)
    };
    let members: Vec<ChatMember> = members
        .iter()
        .map(|member| ChatMember {
            participant_id: member.participant_id.as_str().to_owned(),
            admin: member.admin,
            owner: owner(member.participant_id.as_str()),
        })
        .collect();
    ChatMembers {
        name: String::new(),
        chat_id: chat_id.to_owned(),
        creator_id: creator.map(|c| c.as_str().to_owned()),
        owner_only: !members.is_empty() && members.iter().all(|m| m.owner),
        owner_sender: false,
        status_footer: None,
        task_line: None,
        members,
    }
}

/// Give a chat that just became ready its icon, once and outside the request. A
/// failure changes nothing: the owner can set the picture later. Groups with
/// other people are never changed without the owner asking for it.
async fn new_group_icon(
    links: LeafLinks,
    account: String,
    config: Arc<WhatsAppChats>,
    chat_id: String,
    name: String,
) {
    let Ok(id) = WireId::try_from(chat_id.clone()) else {
        return;
    };
    let command = GroupCommand::GroupMetadata { chat_id: id };
    let owner_only = match links.group(&account, command, MEMBERS_DEADLINE).await {
        Ok(GroupResult::Metadata {
            creator_id,
            members,
            ..
        }) => chat_members(&config, &chat_id, creator_id.as_ref(), &members).owner_only,
        _ => false,
    };
    let change = if owner_only {
        set_icon(&links, &account, &chat_id, &name).await
    } else {
        GroupChange::Unavailable
    };
    if change != GroupChange::Changed {
        eprintln!("whatsapp_new_chat_picture owner_only={owner_only} state={change:?}");
    }
}

fn not_core() -> Error {
    Error(
        StatusCode::CONFLICT,
        "whatsapp_route_not_core",
        "Core does not own the WhatsApp route",
    )
}

/// Read a new chat's group members through the leaf (finish helper step
/// `members`). Only while Core owns the route.
pub(super) async fn members(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(request): Path<String>,
) -> Result<Response, Error> {
    let (owner, credential) = owner_credential(&state, &headers).await?;
    let key = request_key(&request)?;
    let provision = state
        .store
        .whatsapp_chats(&credential, &owner)
        .await
        .map_err(failure)?
        .into_iter()
        .find(|p| p.client_request_id == key)
        .ok_or_else(|| failure(ResourceError::NotFound))?;
    let Some(config) = state.whatsapp_chats.clone() else {
        return Err(unconfigured());
    };
    let Some(chat_id) = provision.chat_id else {
        return Err(Error(
            StatusCode::CONFLICT,
            "whatsapp_chat_no_group",
            "The chat has no WhatsApp group yet",
        ));
    };
    let binding = state
        .store
        .enrolled_whatsapp_binding(&provision.remote_thread_id)
        .await
        .map_err(|_| store_unavailable())?
        .filter(|binding| {
            binding.owner_id == owner.to_string()
                && binding.binding.conversation_id == provision.conversation_id.to_string()
                && binding.binding.chat_id == chat_id
                && binding.binding.chat_kind == ManifestChatKind::Group
                && binding.state == "enabled"
                && binding.egress_matches
        })
        .ok_or_else(|| failure(ResourceError::NotFound))?;
    let name = state
        .store
        .sidebar_name(&credential, &owner, &provision.conversation_id)
        .await
        .map_err(failure)?
        .unwrap_or(provision.name);
    let status_footer = state
        .store
        .whatsapp_status_footer(&owner, &provision.conversation_id)
        .await
        .map_err(|_| store_unavailable())?;
    let task_line = state
        .store
        .ledger_task_line(&owner, &provision.conversation_id)
        .await
        .map_err(failure)?;
    let Some(leaf) = state.whatsapp_leaf.as_ref() else {
        return Err(not_core());
    };
    if state
        .store
        .whatsapp_route_report(&binding.account_id)
        .await
        .map_err(|_| store_unavailable())?
        .owner
        .as_deref()
        != Some("core")
    {
        return Err(not_core());
    }
    let command = GroupCommand::GroupMetadata {
        chat_id: WireId::try_from(chat_id.clone()).map_err(|_| invalid())?,
    };
    let unreadable = || {
        Error(
            StatusCode::BAD_GATEWAY,
            "whatsapp_group_unreadable",
            "The WhatsApp group could not be read",
        )
    };
    match leaf
        .links()
        .group(&binding.account_id, command, MEMBERS_DEADLINE)
        .await
    {
        Ok(GroupResult::Metadata {
            creator_id,
            members,
            ..
        }) => Ok(Json(ChatMembers {
            name,
            owner_sender: has_owner_address(&binding.binding),
            status_footer,
            task_line: Some(task_line),
            ..chat_members(&config, &chat_id, creator_id.as_ref(), &members)
        })
        .into_response()),
        Err(LinkError::NoSession) => Err(Error(
            StatusCode::SERVICE_UNAVAILABLE,
            "whatsapp_leaf_unavailable",
            "No WhatsApp session is connected",
        )),
        _ => Err(unreadable()),
    }
}

#[cfg(test)]
#[path = "whatsapp_chats_core_tests.rs"]
mod tests;
