use super::*;
use std::{path::Path, process::Command};

const ADAPTER_INTAKE: &str = r#"
import sys
from types import SimpleNamespace
sys.path.insert(0, sys.argv[1])
from compat.v1_runtime import config as binding_config, intake, participants
from compat.v1_runtime.worker import Worker

path, sender, label, body, policy = sys.argv[2:]
config = {'account_id': 'account-a', 'chat_id': '1000@g.us',
          'public_thread_id': 'group-binding', 'allowed_principals': ['owner'],
          'owner_label': 'Owner', 'participants': {
              'member': [{'ids': ['member@lid', 'member@c.us'], 'label': 'Participant', 'role': 'member'}],
              'none': [{'ids': ['12345@lid'], 'label': 'Blocked', 'role': 'none'}],
              'empty': [],
          }[policy]}
if policy == 'none':
    binding_config.participants(config['participants'], config['allowed_principals'])
role = 'owner' if sender == 'owner' else 'member'
text = f'[WhatsApp: {label}]\n\n{body}'
author = participants.author(config, {
    'externalPrincipal': {'connector': 'whatsapp', 'accountId': 'account-a',
                          'chatId': '1000@g.us', 'threadId': 'group-binding',
                          'senderId': sender, 'participantId': sender},
    'senderParticipantId': sender, 'from': sender, 'senderTrustLevel': role,
    'senderEffectiveRole': role, 'text': text,
})
author['labelled'] = participants.labelled(config, author)
def call(method, route, request, allowed):
    assert (method, route) == ('POST', '/messages')
    assert request['author'] == role
    sys.stdout.buffer.write(request['text'].encode('utf-8'))
    return {'status': 'accepted', 'message_id': 'fixture-msg', 'event_id': 'fixture-event', 'sequence': 1}
worker = SimpleNamespace(ledger=SimpleNamespace(save=lambda _: None, routine_footer=False),
                         client=SimpleNamespace(features={'message_author'}), call=call,
                         fire_trigger=lambda _: None, instructions_path=path,
                         note_instructions_size=lambda _: None)
worker.with_rules = lambda data, text: Worker.with_rules(worker, data, text)
assert intake.admit(worker, {'keys': {'message': 'fixture'}, 'text': text, 'author': author}, merge_burst=False)
"#;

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
    let adapter = std::env::var_os("ORKESTR_TEST_ADAPTER_ROOT").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.."),
        std::path::PathBuf::from,
    );
    let body = "Synthetic question\nÜye 📎";
    for (id, sender, label, policy) in [
        ("labelled-owner", "owner", "Owner", "member"),
        ("labelled-member", "member@lid", "Participant", "member"),
        ("owner-only", "owner", "Owner", "empty"),
        ("denied-participants-only", "owner", "Owner", "none"),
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
        let output = Command::new("python3")
            .args(["-I", "-S", "-B", "-c", ADAPTER_INTAKE])
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .arg(&adapter)
            .arg(&rules)
            .args([sender, label, body, policy])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(saved, String::from_utf8(output.stdout).unwrap(), "{id}");
    }
}
