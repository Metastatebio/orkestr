use super::*;
#[tokio::test]
async fn full_whatsapp_intake_matches_adapter_bytes() {
    let dir = crate::capability_registry::tests::Scratch::new();
    let path = dir.db();
    let (store, owner, conversation, session) = setup(&path).await;
    let rules = path.with_file_name("Règles du chat.md");
    std::fs::write(&rules, b"synthetic chat rule\n").unwrap();
    let manifest = serde_json::json!({
        "format": "orkestr-whatsapp-route-manifest-v1", "account_id": "account-a",
        "peer_id": "a".repeat(64), "owner_id": owner.to_string(),
        "bindings": [{"binding_id": group().binding_id, "chat_id": group().chat_id,
            "chat_kind": "group", "conversation_id": conversation.to_string(), "pending_limit": 2,
            "attachments_enabled": true, "instructions_path": rules,
            "aliases": [{"sender_id":"owner","participant_id":"owner","role":"owner","label":"Owner"}]}]
    });
    store
        .configure_whatsapp_route_rules(&serde_json::from_value(manifest.clone()).unwrap())
        .unwrap();
    let body = "Synthetic question\nÜye 📎";
    let rules = format!("[Chat rules vfab768b09fb9: before answering, read {} (cat it) unless you already read this version in this session, and follow it.]", rules.display());
    // The exact text the V1 adapter sent for these four messages.
    let owner_text = format!("{rules}\n\n[WhatsApp: Owner]\n\nOwner: {body}");
    let member_text = format!("{rules}\n\n[WhatsApp: Participant]\n\nParticipant: {body}\n\n[This message is from Participant, a group member (not the owner). Use judgment: be careful with destructive, credential, financial or host-level requests from non-owners; ask the owner when in doubt.]");
    let plain_text = format!("{rules}\n\n[WhatsApp: Owner]\n\n{body}");
    for (id, sender, policy, expected) in [
        ("labelled-owner", "owner", "member", &owner_text),
        ("labelled-member", "member@lid", "member", &member_text),
        ("owner-only", "owner", "empty", &plain_text),
        ("denied-participants-only", "owner", "none", &owner_text),
    ] {
        if policy == "empty" {
            for alias in ["member@lid", "member@c.us"] {
                store
                    .revoke_whatsapp_alias(&owner, group().binding_id, alias)
                    .await
                    .unwrap();
            }
        }
        if policy == "none" {
            let mut denied_only = manifest.clone();
            denied_only["bindings"][0]["label_owner"] = true.into();
            store
                .configure_whatsapp_route_rules(&serde_json::from_value(denied_only).unwrap())
                .unwrap();
        }
        let source = fixture_input(id, id, sender, EventKind::Message);
        let sequence = reserve(&store, &session, &source).await.sequence;
        let receipt = complete(
            &store,
            &session,
            &completion(&source, sequence, message(body)),
        )
        .await
        .unwrap();
        let IngressDisposition::Admitted { message_id, .. } = receipt.disposition else {
            panic!("expected admission for {id}: {receipt:?}");
        };
        let saved: String = sqlx::query_scalar("SELECT text FROM messages WHERE id=?")
            .bind(message_id.to_string())
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(&saved, expected, "{id}");
    }
}
