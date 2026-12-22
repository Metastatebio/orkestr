use super::super::tests as legacy;
use super::super::{create, directory, relay_registered};
use super::*;
use crate::whatsapp::leaf_link::{FrameWriter, LeafHandle, LeafLink};
use axum::body::to_bytes;
use orkestr_v2_contracts::whatsapp_transport::group::{GroupEnvelopeV1, GroupSource};
use orkestr_v2_contracts::whatsapp_transport::{Decimal, FailureCode};
use orkestr_v2_store_sqlite::whatsapp_switch::{RouteManifest, RouteOwner, MANIFEST_FORMAT};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc as StdArc, Mutex as StdMutex};
use tokio::io::AsyncReadExt;

const ACCOUNT: &str = "fixture-sender";
const GROUP: &str = "120000000000000001@g.us";

/// How the fake leaf answers the next `create_group`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Next {
    Answer,
    /// Creates the group, then the connection drops before the result.
    CreateThenDrop,
    /// Reports an outcome it cannot prove.
    Unknown,
}

/// A leaf with the journal semantics of the real one: one group per request.
struct FakeLeaf {
    next: StdMutex<Next>,
    groups: StdMutex<HashMap<String, String>>,
    provider_creates: StdMutex<usize>,
    commands: StdMutex<Vec<GroupCommand>>,
}

impl FakeLeaf {
    fn new() -> StdArc<Self> {
        StdArc::new(Self {
            next: StdMutex::new(Next::Answer),
            groups: StdMutex::new(HashMap::new()),
            provider_creates: StdMutex::new(0),
            commands: StdMutex::new(Vec::new()),
        })
    }

    fn creates(&self) -> usize {
        *self.provider_creates.lock().unwrap()
    }

    fn create_commands(&self) -> usize {
        self.commands
            .lock()
            .unwrap()
            .iter()
            .filter(|c| matches!(c, GroupCommand::CreateGroup { .. }))
            .count()
    }

    fn answer(&self, command: &GroupCommand) -> (Option<GroupResult>, bool) {
        self.commands.lock().unwrap().push(command.clone());
        let member = |id: &str, admin: bool| GroupMember {
            participant_id: id.to_owned().try_into().unwrap(),
            admin,
        };
        match command {
            GroupCommand::CreateGroup { request_id, .. } => {
                let next = std::mem::replace(&mut *self.next.lock().unwrap(), Next::Answer);
                if next == Next::Unknown {
                    return (
                        Some(GroupResult::Failed {
                            code: FailureCode::TransportTimeout,
                            dispatch: DispatchState::Unknown,
                        }),
                        false,
                    );
                }
                let mut groups = self.groups.lock().unwrap();
                let source = if groups.contains_key(request_id.as_str()) {
                    GroupSource::Journal
                } else {
                    *self.provider_creates.lock().unwrap() += 1;
                    let chat = format!("1200000000000000{:02}@g.us", groups.len() + 1);
                    groups.insert(request_id.as_str().to_owned(), chat);
                    GroupSource::Provider
                };
                if next == Next::CreateThenDrop {
                    return (None, true);
                }
                let result = GroupResult::Created {
                    request_id: request_id.clone(),
                    chat_id: groups[request_id.as_str()].clone().try_into().unwrap(),
                    source,
                    members: vec![
                        member("10000000009@c.us", true),
                        member("10000000001@c.us", true),
                    ],
                };
                (Some(result), false)
            }
            GroupCommand::GroupMetadata { chat_id } => {
                let mut members = vec![
                    member("10000000009@c.us", true),
                    member("10000000001@c.us", true),
                ];
                if chat_id.as_str() != GROUP {
                    members.push(member("10000000077@c.us", false));
                }
                (
                    Some(GroupResult::Metadata {
                        chat_id: chat_id.clone(),
                        creator_id: Some("10000000009@c.us".to_owned().try_into().unwrap()),
                        members,
                    }),
                    false,
                )
            }
        }
    }
}

/// Connect the fake leaf as a granted session of `ACCOUNT`.
fn connect(handle: &LeafHandle, leaf: StdArc<FakeLeaf>, epoch: u64) -> Arc<LeafLink> {
    connect_account(handle, ACCOUNT, leaf, epoch)
}

fn connect_account(
    handle: &LeafHandle,
    account: &str,
    leaf: StdArc<FakeLeaf>,
    epoch: u64,
) -> Arc<LeafLink> {
    let (core, mut wire) = tokio::io::duplex(1 << 16);
    let link = Arc::new(LeafLink::new(
        account.to_owned().try_into().unwrap(),
        Decimal::try_from(epoch.to_string()).unwrap(),
        FrameWriter::new(core),
    ));
    handle.links().register(link.clone());
    let (links, served) = (handle.links().clone(), link.clone());
    tokio::spawn(async move {
        loop {
            let Ok(size) = wire.read_u32().await else {
                return;
            };
            assert_eq!(wire.read_u32().await.unwrap(), 0);
            let mut body = vec![0; size as usize];
            wire.read_exact(&mut body).await.unwrap();
            let Ok(GroupEnvelopeV1::GroupCommand {
                command_id,
                command,
                session_epoch,
                ..
            }) = serde_json::from_slice(&body)
            else {
                panic!("the leaf received a frame that is not a group command");
            };
            assert_eq!(session_epoch.as_str(), epoch.to_string());
            let (result, drop) = leaf.answer(&command);
            if drop {
                links.remove(&served);
                return;
            }
            served.resolve(&command_id, result.unwrap());
        }
    });
    link
}

struct CoreFixture {
    root: std::path::PathBuf,
    state: AppState,
    headers: HeaderMap,
    handle: LeafHandle,
    rules_dir: std::path::PathBuf,
    grant_dir: std::path::PathBuf,
    owner: OwnerId,
    credential: String,
}

/// The new-chat config, and a Core-owned route whose manifest holds one
/// existing chat. No older runtime client is configured.
async fn core_fixture() -> CoreFixture {
    let (root, mut state, headers) = legacy::fixture().await;
    let credential = browser::credential(&headers).unwrap_or_else(|e| panic!("{}", e.1));
    let owner = browser::owner(&state, &headers)
        .await
        .unwrap_or_else(|e| panic!("{}", e.1));
    let rules_dir = root.join("rules");
    std::fs::create_dir(&rules_dir).unwrap();
    let grant_dir = root.join("grants");
    state.whatsapp_chats = Some(Arc::new(
        chats::synthetic("http://127.0.0.1:1", legacy::ADAPTER_TOKEN)
            .with_rules_dir(rules_dir.to_str().unwrap())
            .with_agent_timers(grant_dir.to_str().unwrap()),
    ));
    let (existing, _) = state
        .store
        .create_conversation_authenticated(
            &credential,
            &ConversationInput {
                client_request_id: Uuid::from_u128(900).to_string(),
                name: "Existing chat".into(),
            },
        )
        .await
        .unwrap();
    let manifest = RouteManifest {
        format: MANIFEST_FORMAT.into(),
        peer_rotation_from: None,
        account_id: ACCOUNT.into(),
        peer_id: "a".repeat(64),
        owner_id: owner.to_string(),
        default_egress_policy: None,
        bindings: vec![ManifestBinding {
            binding_id: Uuid::from_u128(901).to_string(),
            chat_id: "120000000000000099@g.us".into(),
            chat_kind: ManifestChatKind::Group,
            conversation_id: existing.conversation_id.to_string(),
            pending_limit: 24,
            attachments_enabled: true,
            instructions_path: None,
            label_owner: false,
            egress_policy: None,
            aliases: vec![ManifestAlias {
                sender_id: "synthetic-owner".into(),
                participant_id: OWNER_PARTICIPANT.into(),
                role: ManifestRole::Owner,
                label: OWNER_LABEL.into(),
            }],
        }],
    };
    state.store.enroll_whatsapp_route(&manifest).await.unwrap();
    state
        .store
        .switch_whatsapp_route(ACCOUNT, RouteOwner::Legacy, RouteOwner::Core)
        .await
        .unwrap();
    let handle = LeafHandle::default();
    handle.set_account(ACCOUNT);
    state.whatsapp_leaf = Some(handle.clone());
    CoreFixture {
        root,
        state,
        headers,
        handle,
        rules_dir,
        grant_dir,
        owner,
        credential,
    }
}

async fn listing(state: &AppState, headers: &HeaderMap) -> WhatsAppChatDirectory {
    let response = directory(State(state.clone()), headers.clone())
        .await
        .unwrap_or_else(|e| panic!("{}", e.1));
    serde_json::from_slice(&to_bytes(response.into_body(), 65536).await.unwrap()).unwrap()
}

async fn members_of(
    state: &AppState,
    headers: &HeaderMap,
    key: &str,
) -> Result<ChatMembers, &'static str> {
    match members(State(state.clone()), headers.clone(), Path(key.to_owned())).await {
        Ok(response) => Ok(serde_json::from_slice(
            &to_bytes(response.into_body(), 65536).await.unwrap(),
        )
        .unwrap()),
        Err(error) => Err(error.1),
    }
}

#[tokio::test]
async fn core_route_creates_one_group_and_enrolls_the_binding() {
    let f = core_fixture().await;
    let leaf = FakeLeaf::new();
    // Without a leaf session nothing is created; the route is still offered.
    assert!(listing(&f.state, &f.headers).await.available);
    let (status, waiting) =
        legacy::post(&f.state, &f.headers, legacy::request(1, "Synthetic chat")).await;
    assert_eq!(
        (status, waiting.stage, waiting.error.as_deref()),
        (
            StatusCode::ACCEPTED,
            WhatsAppChatStage::V1Thread,
            Some("whatsapp_leaf_unavailable")
        )
    );
    assert!(is_core(&waiting));
    assert_eq!(
        waiting.v1_thread_id,
        format!("whatsapp-core:{}", waiting.remote_thread_id)
    );
    connect(&f.handle, leaf.clone(), 7);
    let (status, chat) =
        legacy::post(&f.state, &f.headers, legacy::request(1, "Synthetic chat")).await;
    assert_eq!(status, StatusCode::CREATED, "{chat:?}");
    assert_eq!(chat.stage, WhatsAppChatStage::Ready);
    assert_eq!(chat.chat_id.as_deref(), Some(GROUP));
    assert_eq!(chat.remote_thread_id, waiting.remote_thread_id);
    assert!(chat.error.is_none() && chat.is_valid());
    // The leaf got exactly one create with the owner numbers as admins.
    {
        let commands = leaf.commands.lock().unwrap();
        assert_eq!(commands.len(), 1);
        let GroupCommand::CreateGroup {
            request_id,
            title,
            participants,
            admins,
        } = &commands[0]
        else {
            panic!("create_group expected")
        };
        assert_eq!(request_id.as_str(), chat.client_request_id);
        assert_eq!(title, "Synthetic chat");
        assert_eq!(participants, admins);
        assert_eq!(participants[0].as_str(), "10000000001@c.us");
    }
    // The binding: owner aliases only, the template's limits, egress matched.
    let enrolled = f
        .state
        .store
        .enrolled_whatsapp_binding(&chat.remote_thread_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (enrolled.account_id.as_str(), enrolled.state.as_str()),
        (ACCOUNT, "enabled")
    );
    assert!(enrolled.egress_matches);
    assert_eq!(enrolled.binding.chat_id, GROUP);
    assert_eq!(
        enrolled.binding.conversation_id,
        chat.conversation_id.to_string()
    );
    assert_eq!(
        (
            enrolled.binding.pending_limit,
            enrolled.binding.attachments_enabled
        ),
        (24, true)
    );
    assert_eq!(enrolled.binding.aliases.len(), 1);
    let alias = &enrolled.binding.aliases[0];
    assert_eq!(
        (
            alias.sender_id.as_str(),
            alias.participant_id.as_str(),
            alias.role,
            alias.label.as_str()
        ),
        ("synthetic-owner", "owner", ManifestRole::Owner, "Owner")
    );
    // Its rules and grant, as on the adapter route.
    let rules = std::fs::read_to_string(
        f.rules_dir
            .join(format!("chat-{}.md", chat.conversation_id)),
    )
    .unwrap();
    assert!(rules.starts_with("Chat rules: Synthetic chat\n"));
    assert!(rules.contains(GROUP) && rules.contains(&chat.v1_thread_id));
    let grant = f.grant_dir.join(format!("{}.grant", chat.conversation_id));
    assert!(chats::timer_grant_installed(&grant));
    let report = f.state.store.whatsapp_route_report(ACCOUNT).await.unwrap();
    assert_eq!((report.bindings_enabled, report.bindings_total), (2, 2));

    // A retry of a ready chat asks the leaf nothing.
    let (status, again) =
        legacy::post(&f.state, &f.headers, legacy::request(1, "Synthetic chat")).await;
    assert_eq!(
        (status, again.stage),
        (StatusCode::CREATED, WhatsAppChatStage::Ready)
    );
    assert_eq!(leaf.commands.lock().unwrap().len(), 1);
    // The same id for another chat is a conflict, as on the adapter route.
    let error = create(
        State(f.state.clone()),
        f.headers.clone(),
        Ok(Json(legacy::request(1, "Other chat"))),
    )
    .await
    .err()
    .unwrap();
    assert_eq!(error.1, "whatsapp_chat_conflict");
    // Relay registration has nothing left to do for a ready chat.
    let response = relay_registered(
        State(f.state.clone()),
        f.headers.clone(),
        Path(chat.client_request_id.clone()),
    )
    .await
    .unwrap_or_else(|e| panic!("{}", e.1));
    assert_eq!(response.status(), StatusCode::OK);

    // Members for the finish helper: owner numbers and the creating account.
    let found = members_of(&f.state, &f.headers, &chat.client_request_id)
        .await
        .unwrap();
    assert!(found.owner_only);
    assert_eq!(found.creator_id.as_deref(), Some("10000000009@c.us"));
    assert!(found.members.iter().all(|m| m.owner && m.admin));
    f.state.store.close().await;
    std::fs::remove_dir_all(&f.root).unwrap();
}

#[tokio::test]
async fn a_lost_group_result_is_settled_by_the_leaf_journal_without_a_second_group() {
    let f = core_fixture().await;
    let leaf = FakeLeaf::new();
    connect(&f.handle, leaf.clone(), 7);
    *leaf.next.lock().unwrap() = Next::CreateThenDrop;
    let (status, lost) =
        legacy::post(&f.state, &f.headers, legacy::request(2, "Synthetic lost")).await;
    assert_eq!(
        (
            status,
            lost.stage,
            lost.error.as_deref(),
            lost.chat_id.as_deref()
        ),
        (
            StatusCode::ACCEPTED,
            WhatsAppChatStage::V1Thread,
            Some("whatsapp_group_unconfirmed"),
            None
        )
    );
    assert!(f.handle.links().current(ACCOUNT).is_none());
    // Reconnect under a new epoch; the retry gets the journaled group.
    connect(&f.handle, leaf.clone(), 8);
    let (status, chat) =
        legacy::post(&f.state, &f.headers, legacy::request(2, "Synthetic lost")).await;
    assert_eq!(
        (status, chat.stage, chat.chat_id.as_deref()),
        (StatusCode::CREATED, WhatsAppChatStage::Ready, Some(GROUP))
    );
    assert_eq!((leaf.create_commands(), leaf.creates()), (2, 1));

    // An outcome the leaf cannot prove records no group and asks again later.
    *leaf.next.lock().unwrap() = Next::Unknown;
    let (status, unknown) = legacy::post(
        &f.state,
        &f.headers,
        legacy::request(3, "Synthetic unknown"),
    )
    .await;
    assert_eq!(
        (status, unknown.error.as_deref(), unknown.chat_id.as_deref()),
        (
            StatusCode::ACCEPTED,
            Some("whatsapp_group_outcome_unknown"),
            None
        )
    );
    let (status, settled) = legacy::post(
        &f.state,
        &f.headers,
        legacy::request(3, "Synthetic unknown"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{settled:?}");
    assert_eq!(leaf.creates(), 2, "one group per request");
    f.state.store.close().await;
    std::fs::remove_dir_all(&f.root).unwrap();
}

#[tokio::test]
async fn a_refused_enrollment_stops_after_the_group_and_resumes_there() {
    let f = core_fixture().await;
    let leaf = FakeLeaf::new();
    connect(&f.handle, leaf.clone(), 7);
    // Another binding already holds the chat the leaf will report.
    let (other, _) = f
        .state
        .store
        .create_conversation_authenticated(
            &f.credential,
            &ConversationInput {
                client_request_id: Uuid::from_u128(902).to_string(),
                name: "Other chat".into(),
            },
        )
        .await
        .unwrap();
    let config = f.state.whatsapp_chats.clone().unwrap();
    let squatter = binding(
        &config,
        &other.conversation_id.to_string(),
        &Uuid::from_u128(903).to_string(),
        GROUP,
    );
    f.state
        .store
        .enroll_whatsapp_binding(ACCOUNT, &f.owner, &squatter)
        .await
        .unwrap();
    let (status, refused) = legacy::post(
        &f.state,
        &f.headers,
        legacy::request(4, "Synthetic refused"),
    )
    .await;
    assert_eq!(
        (status, refused.stage, refused.error.as_deref()),
        (
            StatusCode::ACCEPTED,
            WhatsAppChatStage::Group,
            Some("whatsapp_binding_refused")
        )
    );
    assert_eq!(refused.chat_id.as_deref(), Some(GROUP));
    // The rules and grant were written before the refusal and are kept.
    assert!(f
        .rules_dir
        .join(format!("chat-{}.md", refused.conversation_id))
        .is_file());
    // The retry continues at the binding and never asks for another group.
    let (status, again) = legacy::post(
        &f.state,
        &f.headers,
        legacy::request(4, "Synthetic refused"),
    )
    .await;
    assert_eq!(
        (status, again.stage, again.error.as_deref()),
        (
            StatusCode::ACCEPTED,
            WhatsAppChatStage::Group,
            Some("whatsapp_binding_refused")
        )
    );
    assert_eq!(leaf.create_commands(), 1);
    f.state.store.close().await;
    std::fs::remove_dir_all(&f.root).unwrap();
}

#[tokio::test]
async fn a_core_chat_is_never_continued_on_the_adapter_route() {
    let f = core_fixture().await;
    let leaf = FakeLeaf::new();
    connect(&f.handle, leaf.clone(), 7);
    let (_, chat) = legacy::post(&f.state, &f.headers, legacy::request(5, "Synthetic route")).await;
    assert_eq!(chat.stage, WhatsAppChatStage::Ready);
    // The finished chat's group holds only owner accounts.
    let mut state = f.state.clone();
    let found = members_of(&state, &f.headers, &chat.client_request_id)
        .await
        .unwrap();
    assert!(found.owner_only);
    // Back to the adapter route: the Core chat is refused there, and
    // without an older runtime client the route is not offered.
    f.handle
        .links()
        .remove(&f.handle.links().current(ACCOUNT).unwrap());
    state
        .store
        .switch_whatsapp_route(ACCOUNT, RouteOwner::Core, RouteOwner::Legacy)
        .await
        .unwrap();
    assert!(!listing(&state, &f.headers).await.available);
    state.desktop_broker = Some(Arc::new(
        crate::desktop_broker::Broker::new("http://127.0.0.1:1", legacy::V1_TOKEN.into()).unwrap(),
    ));
    let error = create(
        State(state.clone()),
        f.headers.clone(),
        Ok(Json(legacy::request(5, "Synthetic route"))),
    )
    .await
    .err()
    .unwrap();
    assert_eq!(error.1, "whatsapp_route_changed");
    assert_eq!(
        members_of(&state, &f.headers, &chat.client_request_id).await,
        Err("whatsapp_route_not_core")
    );
    // A new chat on the adapter route without its client stays unconfigured.
    state.desktop_broker = None;
    let error = create(
        State(state.clone()),
        f.headers.clone(),
        Ok(Json(legacy::request(6, "Synthetic adapter"))),
    )
    .await
    .err()
    .unwrap();
    assert_eq!(error.1, "whatsapp_chats_unconfigured");
    state.store.close().await;
    std::fs::remove_dir_all(&f.root).unwrap();
}

#[test]
fn members_are_owner_only_when_every_member_is_an_owner_account() {
    let config = chats::synthetic("http://127.0.0.1:1", legacy::ADAPTER_TOKEN);
    let id = |v: &str| WireId::try_from(v.to_owned()).unwrap();
    let member = |v: &str| GroupMember {
        participant_id: id(v),
        admin: false,
    };
    let creator = id("10000000009@c.us");
    let only = chat_members(
        &config,
        GROUP,
        Some(&creator),
        &[member("10000000009@c.us"), member("10000000001@c.us")],
    );
    assert!(only.owner_only);
    let shared = chat_members(
        &config,
        GROUP,
        Some(&creator),
        &[member("10000000001@c.us"), member("10000000077@c.us")],
    );
    assert!(!shared.owner_only);
    assert_eq!(
        shared.members.iter().map(|m| m.owner).collect::<Vec<_>>(),
        vec![true, false]
    );
    assert!(!chat_members(&config, GROUP, None, &[]).owner_only);
    assert!(!chat_members(&config, GROUP, None, &[member("10000000009@c.us")]).owner_only);
}

/// Replace a provision's own identifiers so two routes' outputs compare.
fn normalized(text: &str, chat: &WhatsAppChatProvision) -> String {
    text.replace(&chat.conversation_id.to_string(), "<conversation>")
        .replace(&chat.v1_thread_id, "<thread>")
        .replace(chat.chat_id.as_deref().unwrap(), "<group>")
}

/// The route switch's mapping of an adapter binding document
/// (hard-switch `route_manifest.py`): principals become owner aliases
/// (participant `owner`, label `owner_label` or `Owner`), `participants`
/// with role `member` become member aliases, the limits carry over.
fn manifest_entry(document: &Value) -> Value {
    let label = document["owner_label"].as_str().unwrap_or("Owner");
    let mut aliases: Vec<Value> = document["allowed_principals"]
        .as_array()
        .unwrap()
        .iter()
        .map(
            |p| json!({"sender_id": p, "participant_id": "owner", "role": "owner", "label": label}),
        )
        .collect();
    for person in document["participants"].as_array().unwrap() {
        if person["role"] == "member" {
            for sender in person["ids"].as_array().unwrap() {
                aliases.push(json!({"sender_id": sender, "participant_id": "member",
                    "role": "member", "label": person["label"]}));
            }
        }
    }
    aliases.sort_by(|a, b| a["sender_id"].as_str().cmp(&b["sender_id"].as_str()));
    json!({
        "chat_id": document["chat_id"],
        "chat_kind": "group",
        "conversation_id": document["conversation_id"],
        "pending_limit": document["max_outstanding_inputs"],
        "attachments_enabled": document["attachments"],
        "aliases": aliases,
    })
}

struct Outcome {
    chat: WhatsAppChatProvision,
    settings: Value,
    rules: String,
    grant: (bool, i64, Value),
    audience: Value,
    progression: Vec<(WhatsAppChatStage, Option<String>)>,
}

async fn outcome(
    state: &AppState,
    headers: &HeaderMap,
    rules_dir: &std::path::Path,
    chat: WhatsAppChatProvision,
    audience: Value,
    progression: Vec<(WhatsAppChatStage, Option<String>)>,
) -> Outcome {
    let credential = browser::credential(headers).unwrap_or_else(|e| panic!("{}", e.1));
    let owner = browser::owner(state, headers)
        .await
        .unwrap_or_else(|e| panic!("{}", e.1));
    let settings = state
        .store
        .conversation_settings(&credential, &owner, &chat.conversation_id)
        .await
        .unwrap();
    let grant = state
        .store
        .agent_timer_grant(&credential, &owner, &chat.conversation_id)
        .await
        .unwrap();
    let limits = state
        .store
        .agent_timer_limits(&credential, &owner, &chat.conversation_id)
        .await
        .unwrap();
    let rules =
        std::fs::read_to_string(rules_dir.join(format!("chat-{}.md", chat.conversation_id)))
            .unwrap();
    Outcome {
        settings: json!({
            "provider": settings.provider, "model": settings.model,
            "reasoning_effort": settings.reasoning_effort, "revision": settings.revision,
        }),
        // Each run has its own scratch directory for grants and rules.
        rules: normalized(&rules, &chat)
            .replace(rules_dir.parent().unwrap().to_str().unwrap(), "<scratch>"),
        grant: (grant.issued, grant.generation, {
            let mut limits = serde_json::to_value(&limits).unwrap();
            limits["conversation_id"] = json!("<conversation>");
            limits
        }),
        audience,
        progression,
        chat,
    }
}

fn set_mode(path: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// Post the request with an unwritable rules directory, then again after it
/// is writable: the stage and code after each attempt.
async fn refused_then_finished(
    state: &AppState,
    headers: &HeaderMap,
    rules_dir: &std::path::Path,
) -> (
    WhatsAppChatProvision,
    Vec<(WhatsAppChatStage, Option<String>)>,
) {
    let mut progression = Vec::new();
    set_mode(rules_dir, 0o500);
    let (_, refused) = legacy::post(state, headers, legacy::request(10, "Synthetic same")).await;
    progression.push((refused.stage, refused.error.clone()));
    set_mode(rules_dir, 0o700);
    let (status, chat) = legacy::post(state, headers, legacy::request(10, "Synthetic same")).await;
    assert_eq!(status, StatusCode::CREATED, "{chat:?}");
    progression.push((chat.stage, chat.error.clone()));
    (chat, progression)
}

/// The same request through the adapter route (older runtime and adapter
/// fakes) and the Core route (fake leaf), refused once at the rules file and
/// then retried.
#[tokio::test]
async fn both_routes_produce_the_same_chat() {
    // Adapter route.
    let (root, mut state, headers) = legacy::fixture().await;
    let v1_peer: legacy::Shared = Default::default();
    let adapter_peer: legacy::Shared = Default::default();
    let v1_url = legacy::serve(v1_peer.clone(), legacy::V1_TOKEN, false).await;
    let adapter_url = legacy::serve(adapter_peer.clone(), legacy::ADAPTER_TOKEN, true).await;
    state.desktop_broker = Some(Arc::new(
        crate::desktop_broker::Broker::new(&v1_url, legacy::V1_TOKEN.into()).unwrap(),
    ));
    let rules_dir = root.join("rules");
    std::fs::create_dir(&rules_dir).unwrap();
    state.whatsapp_chats = Some(Arc::new(
        chats::synthetic(&adapter_url, legacy::ADAPTER_TOKEN)
            .with_rules_dir(rules_dir.to_str().unwrap())
            .with_agent_timers(root.join("grants").to_str().unwrap()),
    ));
    let (chat, progression) = refused_then_finished(&state, &headers, &rules_dir).await;
    let document = adapter_peer.lock().unwrap().bindings[&chat.remote_thread_id].clone();
    assert_eq!(document["participants"], json!([]));
    assert_eq!(document["owner_only_verified"], false);
    let adapter = outcome(
        &state,
        &headers,
        &rules_dir,
        chat,
        manifest_entry(&document),
        progression,
    )
    .await;
    state.store.close().await;
    std::fs::remove_dir_all(&root).unwrap();

    // Core route.
    let f = core_fixture().await;
    let leaf = FakeLeaf::new();
    connect(&f.handle, leaf.clone(), 7);
    let (chat, progression) = refused_then_finished(&f.state, &f.headers, &f.rules_dir).await;
    let enrolled = f
        .state
        .store
        .enrolled_whatsapp_binding(&chat.remote_thread_id)
        .await
        .unwrap()
        .unwrap();
    assert!(enrolled.egress_matches);
    let mut audience = serde_json::to_value(&enrolled.binding).unwrap();
    audience.as_object_mut().unwrap().remove("binding_id");
    let core = outcome(
        &f.state,
        &f.headers,
        &f.rules_dir,
        chat,
        audience,
        progression,
    )
    .await;
    assert_eq!((leaf.create_commands(), leaf.creates()), (1, 1));
    f.state.store.close().await;
    std::fs::remove_dir_all(&f.root).unwrap();

    // Equal: conversation settings, rules bytes (own identifiers aside), the
    // agent timer grant with its owner-only caps, and the binding audience:
    // the adapter document mapped as the route switch maps it equals the
    // Core binding, owner aliases only.
    assert_eq!(adapter.settings, core.settings);
    assert_eq!(adapter.rules, core.rules);
    assert_eq!(adapter.grant, core.grant);
    assert!(adapter.grant.0);
    let normalize = |mut audience: Value| {
        audience["conversation_id"] = json!("<conversation>");
        audience["chat_id"] = json!("<group>");
        audience
    };
    assert_eq!(normalize(adapter.audience), normalize(core.audience));
    // Progression: both stop at the group with the same code and keep it on
    // the retry. Intended difference: the Core route ends at `ready`, since
    // it has no relay registration.
    let refused = (
        WhatsAppChatStage::Group,
        Some("chat_rules_failed".to_owned()),
    );
    assert_eq!(
        adapter.progression,
        vec![refused.clone(), (WhatsAppChatStage::RelayPending, None)]
    );
    assert_eq!(
        core.progression,
        vec![refused, (WhatsAppChatStage::Ready, None)]
    );
    assert!(adapter.chat.is_valid() && core.chat.is_valid());
    assert!(!is_core(&adapter.chat) && is_core(&core.chat));
}

#[tokio::test]
async fn service_browser_cannot_start_a_core_group_provision() {
    let f = core_fixture().await;
    let leaf = FakeLeaf::new();
    connect(&f.handle, leaf.clone(), 7);

    let service = "d".repeat(64);
    f.state
        .store
        .create_service_credential(&f.credential, "synthetic-hash", "fixture", &service)
        .await
        .unwrap();
    let cookie = "e".repeat(64);
    f.state
        .store
        .exchange_service_session(&service, &format!("browser:{cookie}"))
        .await
        .unwrap();
    let mut service_headers = f.headers.clone();
    service_headers.insert(
        "cookie",
        format!("orkestr_v2_session={cookie}").parse().unwrap(),
    );
    assert_eq!(
        browser::owner(&f.state, &service_headers).await.ok(),
        Some(f.owner.clone())
    );
    let response = create(
        State(f.state.clone()),
        service_headers,
        Ok(Json(legacy::request(7, "Synthetic service"))),
    )
    .await;
    assert!(response.is_err());
    assert!(listing(&f.state, &f.headers).await.provisions.is_empty());
    assert_eq!(leaf.create_commands(), 0);

    f.state.store.close().await;
    std::fs::remove_dir_all(&f.root).unwrap();
}

#[tokio::test]
async fn group_metadata_uses_the_verified_binding_account() {
    let f = core_fixture().await;
    let leaf = FakeLeaf::new();
    connect(&f.handle, leaf.clone(), 7);
    let (_, chat) =
        legacy::post(&f.state, &f.headers, legacy::request(8, "Synthetic scoped")).await;
    assert_eq!(chat.stage, WhatsAppChatStage::Ready);

    // Change the configured default and register another leaf. The provision
    // remains bound to its original account.
    let other_leaf = FakeLeaf::new();
    let replacement = LeafHandle::default();
    replacement.set_account("other-sender");
    connect_account(&replacement, ACCOUNT, leaf.clone(), 8);
    connect_account(&replacement, "other-sender", other_leaf.clone(), 9);
    let mut state = f.state.clone();
    state.whatsapp_leaf = Some(replacement);
    assert!(
        members_of(&state, &f.headers, &chat.client_request_id)
            .await
            .unwrap()
            .owner_only
    );
    assert_eq!(leaf.commands.lock().unwrap().len(), 2);
    assert!(other_leaf.commands.lock().unwrap().is_empty());

    f.state.store.close().await;
    std::fs::remove_dir_all(&f.root).unwrap();
}

#[tokio::test]
async fn legacy_create_reaches_its_existing_configuration_gate_without_a_provision_read() {
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    let (root, state, headers) = legacy::fixture().await;
    let db = SqlitePoolOptions::new()
        .connect_with(SqliteConnectOptions::new().filename(root.join("core.sqlite3")))
        .await
        .unwrap();
    sqlx::query("DROP TABLE whatsapp_chat_provisions")
        .execute(&db)
        .await
        .unwrap();
    let error = create(
        State(state.clone()),
        headers,
        Ok(Json(legacy::request(9, "Synthetic unconfigured"))),
    )
    .await
    .err()
    .unwrap();
    assert_eq!(error.1, "whatsapp_chats_unconfigured");
    db.close().await;
    state.store.close().await;
    std::fs::remove_dir_all(&root).unwrap();
}
