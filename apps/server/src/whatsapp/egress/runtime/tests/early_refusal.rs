//! A message Core refuses before it has a sequence, from the leaf's frame to
//! the line in the chat.
use super::*;
use orkestr_v2_contracts::OwnerId;
use orkestr_v2_store_sqlite::whatsapp_ingress::{AliasGrant, AuthorRole};

const NO_ACCESS: &str =
    "I did not read a message here: its sender can't use this assistant in this chat.";
const NO_FILES: &str =
    "This chat takes no files, so I did not read the message with the file. Please send it as text.";

/// The leaf reports a message; Core gives it no route.
async fn refused(leaf: &mut Leaf, epoch: &Value, event: &str, sender: &str, image: bool) {
    let (class, media) = if image {
        ("image", json!("image"))
    } else {
        ("chat", Value::Null)
    };
    let answer = call(
        leaf,
        "observe_inbound",
        json!({
            "account_id": ACCOUNT, "chat_id": CHAT, "chat_kind": "group",
            "session_epoch": epoch, "event_id": event, "provider_message_id": event,
            "sender_id": sender, "from_me": false, "observed_at_ms": "1", "change": "message",
            "provider_class": class, "media_kind": media
        }),
        &[],
    )
    .await
    .unwrap();
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(answer["value"], Value::Null, "{answer}");
}

/// The next line in the chat, taken by WhatsApp.
async fn told(leaf: &mut Leaf, provider: &str) -> String {
    let send = next_send(leaf).await;
    report(leaf, accepted(&send, provider)).await;
    send["action"]["text"].as_str().unwrap().to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_known_person_is_told_once_a_day_and_a_stranger_nothing() {
    let h = Harness::with_manifest_policy(true).await;
    let route = h.start().await;
    let authority = wait_authority(&route).await;
    h.grant(&route, &authority).await;
    let (_, owner, _) = h
        .store
        .whatsapp_egress_route_scope(BINDING)
        .await
        .unwrap()
        .expect("egress binding");
    let owner = OwnerId(owner.parse().unwrap());
    for member in ["member@c.us", "other@c.us"] {
        let alias = AliasGrant {
            sender_id: member,
            participant_id: member,
            role: AuthorRole::Member,
            label: "Member",
        };
        h.store
            .grant_whatsapp_alias(&owner, BINDING, &alias)
            .await
            .unwrap();
    }
    h.store
        .revoke_whatsapp_alias(&owner, BINDING, "member@c.us")
        .await
        .unwrap();
    let (mut leaf, epoch) = h.connect().await;

    refused(&mut leaf, &epoch, "stranger-1", "stranger@c.us", false).await;
    refused(&mut leaf, &epoch, "revoked-1", "member@c.us", false).await;
    let text = told(&mut leaf, "answer-1").await;
    assert_eq!(text, format!("fixture: {NO_ACCESS}"));
    refused(&mut leaf, &epoch, "revoked-2", "member@c.us", false).await;

    sqlx::query("UPDATE whatsapp_ingress_bindings SET attachments_enabled=0 WHERE binding_id=?")
        .bind(BINDING)
        .execute(&mut h.db().await)
        .await
        .unwrap();
    refused(&mut leaf, &epoch, "stranger-2", "stranger@c.us", true).await;
    refused(&mut leaf, &epoch, "revoked-3", "member@c.us", true).await;
    refused(&mut leaf, &epoch, "file-1", "other@c.us", true).await;
    let text = told(&mut leaf, "answer-2").await;
    assert_eq!(text, format!("fixture: {NO_FILES}"));
    refused(&mut leaf, &epoch, "file-2", "other@c.us", true).await;
    quiet(&mut leaf, 1500).await;
    assert_eq!(h.sends().await.values().sum::<i64>(), 2);
    route.shutdown().await;
}
