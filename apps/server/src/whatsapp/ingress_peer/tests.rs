use super::*;
use orkestr_v2_store_sqlite::whatsapp_ingress::{
    AccountGrant, AliasGrant, AuthorRole, BindingGrant, BindingState,
};
use std::path::PathBuf;
use uuid::Uuid;

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("whatsapp-ingress-peer-{}", Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn send(stream: &mut tokio::io::DuplexStream, request: Value, bytes: &[u8]) -> Value {
    let request = serde_json::to_vec(&request).unwrap();
    stream.write_u32(request.len() as u32).await.unwrap();
    stream.write_u32(bytes.len() as u32).await.unwrap();
    stream.write_all(&request).await.unwrap();
    stream.write_all(bytes).await.unwrap();
    let size = stream.read_u32().await.unwrap() as usize;
    assert_eq!(stream.read_u32().await.unwrap(), 0);
    let mut response = vec![0; size];
    stream.read_exact(&mut response).await.unwrap();
    serde_json::from_slice(&response).unwrap()
}

fn rpc(method: &str, value: Value) -> Value {
    json!({"kind":"request","id":"test-request","method":method,"value":value})
}

#[tokio::test]
async fn whatsapp_ingress_peer_handles_unverified_authors_and_replays_held_media() {
    let scratch = Scratch::new();
    let store = Store::open(&scratch.0.join("core.sqlite")).await.unwrap();
    let chat = store
        .setup("synthetic-owner", "synthetic-hash")
        .await
        .unwrap();
    let (owner, _) = store.credentials("synthetic-owner").await.unwrap().unwrap();
    let binding = BindingScope {
        binding_id: "direct-binding",
        chat_id: "2000@c.us",
        chat_kind: intake::ChatKind::Direct,
    };
    store
        .grant_whatsapp_account(&AccountGrant {
            account_id: "fixture-account",
            peer_id: "fixture-peer",
            enabled: true,
        })
        .await
        .unwrap();
    store
        .grant_whatsapp_binding(&BindingGrant {
            scope: binding,
            account_id: "fixture-account",
            owner: &owner,
            conversation: &chat,
            pending_limit: 8,
            attachments_enabled: true,
            read_receipts_enabled: true,
        })
        .await
        .unwrap();
    store
        .grant_whatsapp_alias(
            &owner,
            "direct-binding",
            &AliasGrant {
                sender_id: "2000@c.us",
                participant_id: "fixture-owner",
                role: AuthorRole::Owner,
                label: "Owner",
            },
        )
        .await
        .unwrap();
    store
        .set_whatsapp_intake(&owner, "direct-binding", BindingState::Enabled, false)
        .await
        .unwrap();
    const BROWSER_CREDENTIAL: &str = "synthetic-ingress-browser";
    store
        .save_session(BROWSER_CREDENTIAL, &owner)
        .await
        .unwrap();
    let (mut client, server) = tokio::io::duplex(8192);
    let peer = |peer: &str| Peer {
        store: store.clone(),
        peer: peer.into(),
        session: None,
    };
    let wrong = peer("other-authenticated-peer");
    let (mut denied_client, denied_server) = tokio::io::duplex(1024);
    let denied = tokio::spawn(serve_frames(denied_server, wrong));
    let grant = rpc("grant_session", json!({"account_id":"fixture-account"}));
    assert_eq!(
        send(&mut denied_client, grant.clone(), &[]).await["ok"],
        false
    );
    drop(denied_client);
    denied.await.unwrap().unwrap();

    let serving = tokio::spawn(serve_frames(server, peer("fixture-peer")));
    let session = send(&mut client, grant, &[]).await;
    assert_eq!(session["value"]["session_epoch"], "1");
    let epoch = &session["value"]["session_epoch"];
    let mut observation = json!({
        "account_id":"fixture-account","chat_id":"2000@c.us","chat_kind":"direct",
        "session_epoch":epoch,"event_id":"event-1","provider_message_id":"source-1",
        "sender_id":null,"from_me":false,"observed_at_ms":"9007199254740993",
        "change":"message","provider_class":"document","media_kind":"document"
    });
    let missing = send(
        &mut client,
        rpc("observe_inbound", observation.clone()),
        &[],
    )
    .await;
    assert!(missing["value"].is_null());
    observation["sender_id"] = json!("2000@c.us");
    observation["chat_kind"] = json!("group");
    let wrong_chat = send(
        &mut client,
        rpc("observe_inbound", observation.clone()),
        &[],
    )
    .await;
    assert!(wrong_chat["value"].is_null());
    observation["chat_kind"] = json!("direct");
    let response = send(
        &mut client,
        rpc("observe_inbound", observation.clone()),
        &[],
    )
    .await;
    let route = &response["value"];
    assert_eq!(route["sequence"], "1");

    let mut completion = json!({
        "schema_version":1,"kind":"inbound_event","scope":route["scope"],"session_epoch":epoch,
        "event_id":"event-1","provider_message_id":"source-1","observed_at_ms":"9007199254740993",
        "sender_id":"2000@c.us","from_me":false,"sequence":"1",
        "change":{"type":"message","text":"Here is the document","attachments":[]}
    });
    let pending = send(
        &mut client,
        rpc("complete_inbound", completion.clone()),
        &[],
    )
    .await;
    assert_eq!(pending["value"]["disposition"]["reason"], "media_pending");
    let bytes = b"synthetic document";
    let mut attachment = json!({
        "attachment_id":"file-1","filename":"fixture.txt","media_kind":"document","media_type":"text/plain",
        "size_bytes":bytes.len().to_string(),"sha256":format!("{:x}", Sha256::digest(bytes))
    });
    let stage = rpc(
        "stage_attachment",
        json!({
            "scope":route["scope"],"session_epoch":epoch,"event_id":"event-1","attachment":attachment
        }),
    );
    assert_eq!(
        send(&mut client, stage.clone(), b"wrong bytes").await["ok"],
        false
    );
    let stored = send(&mut client, stage.clone(), bytes).await;
    assert_eq!(stored["ok"], true);
    assert_eq!(stored, send(&mut client, stage, bytes).await);
    let changed = b"changed document";
    let mut changed_attachment = attachment.clone();
    changed_attachment["size_bytes"] = json!(changed.len().to_string());
    changed_attachment["sha256"] = json!(format!("{:x}", Sha256::digest(changed)));
    let changed_stage = rpc(
        "stage_attachment",
        json!({
            "scope":route["scope"],"session_epoch":epoch,"event_id":"event-1","attachment":changed_attachment
        }),
    );
    assert_eq!(send(&mut client, changed_stage, changed).await["ok"], false);
    let hidden = store
        .attachment_manifests_authenticated(BROWSER_CREDENTIAL, &owner, &chat, None, 4)
        .await
        .unwrap();
    assert!(hidden.manifests.is_empty());
    attachment["content_ref"] = stored["value"].clone();
    completion["change"]["attachments"] = json!([attachment]);
    let admitted = send(
        &mut client,
        rpc("complete_inbound", completion.clone()),
        &[],
    )
    .await;
    assert_eq!(
        admitted["value"]["disposition"]["state"], "admitted",
        "{admitted}"
    );
    assert_eq!(
        admitted,
        send(&mut client, rpc("complete_inbound", completion), &[]).await
    );
    let visible = store
        .attachment_manifests_authenticated(BROWSER_CREDENTIAL, &owner, &chat, None, 4)
        .await
        .unwrap();
    assert_eq!(visible.manifests.len(), 1);
    let reference = &visible.manifests[0].references[0];
    assert_eq!(
        reference.message_id.as_ref().unwrap().to_string(),
        admitted["value"]["disposition"]["message_id"]
            .as_str()
            .unwrap()
    );
    let download_retry = json!({
        "schema_version":1,"kind":"inbound_event","scope":route["scope"],"session_epoch":epoch,
        "event_id":"event-1","provider_message_id":"source-1","observed_at_ms":"9007199254740993",
        "sender_id":"2000@c.us","from_me":false,"sequence":"1",
        "change":{"type":"message","text":"Here is the document","attachments":[]}
    });
    let missing_media_retry = send(&mut client, rpc("complete_inbound", download_retry), &[]).await;
    assert_eq!(missing_media_retry, admitted);
    let replay = send(&mut client, rpc("observe_inbound", observation), &[]).await;
    assert_eq!(replay["value"]["receipt"], admitted["value"]);

    assert!(!store
        .whatsapp_read_eligible(false, "direct-binding", "source-1")
        .await
        .unwrap());
    drop(client);
    serving.await.unwrap().unwrap();
    store.close().await;
}

#[tokio::test]
async fn whatsapp_ingress_peer_rejects_an_oversized_frame_before_receiving_payload() {
    let scratch = Scratch::new();
    let store = Store::open(&scratch.0.join("core.sqlite")).await.unwrap();
    let (mut client, server) = tokio::io::duplex(32);
    let task = tokio::spawn(serve_frames(
        server,
        Peer {
            store,
            peer: "fixture".into(),
            session: None,
        },
    ));
    client
        .write_u32((MAX_CONTROL_BYTES + 1) as u32)
        .await
        .unwrap();
    client.write_u32(0).await.unwrap();
    assert_eq!(
        task.await.unwrap().unwrap_err().kind(),
        ErrorKind::InvalidData
    );
}
