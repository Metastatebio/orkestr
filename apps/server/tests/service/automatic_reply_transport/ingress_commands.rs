//! Chat commands and refusals that start at Core WhatsApp ingress: a
//! captured command never gets a queue intent and is answered once through
//! the egress producer; Core's refusal points answer the relay's text.
use super::fixture::Case;
use orkestr_v2_application::StoreError;
use orkestr_v2_contracts::ledger::whatsapp_goals::WhatsappGoalCommandRequest;
use orkestr_v2_contracts::whatsapp_transport::ingress::IngressDisposition;
use orkestr_v2_contracts::whatsapp_transport::{InboundChange, WireId};
use orkestr_v2_contracts::MessageId;
use orkestr_v2_server::whatsapp_egress::{
    adapter_exports::Audience,
    command_answers::{AnswerState, CommandAnswers},
    commands::{self, capture},
    identity,
    refusals::{CoreRefusal, ObservedRefusal, RefusalAnswers},
    sources::RelaySettings,
};
use orkestr_v2_server::whatsapp_rendering::DebugFooter;
use orkestr_v2_store_sqlite::whatsapp_egress::SendScope;
use orkestr_v2_store_sqlite::whatsapp_ingress::{
    AliasGrant, AuthorRole, BindingScope, ChatKind, Completion, EventKind, Observation, Session,
};
use serde_json::Value;
use sqlx::{sqlite::SqliteConnectOptions, Connection, SqliteConnection};

const ACCOUNT: &str = "synthetic-account";
const PEER: &str = "synthetic-peer";
pub(super) const OWNER: &str = "owner-sender";
const MEMBER: &str = "member-sender";
const FIXTURE: &str =
    include_str!("../../../../../checks/tests/contracts/whatsapp/v1/egress/ingress.json");

fn relay() -> RelaySettings {
    RelaySettings {
        reply_prefix: "fixture:".into(),
        limit: 40_000,
        append_debug_footer: false,
        footer_suppressed: false,
    }
}

fn send_scope(scope: &orkestr_v2_contracts::whatsapp_transport::Scope) -> SendScope {
    SendScope {
        binding_id: scope.binding_id.as_str().into(),
        account_id: scope.account_id.as_str().into(),
        chat_id: scope.chat_id.as_str().into(),
        chat_kind: "group".into(),
    }
}

pub(super) struct Ingress {
    pub(super) scope: SendScope,
    epoch: u64,
    next: u64,
}

impl Ingress {
    pub(super) async fn new(c: &Case) -> Self {
        let scope = send_scope(&c.provision_whatsapp().await);
        for (sender, role, label) in [
            (OWNER, AuthorRole::Owner, "Owner"),
            (MEMBER, AuthorRole::Member, "Member"),
        ] {
            c.store
                .grant_whatsapp_alias(
                    &c.owner,
                    &scope.binding_id,
                    &AliasGrant {
                        sender_id: sender,
                        participant_id: sender,
                        role,
                        label,
                    },
                )
                .await
                .unwrap();
        }
        // The intake cases compare against a binding that accepts attachments.
        let mut db = db(c).await;
        sqlx::query("UPDATE whatsapp_ingress_bindings SET attachments_enabled=1")
            .execute(&mut db)
            .await
            .unwrap();
        db.close().await.unwrap();
        let epoch = c.store.begin_whatsapp_session(PEER, ACCOUNT).await.unwrap();
        Self {
            scope,
            epoch,
            next: 0,
        }
    }

    fn binding(&self) -> BindingScope<'_> {
        BindingScope {
            binding_id: &self.scope.binding_id,
            chat_id: &self.scope.chat_id,
            chat_kind: ChatKind::Group,
        }
    }

    /// Reserve and complete one text message; `Err` when no sequence exists.
    pub(super) async fn send(
        &mut self,
        c: &Case,
        sender: &str,
        text: &str,
    ) -> Result<IngressDisposition, StoreError> {
        self.next += 1;
        let event = format!("event-{}", self.next);
        let session = Session {
            peer_id: PEER,
            account_id: ACCOUNT,
            epoch: self.epoch,
        };
        let reserved = c
            .store
            .reserve_whatsapp_ingress(
                &session,
                &self.binding(),
                &Observation {
                    event_id: &event,
                    provider_message_id: &event,
                    sender_id: sender,
                    from_me: false,
                    expects_media: false,
                    placeholder: false,
                    kind: EventKind::Message,
                    observed_at_ms: 1,
                    replay_only: false,
                },
            )
            .await?
            .expect("capacity");
        let wire = |value: &str| WireId::try_from(value.to_owned()).unwrap();
        let (event_id, sender_id) = (wire(&event), wire(sender));
        Ok(c.store
            .complete_whatsapp_ingress(
                &session,
                &self.binding(),
                Completion {
                    event_id: &event_id,
                    provider_message_id: &event_id,
                    sender_id: &sender_id,
                    from_me: false,
                    sequence: reserved.sequence,
                    change: InboundChange::Message {
                        skipped: vec![],
                        text: text.into(),
                        attachments: vec![],
                        quote: None,
                    },
                },
            )
            .await?
            .disposition)
    }
}

pub(super) fn admitted(disposition: &IngressDisposition) -> MessageId {
    match disposition {
        IngressDisposition::Admitted { message_id, .. } => message_id.clone(),
        other => panic!("not admitted: {other:?}"),
    }
}

async fn db(c: &Case) -> SqliteConnection {
    SqliteConnection::connect_with(
        &SqliteConnectOptions::new().filename(c.root.join("core.sqlite3")),
    )
    .await
    .unwrap()
}

pub(super) async fn sends(c: &Case) -> Vec<(String, String)> {
    let mut db = db(c).await;
    let rows = sqlx::query_as(
        "SELECT source_effect_id,json_extract(action_json,'$.text') FROM whatsapp_sends ORDER BY sequence",
    )
    .fetch_all(&mut db)
    .await
    .unwrap();
    db.close().await.unwrap();
    rows
}

async fn has_queue_intent(c: &Case, message: &MessageId) -> bool {
    let mut db = db(c).await;
    let found = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM execution_window_queue WHERE message_id=?)",
    )
    .bind(message.to_string())
    .fetch_one(&mut db)
    .await
    .unwrap();
    db.close().await.unwrap();
    found
}

pub(super) fn answers<'a>(c: &'a Case, ingress: &Ingress) -> CommandAnswers<'a> {
    CommandAnswers {
        store: &c.store,
        producer_store: &c.bound,
        credential: &c.token,
        producer: &c.producer,
        scope: ingress.scope.clone(),
        owner: c.owner.clone(),
        conversation: c.conversation.clone(),
        audience: Audience { scrub_paths: true },
        relay: relay(),
        footer: DebugFooter::default(),
        app: None,
    }
}

/// `/model` without a catalog, Claude turns and a server address.
const MODEL_LIST: &str = "This chat uses the default model (gpt-6.2-sol).\n\n\
    1. default (gpt-6.2-sol) (now)\n\n\
    The list of Codex models can't be read right now. Please try again in a minute.\n\n\
    Write /model and the number or the name. An effort can follow.";

fn effect(kind: &str, command: &str, message: &MessageId) -> String {
    let command = capture(command, false).unwrap();
    format!(
        "whatsapp-egress:{kind}:{}",
        commands::reply_export_id(command.kind, &message.to_string())
    )
}

#[tokio::test]
async fn captured_commands_get_one_reply_and_no_queue_intent() {
    let c = Case::new(true).await;
    let mut ingress = Ingress::new(&c).await;
    let help = admitted(&ingress.send(&c, OWNER, "/help").await.unwrap());
    let caps = admitted(&ingress.send(&c, MEMBER, "/caps").await.unwrap());
    let owner_caps = admitted(&ingress.send(&c, OWNER, "/caps").await.unwrap());
    let tasks = admitted(&ingress.send(&c, OWNER, "/tasks").await.unwrap());
    let goals = admitted(&ingress.send(&c, OWNER, "/goal").await.unwrap());
    let task = admitted(&ingress.send(&c, OWNER, "/task 4 done").await.unwrap());
    let model = admitted(&ingress.send(&c, OWNER, "/model").await.unwrap());
    let text = admitted(&ingress.send(&c, OWNER, "What is open?").await.unwrap());
    for message in [&help, &caps, &owner_caps, &tasks, &goals, &task, &model] {
        assert!(!has_queue_intent(&c, message).await);
    }
    assert!(has_queue_intent(&c, &text).await);

    let driver = answers(&c, &ingress);
    let mut state = AnswerState::default();
    assert_eq!(driver.drive(&mut state).await.unwrap(), 7);
    let footer = |verb: &str| {
        format!("\n\n\u{2699}\u{fe0f} {verb} \u{b7} handled by the adapter, no model turn")
    };
    assert_eq!(
        sends(&c).await,
        vec![
            (
                effect("cmd_help", "/help", &help),
                format!(
                    "fixture: {}{}",
                    commands::WHATSAPP_HELP,
                    commands::SWITCH_FOOTER
                )
            ),
            (
                effect("cmd_caps", "/caps", &caps),
                format!("fixture: {}", commands::CAPS_REPLY)
            ),
            (
                effect("cmd_caps", "/caps", &owner_caps),
                format!("fixture: {}", commands::CAPS_REPLY)
            ),
            (
                effect("cmd_tasks", "/tasks", &tasks),
                format!("fixture: Open tasks (0){}", footer("/tasks"))
            ),
            (
                effect("cmd_goal", "/goal", &goals),
                "fixture: Goals are off for this chat.".into()
            ),
            (
                effect("cmd_tasks", "/task 4 done", &task),
                "fixture: Task T-4 wasn't found in this chat. Check /tasks.".into()
            ),
            (
                effect("cmd_model", "/model", &model),
                format!("fixture: {}{}", MODEL_LIST, commands::SWITCH_FOOTER)
            ),
        ]
    );
    // A later pass, or one after a restart, queues nothing twice.
    assert_eq!(driver.drive(&mut state).await.unwrap(), 0);
    let mut fresh = AnswerState::default();
    assert_eq!(driver.drive(&mut fresh).await.unwrap(), 0);
    assert_eq!(sends(&c).await.len(), 7);
    c.cleanup().await;
}

#[tokio::test]
async fn captured_goal_change_replays_its_receipt() {
    let c = Case::new(true).await;
    let mut ingress = Ingress::new(&c).await;
    let browser = format!("browser:{}", uuid::Uuid::new_v4().simple());
    c.store.save_session(&browser, &c.owner).await.unwrap();
    c.store
        .ledger_enroll(&browser, &c.owner, &c.conversation, true)
        .await
        .unwrap();
    c.store
        .set_task_center_goals(&browser, &c.owner, &c.conversation, true)
        .await
        .unwrap();

    let text = "/goal add Sample | done when Sample is complete";
    let message = admitted(&ingress.send(&c, OWNER, text).await.unwrap());
    assert!(!has_queue_intent(&c, &message).await);
    let driver = answers(&c, &ingress);
    assert_eq!(driver.drive(&mut AnswerState::default()).await.unwrap(), 1);
    let queued = sends(&c).await;
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].0, effect("cmd_goal", text, &message));
    assert!(queued[0].1.starts_with("fixture: Added as goal 1."));

    let commands::GoalsPlan::Change { mut body, .. } = commands::goals_tasks_plan(
        text,
        commands::Author::Owner,
        &ingress.scope.binding_id,
        &message.to_string(),
    ) else {
        panic!("expected a goal change");
    };
    body["source_message_id"] = serde_json::json!(message);
    let request: WhatsappGoalCommandRequest = serde_json::from_value(body).unwrap();
    let replay = c
        .store
        .whatsapp_command_goal_change(&c.owner, &c.conversation, message.0, &request.into())
        .await
        .unwrap();
    assert!(replay.applied && replay.duplicate);
    assert_eq!(replay.n, Some(1));
    let page = c
        .store
        .whatsapp_command_goals(&c.owner, &c.conversation, message.0)
        .await
        .unwrap();
    assert_eq!(page.goals.len(), 1);
    assert_eq!(page.goals[0].title, "Sample");
    c.cleanup().await;
}

#[tokio::test]
async fn a_command_started_before_a_restart_is_still_answered() {
    let c = Case::new(true).await;
    let mut ingress = Ingress::new(&c).await;
    let switch = admitted(&ingress.send(&c, OWNER, "/switch low").await.unwrap());
    let status = admitted(&ingress.send(&c, OWNER, "/status").await.unwrap());
    // The answerer stopped after it marked both started.
    for (message, text) in [(&switch, "/switch low"), (&status, "/status")] {
        let command = capture(text, false).unwrap();
        c.bound
            .register_automatic_reply_input(
                &c.token,
                &c.producer,
                command.kind.namespace(),
                &commands::reply_export_id(command.kind, &message.to_string()).to_string(),
            )
            .await
            .unwrap();
    }
    let driver = answers(&c, &ingress);
    assert_eq!(driver.drive(&mut AnswerState::default()).await.unwrap(), 2);
    let texts: Vec<String> = sends(&c).await.into_iter().map(|(_, text)| text).collect();
    assert_eq!(
        texts,
        vec![
            format!(
                "fixture: This chat now uses the default model (gpt-6.2-sol), low. \
                 It counts from your next message.{}",
                commands::SWITCH_FOOTER
            ),
            format!(
                "fixture: I couldn't verify this thread\u{2019}s status. No work was started.{}",
                commands::SWITCH_FOOTER
            ),
        ]
    );
    c.cleanup().await;
}

#[tokio::test]
async fn legacy_owned_binding_neither_answers_nor_mutates_the_goal_ledger() {
    let c = Case::new(true).await;
    let mut ingress = Ingress::new(&c).await;
    let browser = format!("browser:{}", uuid::Uuid::new_v4().simple());
    c.store.save_session(&browser, &c.owner).await.unwrap();
    c.store
        .ledger_enroll(&browser, &c.owner, &c.conversation, true)
        .await
        .unwrap();
    c.store
        .set_task_center_goals(&browser, &c.owner, &c.conversation, true)
        .await
        .unwrap();
    let text = "/goal add Sample | done when Sample is complete";
    let message = admitted(&ingress.send(&c, OWNER, text).await.unwrap());
    let mut db = db(&c).await;
    sqlx::query("UPDATE whatsapp_sender_accounts SET owner_kind='legacy'")
        .execute(&mut db)
        .await
        .unwrap();
    let driver = answers(&c, &ingress);
    let mut state = AnswerState::default();
    assert_eq!(driver.drive(&mut state).await.unwrap(), 0);
    assert_eq!(state.answered_through, 0);

    let commands::GoalsPlan::Change { mut body, .. } = commands::goals_tasks_plan(
        text,
        commands::Author::Owner,
        &ingress.scope.binding_id,
        &message.to_string(),
    ) else {
        panic!("expected a goal change");
    };
    body["source_message_id"] = serde_json::json!(message);
    let request: WhatsappGoalCommandRequest = serde_json::from_value(body).unwrap();
    assert!(matches!(
        c.store
            .whatsapp_command_goal_change(&c.owner, &c.conversation, message.0, &request.into())
            .await,
        Err(orkestr_v2_store_sqlite::ResourceError::Unauthorized)
    ));
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM ledger_goals")
        .fetch_one(&mut db)
        .await
        .unwrap();
    assert_eq!(n, 0);
    let response = ingress.send(&c, OWNER, text).await.unwrap();
    assert_eq!(
        response,
        IngressDisposition::Held {
            reason: orkestr_v2_contracts::whatsapp_transport::ingress::HoldReason::IntakeHeld,
        }
    );
    assert!(sends(&c).await.is_empty());
    db.close().await.unwrap();
    c.cleanup().await;
}

#[tokio::test]
async fn answered_help_never_queues_a_working_acknowledgement() {
    use super::egress_answers::{binding, relay};
    use orkestr_v2_server::whatsapp_egress::observer::{
        self, store_view::StoreView, BindingPolicy, ObserverState,
    };
    let c = Case::new(true).await;
    let mut ingress = Ingress::new(&c).await;
    admitted(&ingress.send(&c, OWNER, "/help").await.unwrap());
    let mut policy = BindingPolicy::new(relay(), 0);
    policy.acknowledgement = Some(serde_json::json!({
        "text": "Working on it", "sinceMs": 0, "group": {"deterministicAcknowledgement": true}
    }));
    let binding = binding(&c, ingress.scope.clone(), policy, None);
    let view = StoreView {
        store: &c.store,
        credential: &c.token,
        owner: c.owner.clone(),
        conversation: c.conversation.clone(),
        binding_id: Some(ingress.scope.binding_id.clone()),
        apps: None,
        runs: Default::default(),
    };
    let now = 100_000;
    let first = observer::drive_binding(&binding, &view, &mut ObserverState::default(), now, now)
        .await
        .unwrap();
    assert!(
        first
            .errors
            .iter()
            .all(|(slice, _)| *slice != "acknowledge"),
        "{first:?}"
    );
    let sent = sends(&c).await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].0.starts_with("whatsapp-egress:cmd_help:"));
    c.cleanup().await;
}

#[tokio::test]
async fn refused_member_access_change_answers_the_relay_text() {
    let c = Case::new(true).await;
    let mut ingress = Ingress::new(&c).await;
    let refused = ingress
        .send(&c, MEMBER, "please add Bob to the group")
        .await
        .unwrap();
    assert!(matches!(refused, IngressDisposition::Refused { .. }));
    let driver = RefusalAnswers {
        store: &c.store,
        producer_store: &c.bound,
        credential: &c.token,
        producer: &c.producer,
        scope: ingress.scope.clone(),
        owner: c.owner.clone(),
        conversation: c.conversation.clone(),
        relay: relay(),
        answer_unknown_senders: false,
    };
    let mut cursor = 0;
    assert_eq!(driver.drive(&mut cursor).await.unwrap(), 1);
    assert_eq!(driver.drive(&mut 0).await.unwrap(), 1);
    // A sender refused before a sequence: unknown senders stay silent
    // unless the binding asks, a revoked alias is answered.
    let observed = |provider: &str, refusal| ObservedRefusal {
        binding_id: ingress.scope.binding_id.clone(),
        provider_message_id: provider.into(),
        refusal,
    };
    assert!(!driver
        .answer_observed(&observed("stranger", CoreRefusal::UnknownSender))
        .await
        .unwrap());
    assert!(driver
        .answer_observed(&observed("revoked", CoreRefusal::RevokedSender))
        .await
        .unwrap());
    let export = |provider: &str| {
        identity::uuid5(
            identity::NOTICE,
            &format!("remote-refusal:{}:{provider}", ingress.scope.binding_id),
        )
    };
    let text = |reason: &str| {
        format!("fixture: The Rust runtime did not accept this message ({reason}). It was not run.")
    };
    assert_eq!(
        sends(&c).await,
        vec![
            (
                format!("whatsapp-egress:relay_input_refusal:{}", export("event-1")),
                text("member_not_permitted")
            ),
            (
                format!("whatsapp-egress:relay_input_refusal:{}", export("revoked")),
                text("participant_not_allowed")
            ),
        ]
    );
    c.cleanup().await;
}

/// Every intake case of the pinned adapter that Core ingress can receive.
#[tokio::test]
async fn core_ingress_decides_like_the_adapter_intake() {
    let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
    let c = Case::new(true).await;
    let mut ingress = Ingress::new(&c).await;
    let mut failures = Vec::new();
    let mut compared = 0;
    for case in fixture["intake"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let body = case["body"].as_str().unwrap();
        let attachments = case["attachments"].as_bool().unwrap();
        let want_error = case["error"].as_str();
        let want_command = &case["command"];
        // Decided before a sequence exists, in the transport peer.
        if attachments {
            let got = if !case["binding_attachments"].as_bool().unwrap() {
                Some(CoreRefusal::AttachmentsOff.reason())
            } else {
                None
            };
            if got.as_deref() != want_error
                || commands::capture(&format!("x{body}"), true).is_some()
                || !want_command.is_null()
            {
                failures.push(format!("{name}: attachments"));
            }
            compared += 1;
            continue;
        }
        // Core has no excluded-input list and no `/lanes`, and the relay
        // never forwards an empty body.
        if case["excluded"].as_bool().unwrap()
            || case["lanes"].as_bool().unwrap()
            || body.trim().is_empty()
            || !case["binding_attachments"].as_bool().unwrap()
        {
            continue;
        }
        let sender = match case["role"].as_str().unwrap() {
            "owner" => OWNER,
            "member" => MEMBER,
            _ => "unlisted-sender",
        };
        let got: Result<Option<Value>, String> = match ingress.send(&c, sender, body).await {
            Err(StoreError::NotFound) => {
                let known = c
                    .store
                    .whatsapp_ingress_sender(&ingress.scope.binding_id, sender)
                    .await
                    .unwrap();
                assert!(known.is_none(), "{name}");
                Err(CoreRefusal::UnknownSender.reason())
            }
            Err(error) => panic!("{name}: {error:?}"),
            Ok(IngressDisposition::Refused { .. }) => {
                let refusal = c
                    .store
                    .whatsapp_ingress_refusals(&c.owner, &ingress.scope.binding_id, 0, 256)
                    .await
                    .unwrap()
                    .pop()
                    .unwrap();
                Err(CoreRefusal::from_receipt(&refusal).unwrap().reason())
            }
            Ok(disposition) => {
                let message = admitted(&disposition);
                let listed = c
                    .store
                    .whatsapp_ingress_commands(&c.owner, &ingress.scope.binding_id, 0, 256)
                    .await
                    .unwrap()
                    .into_iter()
                    .find(|command| command.message_id == message);
                if listed.is_none() != has_queue_intent(&c, &message).await {
                    failures.push(format!("{name}: queue intent"));
                }
                Ok(listed.map(|listed| {
                    let command = commands::Command::from(listed.command);
                    serde_json::json!({"kind": command.kind.as_str(), "text": command.text})
                }))
            }
        };
        let want = match want_error {
            Some(error) => Err(error.to_owned()),
            None => Ok(Some(want_command.clone()).filter(|command| !command.is_null())),
        };
        if got != want {
            failures.push(format!("{name}: got {got:?}, want {want:?}"));
        }
        compared += 1;
    }
    assert!(compared >= 35, "compared {compared}");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    c.cleanup().await;
}
