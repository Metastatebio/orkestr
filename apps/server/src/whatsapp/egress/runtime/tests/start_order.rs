//! The first pass after a start: every chat's history is read once, so the
//! chats with something to say must not wait for the others.
use super::*;
use orkestr_v2_application::IntakeStore;
use orkestr_v2_contracts::{ConversationPostAuthor, ConversationPostRequest, OwnerId};
use orkestr_v2_store_sqlite::whatsapp_switch::{
    register_default_egress_policy, ManifestAlias, ManifestBinding, ManifestChatKind, ManifestRole,
};

const CHATS: usize = 76;
/// How long one chat's history takes: the whole pass takes over seven seconds.
const PACE: Duration = Duration::from_millis(100);

fn name(n: usize) -> String {
    format!("fixture-chat-{n:02}")
}

async fn add_chat(h: &Harness, shared: &EgressHandle, owner: &OwnerId, n: usize) -> ConversationId {
    let conversation = Uuid::new_v4().to_string();
    sqlx::query("INSERT INTO conversations(id,owner_id,standalone) VALUES(?,?,1)")
        .bind(&conversation)
        .bind(owner.to_string())
        .execute(&mut h.db().await)
        .await
        .unwrap();
    let binding = ManifestBinding {
        binding_id: name(n),
        chat_id: format!("{}@g.us", name(n)),
        chat_kind: ManifestChatKind::Group,
        conversation_id: conversation.clone(),
        pending_limit: 8,
        attachments_enabled: true,
        instructions_path: None,
        label_owner: false,
        egress_policy: None,
        aliases: vec![ManifestAlias {
            sender_id: "owner2@c.us".into(),
            participant_id: "owner".into(),
            role: ManifestRole::Owner,
            label: "Owner".into(),
        }],
    };
    h.store
        .enroll_whatsapp_binding(ACCOUNT, owner, &binding)
        .await
        .unwrap();
    let conversation = ConversationId(conversation.parse().unwrap());
    shared
        .add_binding(&name(n), conversation.clone())
        .await
        .unwrap();
    conversation
}

/// The chat with a waiting message is the last by name and goes first. A post
/// that arrives while the others are still read goes out before them, and the
/// ready line is only written once every chat was read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_chat_with_news_does_not_wait_for_the_history_of_the_others() {
    let h = Harness::with_manifest_policy(true).await;
    let route = h.start().await;
    let _authority = wait_authority(&route).await;
    let shared = route.egress().unwrap().shared().clone();
    let (owner, _) = h
        .store
        .credentials("synthetic-owner")
        .await
        .unwrap()
        .unwrap();
    let policy = serde_json::from_value(json!({
        "selector_sha256": "d".repeat(64), "owner_only_verified": true,
        "has_listed_participants": false, "progress_updates": true, "deep_heartbeat": true,
        "work_notices": false, "deep_updates": null, "local_reply_mirror": true,
        "connected_assistant_label": null, "goal_footer_default": false,
        "reply_prefix": null, "max_reply_chars": null, "append_debug_footer": false,
        "footer_suppressed": false, "acknowledgement": null
    }))
    .unwrap();
    register_default_egress_policy(&owner.to_string(), ACCOUNT, Some(policy));
    let mut chats = Vec::new();
    for n in 1..CHATS {
        chats.push(add_chat(&h, &shared, &owner, n).await);
    }
    let last = name(CHATS - 1);
    let waiting = chats.last().unwrap();
    h.store
        .admit(
            &owner,
            waiting,
            &orkestr_v2_contracts::MessageInput {
                client_message_id: Uuid::new_v4().to_string(),
                text: "Synthetic question".into(),
            },
        )
        .await
        .unwrap();

    let mut producer = produce::Producer::new(shared, h.store.clone(), None);
    producer.set_pace(PACE);
    let post = async {
        tokio::time::sleep(PACE * 10).await;
        h.store
            .create_conversation_post(
                &h.token,
                &owner,
                waiting,
                &ConversationPostRequest {
                    request_key: "news".into(),
                    author: ConversationPostAuthor::Coordinator,
                    label: None,
                    text: "Synthetic answer".into(),
                    provider: None,
                    model: None,
                    reasoning_effort: None,
                    include_needs_you_footer: false,
                    approval: None,
                },
            )
            .await
            .unwrap();
    };
    let (first, ()) = tokio::join!(producer.pass(), post);
    assert_eq!(
        producer.driven()[0],
        last,
        "the waiting message's chat is first"
    );
    assert!(
        first.len() < CHATS,
        "the pass ends early for the news: {}",
        first.len()
    );
    assert_eq!(
        producer.last_summary(),
        None,
        "not ready before every chat was read"
    );
    let read = producer.driven().len();
    for _ in 0..CHATS {
        producer.pass().await;
        if producer.last_summary().is_some() {
            break;
        }
    }
    assert_eq!(producer.last_summary(), Some((CHATS, CHATS, 0)));
    assert_eq!(
        producer.driven()[read],
        last,
        "the news goes before the unread chats"
    );
    let all: std::collections::BTreeSet<&String> = producer.driven().iter().collect();
    assert_eq!(all.len(), CHATS, "every chat was read");
    route.shutdown().await;
}
