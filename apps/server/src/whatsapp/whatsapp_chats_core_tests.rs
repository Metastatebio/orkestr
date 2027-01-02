use super::super::tests as http;
use super::super::{archive, create, directory};
use super::*;
use crate::whatsapp::group_profile_http as profile;
use crate::whatsapp::leaf_link::{FrameWriter, LeafHandle, LeafLink};
use axum::body::to_bytes;
use base64::{engine::general_purpose::STANDARD, Engine};
use orkestr_v2_contracts::whatsapp_transport::group::{
    GroupEnvelopeV1, GroupPictureMime, GroupSource,
};
use orkestr_v2_contracts::whatsapp_transport::{Decimal, FailureCode};
use orkestr_v2_store_sqlite::whatsapp_ingress::{
    BindingScope, ChatKind, EventKind, Observation, Session,
};
use orkestr_v2_store_sqlite::whatsapp_switch::{RouteManifest, MANIFEST_FORMAT};
use sqlx::Connection;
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
    /// Answer of the next name or picture command instead of `updated`.
    change: StdMutex<Option<(FailureCode, DispatchState)>>,
}

impl FakeLeaf {
    fn new() -> StdArc<Self> {
        StdArc::new(Self {
            next: StdMutex::new(Next::Answer),
            groups: StdMutex::new(HashMap::new()),
            provider_creates: StdMutex::new(0),
            commands: StdMutex::new(Vec::new()),
            change: StdMutex::new(None),
        })
    }

    fn creates(&self) -> usize {
        *self.provider_creates.lock().unwrap()
    }

    /// Wait for the commands of a new chat's icon, which follows the answer.
    async fn reached(&self, count: usize) {
        for _ in 0..500 {
            if self.commands.lock().unwrap().len() >= count {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("{count} commands expected");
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
            GroupCommand::SetGroupSubject { chat_id, .. }
            | GroupCommand::SetGroupPicture { chat_id, .. } => {
                let result = match self.change.lock().unwrap().take() {
                    Some((code, dispatch)) => GroupResult::Failed { code, dispatch },
                    None => GroupResult::Updated {
                        chat_id: chat_id.clone(),
                    },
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
/// existing chat.
async fn core_fixture() -> CoreFixture {
    let (root, mut state, headers) = http::fixture().await;
    let credential = browser::credential(&headers).unwrap_or_else(|e| panic!("{}", e.1));
    let owner = browser::owner(&state, &headers)
        .await
        .unwrap_or_else(|e| panic!("{}", e.1));
    let rules_dir = root.join("rules");
    std::fs::create_dir(&rules_dir).unwrap();
    let grant_dir = root.join("grants");
    state.whatsapp_chats = Some(Arc::new(
        chats::synthetic()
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
    state.store.take_whatsapp_route(ACCOUNT).await.unwrap();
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
        http::post(&f.state, &f.headers, http::request(1, "Synthetic chat")).await;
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
    let (status, chat) = http::post(&f.state, &f.headers, http::request(1, "Synthetic chat")).await;
    assert_eq!(status, StatusCode::CREATED, "{chat:?}");
    assert_eq!(chat.stage, WhatsAppChatStage::Ready);
    assert_eq!(chat.chat_id.as_deref(), Some(GROUP));
    assert_eq!(chat.remote_thread_id, waiting.remote_thread_id);
    assert!(chat.error.is_none() && chat.is_valid());
    // The leaf got exactly one create with the owner numbers as admins, and
    // the owner-only group got the chat's icon.
    leaf.reached(3).await;
    {
        let commands = leaf.commands.lock().unwrap();
        assert_eq!(commands.len(), 3);
        assert!(matches!(commands[1], GroupCommand::GroupMetadata { .. }));
        assert_eq!(picture_of(&commands[2]), (GROUP, icon("Synthetic chat")));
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
    let senders: Vec<_> = enrolled.binding.aliases.iter().collect();
    assert_eq!(
        senders.iter().map(|a| &a.sender_id).collect::<Vec<_>>(),
        ["10000000001@c.us", "synthetic-owner"]
    );
    assert!(senders.iter().all(|a| {
        (a.participant_id.as_str(), a.role, a.label.as_str())
            == ("owner", ManifestRole::Owner, "Owner")
    }));
    // Its rules and grant.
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
        http::post(&f.state, &f.headers, http::request(1, "Synthetic chat")).await;
    assert_eq!(
        (status, again.stage),
        (StatusCode::CREATED, WhatsAppChatStage::Ready)
    );
    assert_eq!(leaf.commands.lock().unwrap().len(), 3);
    // The same id for another chat is a conflict.
    let error = create(
        State(f.state.clone()),
        f.headers.clone(),
        Ok(Json(http::request(1, "Other chat"))),
    )
    .await
    .err()
    .unwrap();
    assert_eq!(error.1, "whatsapp_chat_conflict");
    // Members for the finish helper: owner numbers and the creating account.
    let found = members_of(&f.state, &f.headers, &chat.client_request_id)
        .await
        .unwrap();
    assert!(found.owner_only && found.owner_sender);
    assert_eq!(found.creator_id.as_deref(), Some("10000000009@c.us"));
    assert!(found.members.iter().all(|m| m.owner && m.admin));
    // It says which lines its messages carry (this route has no stored policy).
    assert_eq!((found.status_footer, found.task_line), (None, Some(false)));
    f.state.store.ledger_take_in_chats().await.unwrap();
    let found = members_of(&f.state, &f.headers, &chat.client_request_id)
        .await
        .unwrap();
    assert_eq!(found.task_line, Some(true));
    f.state.store.close().await;
    std::fs::remove_dir_all(&f.root).unwrap();
}

/// A chat created with these owner settings on a connected leaf.
async fn created_with(
    participants: &[&str],
    principals: &[&str],
) -> (CoreFixture, StdArc<FakeLeaf>, WhatsAppChatProvision) {
    let mut f = core_fixture().await;
    f.state.whatsapp_chats = Some(Arc::new(
        chats::synthetic().with_owner(participants, principals),
    ));
    let leaf = FakeLeaf::new();
    connect(&f.handle, leaf.clone(), 7);
    let (_, chat) = http::post(&f.state, &f.headers, http::request(21, "Synthetic owner")).await;
    (f, leaf, chat)
}

#[tokio::test]
async fn a_new_chat_takes_messages_from_the_owners_number_and_its_private_id() {
    // The second number is named in both lists: one alias.
    let (f, _leaf, chat) = created_with(
        &["10000000001@c.us", "10000000002@c.us"],
        &["scoped-owner:synthetic", "10000000002@c.us"],
    )
    .await;
    assert_eq!(chat.stage, WhatsAppChatStage::Ready, "{chat:?}");
    let store = &f.state.store;
    let peer = "a".repeat(64);
    let epoch = store.begin_whatsapp_session(&peer, ACCOUNT).await.unwrap();
    let session = Session {
        peer_id: &peer,
        account_id: ACCOUNT,
        epoch,
    };
    let scope = BindingScope {
        binding_id: &chat.remote_thread_id,
        chat_id: GROUP,
        chat_kind: ChatKind::Group,
    };
    let reserve = async |id: &str, sender: &str| {
        let observation = Observation {
            event_id: id,
            provider_message_id: id,
            sender_id: sender,
            from_me: false,
            expects_media: false,
            placeholder: false,
            kind: EventKind::Message,
            observed_at_ms: 1,
            replay_only: false,
        };
        store
            .reserve_whatsapp_ingress(&session, &scope, &observation)
            .await
            .map(|reserved| reserved.unwrap().sequence)
    };
    assert_eq!(reserve("number", "10000000001@c.us").await.unwrap(), 1);
    // The private ID is taken once WhatsApp names the owner's number for it.
    let (private, other) = ("500000000000001@lid", "500000000000002@lid");
    assert!(reserve("early", private).await.is_err());
    for (sender, phone, known) in [
        (private, "10000000001@c.us", true),
        (other, "10000000077@c.us", false),
    ] {
        assert_eq!(
            store
                .match_whatsapp_sender(&session, &scope, sender, Some(phone))
                .await
                .unwrap(),
            known
        );
    }
    assert_eq!(reserve("private", private).await.unwrap(), 2);
    assert!(reserve("other", other).await.is_err());
    let aliases = store
        .enrolled_whatsapp_binding(&chat.remote_thread_id)
        .await
        .unwrap()
        .unwrap()
        .binding
        .aliases;
    assert_eq!(aliases.len(), 4);
    assert!(aliases.iter().all(|a| a.participant_id == "owner"));
    // The chat enrolled before keeps its own list.
    let existing = store
        .enrolled_whatsapp_binding(&Uuid::from_u128(901).to_string())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(existing.binding.aliases.len(), 1);
    f.state.store.close().await;
    std::fs::remove_dir_all(&f.root).unwrap();
}

#[tokio::test]
async fn a_chat_without_an_owner_address_is_not_created() {
    let (f, leaf, chat) =
        created_with(&["10000000001@s.whatsapp.net"], &["scoped-owner:synthetic"]).await;
    assert_eq!(
        (chat.stage, chat.error.as_deref(), chat.chat_id.as_deref()),
        (
            WhatsAppChatStage::Settings,
            Some("whatsapp_owner_address_missing"),
            None
        )
    );
    assert_eq!(leaf.create_commands(), 0);
    f.state.store.close().await;
    std::fs::remove_dir_all(&f.root).unwrap();
}

#[tokio::test]
async fn a_lost_group_result_is_settled_by_the_leaf_journal_without_a_second_group() {
    let f = core_fixture().await;
    let leaf = FakeLeaf::new();
    connect(&f.handle, leaf.clone(), 7);
    *leaf.next.lock().unwrap() = Next::CreateThenDrop;
    let (status, lost) = http::post(&f.state, &f.headers, http::request(2, "Synthetic lost")).await;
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
    let (status, chat) = http::post(&f.state, &f.headers, http::request(2, "Synthetic lost")).await;
    assert_eq!(
        (status, chat.stage, chat.chat_id.as_deref()),
        (StatusCode::CREATED, WhatsAppChatStage::Ready, Some(GROUP))
    );
    assert_eq!((leaf.create_commands(), leaf.creates()), (2, 1));

    // An outcome the leaf cannot prove records no group and asks again later.
    *leaf.next.lock().unwrap() = Next::Unknown;
    let (status, unknown) =
        http::post(&f.state, &f.headers, http::request(3, "Synthetic unknown")).await;
    assert_eq!(
        (status, unknown.error.as_deref(), unknown.chat_id.as_deref()),
        (
            StatusCode::ACCEPTED,
            Some("whatsapp_group_outcome_unknown"),
            None
        )
    );
    let (status, settled) =
        http::post(&f.state, &f.headers, http::request(3, "Synthetic unknown")).await;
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
    let (status, refused) =
        http::post(&f.state, &f.headers, http::request(4, "Synthetic refused")).await;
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
    let (status, again) =
        http::post(&f.state, &f.headers, http::request(4, "Synthetic refused")).await;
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
async fn a_chat_is_not_continued_after_core_loses_the_route() {
    let f = core_fixture().await;
    let leaf = FakeLeaf::new();
    connect(&f.handle, leaf.clone(), 7);
    let (_, chat) = http::post(&f.state, &f.headers, http::request(5, "Synthetic route")).await;
    assert_eq!(chat.stage, WhatsAppChatStage::Ready);
    // The finished chat's group holds only owner accounts.
    let state = f.state.clone();
    let found = members_of(&state, &f.headers, &chat.client_request_id)
        .await
        .unwrap();
    assert!(found.owner_only);
    // Core no longer owns the route: nothing is offered or continued.
    f.handle
        .links()
        .remove(&f.handle.links().current(ACCOUNT).unwrap());
    let mut db = sqlx::SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new().filename(f.root.join("core.sqlite3")),
    )
    .await
    .unwrap();
    sqlx::query("UPDATE whatsapp_sender_accounts SET owner_kind='legacy'")
        .execute(&mut db)
        .await
        .unwrap();
    assert!(!listing(&state, &f.headers).await.available);
    for id in [5, 6] {
        let error = create(
            State(state.clone()),
            f.headers.clone(),
            Ok(Json(http::request(id, "Synthetic route"))),
        )
        .await
        .err()
        .unwrap();
        assert_eq!(error.1, "whatsapp_chats_unconfigured");
    }
    assert_eq!(
        members_of(&state, &f.headers, &chat.client_request_id).await,
        Err("whatsapp_route_not_core")
    );
    state.store.close().await;
    std::fs::remove_dir_all(&f.root).unwrap();
}

#[test]
fn members_are_owner_only_when_every_member_is_an_owner_account() {
    let config = chats::synthetic();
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

fn set_mode(path: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// Refused once at the rules file, then retried with other settings: the first settings, the one
/// grant and the group stay. An operator's edit of the rules survives a later retry.
#[tokio::test]
async fn a_retry_keeps_settings_grant_group_and_edited_rules() {
    use std::os::unix::fs::PermissionsExt;
    let f = core_fixture().await;
    let leaf = FakeLeaf::new();
    connect(&f.handle, leaf.clone(), 7);
    let mut first = http::request(10, "Synthetic same");
    first.model = None;
    first.reasoning_effort = None;
    set_mode(&f.rules_dir, 0o500);
    let (status, refused) = http::post(&f.state, &f.headers, first).await;
    assert_eq!(
        (status, refused.stage, refused.error.as_deref()),
        (
            StatusCode::ACCEPTED,
            WhatsAppChatStage::Group,
            Some("chat_rules_failed")
        )
    );
    let grant_path = f
        .grant_dir
        .join(format!("{}.grant", refused.conversation_id));
    let grant = std::fs::read_to_string(&grant_path).unwrap();
    let mode = std::fs::metadata(&grant_path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    set_mode(&f.rules_dir, 0o700);
    let again = || http::post(&f.state, &f.headers, http::request(10, "Synthetic same"));
    let (status, chat) = again().await;
    assert_eq!(
        (status, chat.stage, chat.error.as_deref()),
        (StatusCode::CREATED, WhatsAppChatStage::Ready, None)
    );
    assert_eq!((leaf.create_commands(), leaf.creates()), (1, 1));

    let settings = f
        .state
        .store
        .conversation_settings(&f.credential, &f.owner, &chat.conversation_id)
        .await
        .unwrap();
    assert_eq!(
        (settings.model, settings.reasoning_effort, settings.revision),
        (
            Some(orkestr_v2_store_sqlite::codex_default_model()),
            None,
            1
        )
    );
    // One grant, with the caps of an owner-only group; the rules never show it.
    assert_eq!(std::fs::read_to_string(&grant_path).unwrap(), grant);
    let issued = f
        .state
        .store
        .agent_timer_grant(&f.credential, &f.owner, &chat.conversation_id)
        .await
        .unwrap();
    assert_eq!((issued.issued, issued.generation), (true, 1));
    let limits = f
        .state
        .store
        .agent_timer_limits(&f.credential, &f.owner, &chat.conversation_id)
        .await
        .unwrap();
    assert_eq!(limits.mode, AgentTimerCapMode::OwnerOnly);
    let rules_path = f
        .rules_dir
        .join(format!("chat-{}.md", chat.conversation_id));
    let rules = std::fs::read_to_string(&rules_path).unwrap();
    assert!(rules.contains(&format!("--conversation {} \\\n", chat.conversation_id)));
    assert!(!rules.contains(grant.trim()));
    let mode = std::fs::metadata(&rules_path).unwrap().permissions().mode();
    assert_eq!(mode & 0o037, 0, "no group write, nothing for others");
    std::fs::write(&rules_path, "operator rules\n").unwrap();
    assert_eq!(again().await.0, StatusCode::CREATED);
    assert_eq!(
        std::fs::read_to_string(&rules_path).unwrap(),
        "operator rules\n"
    );

    // Owner numbers stay private, and the archive mark keeps the row.
    let list = listing(&f.state, &f.headers).await;
    assert_eq!((list.participants, list.provisions.len()), (1, 1));
    assert!(!serde_json::to_string(&list)
        .unwrap()
        .contains("10000000001"));
    let response = archive(
        State(f.state.clone()),
        f.headers.clone(),
        Path(chat.client_request_id.clone()),
        Ok(Json(serde_json::json!({}))),
    )
    .await
    .unwrap_or_else(|e| panic!("{}", e.1));
    assert_eq!(response.status(), StatusCode::OK);

    // A grant directory another account could write to is refused.
    set_mode(&f.grant_dir, 0o777);
    let (_, open) = http::post(&f.state, &f.headers, http::request(11, "Synthetic open")).await;
    assert_eq!(
        (open.stage, open.error.as_deref()),
        (WhatsAppChatStage::Group, Some("agent_timer_grant_failed"))
    );
    f.state.store.close().await;
    std::fs::remove_dir_all(&f.root).unwrap();
}

/// Headers of a host tool's session, such as the finish helper's.
async fn service_session(f: &CoreFixture) -> HeaderMap {
    let (service, cookie) = ("d".repeat(64), "e".repeat(64));
    f.state
        .store
        .create_service_credential(&f.credential, "synthetic-hash", "fixture", &service)
        .await
        .unwrap();
    f.state
        .store
        .exchange_service_session(&service, &format!("browser:{cookie}"))
        .await
        .unwrap();
    let mut headers = f.headers.clone();
    headers.insert(
        "cookie",
        format!("orkestr_v2_session={cookie}").parse().unwrap(),
    );
    headers
}

#[tokio::test]
async fn service_browser_cannot_start_a_core_group_provision() {
    let f = core_fixture().await;
    let leaf = FakeLeaf::new();
    connect(&f.handle, leaf.clone(), 7);

    let service_headers = service_session(&f).await;
    assert_eq!(
        browser::owner(&f.state, &service_headers).await.ok(),
        Some(f.owner.clone())
    );
    let response = create(
        State(f.state.clone()),
        service_headers,
        Ok(Json(http::request(7, "Synthetic service"))),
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
    let (_, chat) = http::post(&f.state, &f.headers, http::request(8, "Synthetic scoped")).await;
    leaf.reached(3).await;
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
    assert_eq!(leaf.commands.lock().unwrap().len(), 4);
    assert!(other_leaf.commands.lock().unwrap().is_empty());

    f.state.store.close().await;
    std::fs::remove_dir_all(&f.root).unwrap();
}

#[tokio::test]
async fn create_reaches_its_configuration_gate_without_a_provision_read() {
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    let (root, state, headers) = http::fixture().await;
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
        Ok(Json(http::request(9, "Synthetic unconfigured"))),
    )
    .await
    .err()
    .unwrap();
    assert_eq!(error.1, "whatsapp_chats_unconfigured");
    db.close().await;
    state.store.close().await;
    std::fs::remove_dir_all(&root).unwrap();
}

fn icon(name: &str) -> (GroupPictureMime, String) {
    (
        GroupPictureMime::Svg,
        STANDARD.encode(crate::thread_icons::svg(name)),
    )
}

fn picture_of(command: &GroupCommand) -> (&str, (GroupPictureMime, String)) {
    let GroupCommand::SetGroupPicture {
        chat_id,
        mime,
        data,
    } = command
    else {
        panic!("set_group_picture expected: {command:?}")
    };
    (chat_id.as_str(), (*mime, data.clone()))
}

async fn rename(f: &CoreFixture, id: &ConversationId, name: &str) -> ConversationProfile {
    let body = Ok(Json(ConversationRename { name: name.into() }));
    profile::name(
        State(f.state.clone()),
        f.headers.clone(),
        Path(id.to_string()),
        body,
    )
    .await
    .unwrap_or_else(|e| panic!("{}", e.1))
    .0
}

async fn set_picture(
    f: &CoreFixture,
    id: &ConversationId,
    png: Option<String>,
) -> Result<ConversationProfile, &'static str> {
    profile::picture(
        State(f.state.clone()),
        f.headers.clone(),
        Path(id.to_string()),
        Ok(Json(GroupPictureRequest { png })),
    )
    .await
    .map(|value| value.0)
    .map_err(|error| error.1)
}

fn png(side: u32) -> String {
    let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    bytes.extend(side.to_be_bytes());
    bytes.extend(side.to_be_bytes());
    bytes.extend([0; 16]);
    STANDARD.encode(bytes)
}

#[tokio::test]
async fn the_owner_renames_a_chat_and_sets_its_group_picture() {
    let f = core_fixture().await;
    let leaf = FakeLeaf::new();
    connect(&f.handle, leaf.clone(), 7);
    let (_, chat) = http::post(&f.state, &f.headers, http::request(20, "Old name")).await;
    let id = chat.conversation_id.clone();
    leaf.reached(3).await;
    leaf.commands.lock().unwrap().clear();

    let done = rename(&f, &id, " New name ").await;
    assert_eq!(
        (done.name.as_str(), done.group),
        ("New name", GroupChange::Changed)
    );
    assert!(matches!(&leaf.commands.lock().unwrap()[..],
        [GroupCommand::SetGroupSubject { chat_id, title }] if chat_id.as_str() == GROUP && title == "New name"));
    // The finish helper reads the present name; the request keeps its own.
    let service = service_session(&f).await;
    let found = members_of(&f.state, &service, &chat.client_request_id)
        .await
        .unwrap();
    assert_eq!(found.name, "New name");
    let listed = listing(&f.state, &service).await.provisions;
    assert_eq!(listed[0].name, "Old name");
    // The icon follows the new name, and a picture of the owner is passed on.
    for (png, expected) in [
        (None, icon("New name")),
        (Some(png(640)), (GroupPictureMime::Png, png(640))),
    ] {
        leaf.commands.lock().unwrap().clear();
        let done = set_picture(&f, &id, png).await.unwrap();
        assert_eq!(
            (done.name.as_str(), done.group),
            ("New name", GroupChange::Changed)
        );
        assert_eq!(
            picture_of(&leaf.commands.lock().unwrap()[0]),
            (GROUP, expected)
        );
    }
    // The chat's own name changes whatever WhatsApp answers, and the answer says so.
    for (name, code, dispatch, expected) in [
        (
            "Refused",
            FailureCode::ProviderRejected,
            DispatchState::NotAttempted,
            GroupChange::Refused,
        ),
        (
            "Unclear",
            FailureCode::TransportTimeout,
            DispatchState::Unknown,
            GroupChange::Unknown,
        ),
        (
            "Offline",
            FailureCode::SessionUnavailable,
            DispatchState::NotAttempted,
            GroupChange::Unavailable,
        ),
    ] {
        *leaf.change.lock().unwrap() = Some((code, dispatch));
        let done = rename(&f, &id, name).await;
        assert_eq!((done.name.as_str(), done.group), (name, expected));
        let stored = f
            .state
            .store
            .sidebar_name(&f.credential, &f.owner, &id)
            .await;
        assert_eq!(stored.unwrap().as_deref(), Some(name));
    }
    // The creation request still finds its chat after the rename.
    let (status, again) = http::post(&f.state, &f.headers, http::request(20, "Old name")).await;
    assert_eq!(
        (status, again.conversation_id),
        (StatusCode::CREATED, id.clone())
    );

    // Bad input, a chat without a group, a machine token and an archived chat.
    leaf.commands.lock().unwrap().clear();
    for bad in ["", "QQ==", &png(191), &png(4097), "no base64"] {
        assert_eq!(
            set_picture(&f, &id, Some(bad.into())).await,
            Err("invalid_chat_profile")
        );
    }
    let (plain, _) = f
        .state
        .store
        .create_conversation_authenticated(
            &f.credential,
            &ConversationInput {
                client_request_id: "plain".into(),
                name: "Plain".into(),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        rename(&f, &plain.conversation_id, "Plainer").await.group,
        GroupChange::NoGroup
    );
    let call = |headers: HeaderMap, name: &str| {
        profile::name(
            State(f.state.clone()),
            headers,
            Path(id.to_string()),
            Ok(Json(ConversationRename { name: name.into() })),
        )
    };
    for name in ["  ", "two\nlines", &"x".repeat(101)] {
        assert_eq!(
            call(f.headers.clone(), name).await.err().unwrap().1,
            "invalid_chat_profile"
        );
    }
    let mut machine = HeaderMap::new();
    machine.insert("host", "127.0.0.1:19881".parse().unwrap());
    machine.insert(
        "authorization",
        format!("Bearer {}", "c".repeat(64)).parse().unwrap(),
    );
    assert!(call(machine, "Machine").await.is_err());
    f.state
        .store
        .archive_conversation(&f.credential, &f.owner, &id)
        .await
        .unwrap();
    assert_eq!(
        call(f.headers.clone(), "Late").await.err().unwrap().1,
        "conversation_archived"
    );
    assert!(leaf.commands.lock().unwrap().is_empty());
    f.state.store.close().await;
    std::fs::remove_dir_all(&f.root).unwrap();
}

#[tokio::test]
async fn a_new_group_with_other_people_gets_no_picture_by_itself() {
    let f = core_fixture().await;
    let leaf = FakeLeaf::new();
    connect(&f.handle, leaf.clone(), 7);
    http::post(&f.state, &f.headers, http::request(21, "First")).await;
    leaf.reached(3).await;
    leaf.commands.lock().unwrap().clear();
    // The fake leaf reports another member in every group but the first.
    let (status, chat) = http::post(&f.state, &f.headers, http::request(22, "Shared")).await;
    assert_eq!(
        (status, chat.stage),
        (StatusCode::CREATED, WhatsAppChatStage::Ready)
    );
    leaf.reached(2).await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(!leaf
        .commands
        .lock()
        .unwrap()
        .iter()
        .any(|c| matches!(c, GroupCommand::SetGroupPicture { .. })));
    // The owner asking for it is enough.
    let done = set_picture(&f, &chat.conversation_id, None).await.unwrap();
    assert_eq!(done.group, GroupChange::Changed);
    f.state.store.close().await;
    std::fs::remove_dir_all(&f.root).unwrap();
}
