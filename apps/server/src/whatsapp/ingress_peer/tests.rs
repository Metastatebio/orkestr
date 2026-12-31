use super::*;
use orkestr_v2_contracts::{ConversationId, OwnerId};
use orkestr_v2_store_sqlite::whatsapp_ingress::{
    AccountGrant, AliasGrant, AuthorRole, BindingGrant, BindingState,
};
use std::path::PathBuf;
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

mod files;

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
    send_frame(stream, &serde_json::to_vec(&request).unwrap(), bytes).await;
    let size = stream.read_u32().await.unwrap() as usize;
    assert_eq!(stream.read_u32().await.unwrap(), 0);
    let mut response = vec![0; size];
    stream.read_exact(&mut response).await.unwrap();
    serde_json::from_slice(&response).unwrap()
}

async fn send_frame(stream: &mut tokio::io::DuplexStream, request: &[u8], bytes: &[u8]) {
    stream.write_u32(request.len() as u32).await.unwrap();
    stream.write_u32(bytes.len() as u32).await.unwrap();
    stream.write_all(request).await.unwrap();
    stream.write_all(bytes).await.unwrap();
}

fn rpc(method: &str, value: Value) -> Value {
    json!({"kind":"request","id":"test-request","method":method,"value":value})
}

async fn setup_peer(store: &Store) -> (OwnerId, ConversationId) {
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
    (owner, chat)
}

#[tokio::test]
async fn whatsapp_ingress_peer_handles_unverified_authors_and_replays_held_media() {
    let scratch = Scratch::new();
    let store = Store::open(&scratch.0.join("core.sqlite")).await.unwrap();
    let (owner, chat) = setup_peer(&store).await;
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
        links: LeafLinks::default(),
        link: None,
        refusals: None,
        egress: None,
        copies: CopyWait::default(),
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
    let timeout = json!({
        "schema_version":1,"kind":"failure","account_id":"fixture-account","session_epoch":epoch,
        "observed_at_ms":"9007199254740999","code":"transport_timeout",
        "failed":{"operation":"inbound","scope":route["scope"],"event_id":"event-1"}
    });
    for _ in 0..5 {
        assert_eq!(
            send(&mut client, rpc("complete_inbound", timeout.clone()), &[]).await,
            pending
        );
    }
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

    // The binding's stored read-receipt flag does not matter.
    let signals = send(
        &mut client,
        rpc(
            "chat_signals",
            json!({"account_id":"fixture-account","session_epoch":epoch}),
        ),
        &[],
    )
    .await;
    assert_eq!(
        signals["value"],
        json!({"chats":[{"chat_id":route["scope"]["chat_id"],"chat_kind":"direct","accepted":["source-1"],"working":true}]})
    );
    let foreign = json!({"account_id":"fixture-account","session_epoch":"99"});
    assert_eq!(
        send(&mut client, rpc("chat_signals", foreign), &[]).await["ok"],
        false
    );
    drop(client);
    serving.await.unwrap().unwrap();
    store.close().await;
}

#[tokio::test]
async fn whatsapp_ingress_peer_settles_68391_byte_completion_and_drains_fifo() {
    let scratch = Scratch::new();
    let store = Store::open(&scratch.0.join("core.sqlite")).await.unwrap();
    setup_peer(&store).await;
    let (mut client, server) = tokio::io::duplex(8192);
    let serving = tokio::spawn(serve_frames(
        server,
        Peer {
            store: store.clone(),
            peer: "fixture-peer".into(),
            session: None,
            links: LeafLinks::default(),
            link: None,
            refusals: None,
            egress: None,
            copies: CopyWait::default(),
        },
    ));
    let session = send(
        &mut client,
        rpc("grant_session", json!({"account_id":"fixture-account"})),
        &[],
    )
    .await;
    let epoch = &session["value"]["session_epoch"];
    let head = json!({
        "account_id":"fixture-account","chat_id":"2000@c.us","chat_kind":"direct",
        "session_epoch":epoch,"event_id":"oversized-head","provider_message_id":"oversized-head",
        "sender_id":"2000@c.us","from_me":false,"observed_at_ms":"20",
        "change":"message","provider_class":"chat","media_kind":null
    });
    let mut tail = head.clone();
    tail["event_id"] = json!("valid-tail");
    tail["provider_message_id"] = json!("valid-tail");
    let head_route = send(&mut client, rpc("observe_inbound", head.clone()), &[]).await;
    let tail_route = send(&mut client, rpc("observe_inbound", tail.clone()), &[]).await;
    let mut completion = json!({
        "schema_version":1,"kind":"inbound_event","scope":tail_route["value"]["scope"],
        "session_epoch":epoch,"event_id":"valid-tail","provider_message_id":"valid-tail",
        "sender_id":"2000@c.us","from_me":false,"sequence":"2","observed_at_ms":"20",
        "change":{"type":"message","text":"ordinary text","attachments":[]}
    });
    let held = send(
        &mut client,
        rpc("complete_inbound", completion.clone()),
        &[],
    )
    .await;
    assert_eq!(held["value"]["disposition"]["reason"], "earlier_input");

    completion["event_id"] = head["event_id"].clone();
    completion["provider_message_id"] = head["provider_message_id"].clone();
    completion["sequence"] = head_route["value"]["sequence"].clone();
    let overhead = {
        completion["change"]["text"] = json!("");
        serde_json::to_vec(&completion).unwrap().len()
    };
    // Match the reported frame size with multibyte text and no JSON padding.
    let text_bytes = 68_391 - overhead;
    completion["change"]["text"] = json!("🙂".repeat(text_bytes / 4) + &"a".repeat(text_bytes % 4));
    let control = serde_json::to_vec(&completion).unwrap();
    assert_eq!(control.len(), 68_391);
    send_frame(&mut client, &control, &[]).await;
    let replay = send(&mut client, rpc("observe_inbound", head), &[]).await;
    assert_eq!(
        replay["value"]["receipt"],
        json!({"event_id":"oversized-head","sequence":"1","disposition":{
            "state":"refused","reason":"unsupported_input"
        }})
    );
    let drained = send(&mut client, rpc("observe_inbound", tail), &[]).await;
    assert_eq!(
        drained["value"]["receipt"]["disposition"]["state"],
        "admitted"
    );
    drop(client);
    serving.await.unwrap().unwrap();
    store.close().await;
}

#[tokio::test]
async fn whatsapp_ingress_peer_retries_a_full_binding_on_the_same_session() {
    let scratch = Scratch::new();
    let store = Store::open(&scratch.0.join("core.sqlite")).await.unwrap();
    setup_peer(&store).await;
    let (mut client, server) = tokio::io::duplex(8192);
    let serving = tokio::spawn(serve_frames(
        server,
        Peer {
            store: store.clone(),
            peer: "fixture-peer".into(),
            session: None,
            links: LeafLinks::default(),
            link: None,
            refusals: None,
            egress: None,
            copies: CopyWait::default(),
        },
    ));
    let session = send(
        &mut client,
        rpc("grant_session", json!({"account_id":"fixture-account"})),
        &[],
    )
    .await;
    let epoch = &session["value"]["session_epoch"];
    let observe = |index: i32| {
        json!({
            "account_id":"fixture-account","chat_id":"2000@c.us","chat_kind":"direct",
            "session_epoch":epoch,"event_id":format!("event-{index}"),
            "provider_message_id":format!("source-{index}"),"sender_id":"2000@c.us",
            "from_me":false,"observed_at_ms":index.to_string(),
            "change":"message","provider_class":"chat","media_kind":null
        })
    };
    let expect_backpressure: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../checks/tests/contracts/whatsapp/v1/ingress-backpressure.json"
    )))
    .unwrap();
    for index in 1..=8 {
        let route = send(&mut client, rpc("observe_inbound", observe(index)), &[]).await;
        assert_eq!(route["value"]["sequence"], index.to_string());
    }

    let ninth = rpc("observe_inbound", observe(9));
    for _ in 0..2 {
        assert_eq!(
            send(&mut client, ninth.clone(), &[]).await,
            expect_backpressure
        );
    }
    let mut unreserved = observe(9);
    unreserved["replay_only"] = json!(true);
    assert_eq!(
        send(&mut client, rpc("observe_inbound", unreserved), &[]).await,
        json!({"kind":"response","id":"test-request","ok":true,"value":null})
    );
    let mut conflicting = observe(9);
    conflicting["provider_message_id"] = json!("source-1");
    assert_eq!(
        send(&mut client, rpc("observe_inbound", conflicting), &[]).await["ok"],
        false
    );

    let mut head = observe(1);
    head["replay_only"] = json!(true);
    let route = send(&mut client, rpc("observe_inbound", head), &[]).await;
    assert_eq!(route["value"]["sequence"], "1");
    let complete = |index: i32| {
        rpc(
            "complete_inbound",
            json!({
                "schema_version":1,"kind":"inbound_event","scope":route["value"]["scope"],
                "session_epoch":epoch,"sequence":index.to_string(),"event_id":format!("event-{index}"),
                "provider_message_id":format!("source-{index}"),"sender_id":"2000@c.us",
                "from_me":false,"observed_at_ms":index.to_string(),
                "change":{"type":"message","text":format!("Input {index}"),"attachments":[]}
            }),
        )
    };
    let held = send(&mut client, complete(8), &[]).await;
    assert_eq!(held["value"]["disposition"]["reason"], "earlier_input");
    let first = send(&mut client, complete(1), &[]).await;
    assert_eq!(first["value"]["disposition"]["state"], "admitted");
    let route = send(&mut client, ninth.clone(), &[]).await;
    assert_eq!(route["value"]["sequence"], "9");
    let held = send(&mut client, complete(9), &[]).await;
    assert_eq!(held["value"]["disposition"]["reason"], "earlier_input");
    assert_eq!(held, send(&mut client, complete(9), &[]).await);
    assert_eq!(
        send(&mut client, ninth, &[]).await["value"]["receipt"],
        held["value"]
    );

    drop(client);
    serving.await.unwrap().unwrap();
    store.close().await;
}

#[tokio::test]
async fn whatsapp_ingress_peer_keeps_the_grant_after_unmatched_provider_acks() {
    let scratch = Scratch::new();
    let store = Store::open(&scratch.0.join("core.sqlite")).await.unwrap();
    setup_peer(&store).await;
    let (mut client, server) = tokio::io::duplex(8192);
    let serving = tokio::spawn(serve_frames(
        server,
        Peer {
            store: store.clone(),
            peer: "fixture-peer".into(),
            session: None,
            links: LeafLinks::default(),
            link: None,
            refusals: None,
            egress: None,
            copies: CopyWait::default(),
        },
    ));
    let session = send(
        &mut client,
        rpc("grant_session", json!({"account_id":"fixture-account"})),
        &[],
    )
    .await;
    let epoch = &session["value"]["session_epoch"];
    let mut ack = json!({
        "kind":"provider_ack","account_id":"fixture-account","chat_id":"2000@c.us",
        "session_epoch":epoch,"provider_message_id":"manual-send","observed_at_ms":"1234","ack":2
    });
    write_frame(&mut client, &ack).await.unwrap();
    ack["chat_id"] = json!("9000@c.us");
    write_frame(&mut client, &ack).await.unwrap();
    ack["binding_id"] = json!("unknown-binding");
    ack["send_id"] = json!("unknown-send");
    ack["attempt_id"] = json!("unknown-attempt");
    write_frame(&mut client, &ack).await.unwrap();

    let result = send(
        &mut client,
        rpc(
            "observe_inbound",
            json!({
                "account_id":"fixture-account","chat_id":"2000@c.us","chat_kind":"direct",
                "session_epoch":epoch,"event_id":"event-1","provider_message_id":"source-1",
                "sender_id":"2000@c.us","from_me":false,"observed_at_ms":"1235",
                "change":"message","provider_class":"chat","media_kind":null
            }),
        ),
        &[],
    )
    .await;
    assert_eq!(result["value"]["sequence"], "1");
    assert!(result["value"].get("receipt").is_none());

    drop(client);
    serving.await.unwrap().unwrap();
    store.close().await;
}

#[tokio::test]
async fn whatsapp_ingress_peer_fences_provider_acks_to_the_granted_account_and_epoch() {
    let scratch = Scratch::new();
    let store = Store::open(&scratch.0.join("core.sqlite")).await.unwrap();
    setup_peer(&store).await;
    for (field, invalid) in [
        ("account_id", "other-account"),
        ("session_epoch", "0"),
        ("binding_id", "partial-correlation"),
    ] {
        let (mut client, server) = tokio::io::duplex(8192);
        let serving = tokio::spawn(serve_frames(
            server,
            Peer {
                store: store.clone(),
                peer: "fixture-peer".into(),
                session: None,
                links: LeafLinks::default(),
                link: None,
                refusals: None,
                egress: None,
                copies: CopyWait::default(),
            },
        ));
        let session = send(
            &mut client,
            rpc("grant_session", json!({"account_id":"fixture-account"})),
            &[],
        )
        .await;
        let mut ack = json!({
            "kind":"provider_ack","account_id":"fixture-account","chat_id":"2000@c.us",
            "session_epoch":session["value"]["session_epoch"],"provider_message_id":"manual-send",
            "observed_at_ms":"1234","ack":2
        });
        ack[field] = json!(invalid);
        write_frame(&mut client, &ack).await.unwrap();
        assert_eq!(
            serving.await.unwrap().unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }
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
            links: LeafLinks::default(),
            link: None,
            refusals: None,
            egress: None,
            copies: CopyWait::default(),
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

async fn write_frame(stream: &mut tokio::io::DuplexStream, value: &Value) -> io::Result<()> {
    let bytes = serde_json::to_vec(value).unwrap();
    stream.write_u32(bytes.len() as u32).await?;
    stream.write_u32(0).await?;
    stream.write_all(&bytes).await?;
    stream.flush().await
}

async fn read_frame(stream: &mut tokio::io::DuplexStream) -> Value {
    let size = stream.read_u32().await.unwrap() as usize;
    assert_eq!(stream.read_u32().await.unwrap(), 0);
    let mut body = vec![0; size];
    stream.read_exact(&mut body).await.unwrap();
    serde_json::from_slice(&body).unwrap()
}

#[tokio::test]
async fn a_granted_session_carries_group_commands_and_ends_them_on_close() {
    use orkestr_v2_contracts::whatsapp_transport::group::{GroupCommand, GroupResult};
    let scratch = Scratch::new();
    let store = Store::open(&scratch.0.join("core.sqlite")).await.unwrap();
    setup_peer(&store).await;
    let links = LeafLinks::default();
    let (refusals, mut reports) = tokio::sync::mpsc::unbounded_channel();
    let (mut client, server) = tokio::io::duplex(8192);
    let serving = tokio::spawn(serve_frames(
        server,
        Peer {
            store: store.clone(),
            peer: "fixture-peer".into(),
            session: None,
            links: links.clone(),
            link: None,
            refusals: Some(refusals),
            egress: None,
            copies: CopyWait::default(),
        },
    ));
    let metadata = || GroupCommand::GroupMetadata {
        chat_id: "120000000000000001@g.us".to_owned().try_into().unwrap(),
    };
    let deadline = std::time::Duration::from_secs(5);
    // No session yet: nothing is written.
    assert_eq!(
        links.group("fixture-account", metadata(), deadline).await,
        Err(crate::whatsapp::leaf_link::LinkError::NoSession)
    );
    let session = send(
        &mut client,
        rpc("grant_session", json!({"account_id":"fixture-account"})),
        &[],
    )
    .await;
    let epoch = session["value"]["session_epoch"].clone();
    let asking = tokio::spawn({
        let links = links.clone();
        async move { links.group("fixture-account", metadata(), deadline).await }
    });
    let command = read_frame(&mut client).await;
    assert_eq!(command["kind"], "group_command");
    assert_eq!(command["session_epoch"], epoch);
    assert_eq!(command["command"]["type"], "group_metadata");
    // A leaf request on the same connection is still answered meanwhile.
    let observed = send(
        &mut client,
        rpc(
            "observe_inbound",
            json!({
                "account_id":"fixture-account","chat_id":"2000@c.us","chat_kind":"direct",
                "session_epoch":epoch,"event_id":"event-group","provider_message_id":"source-group",
                "sender_id":"9000@c.us","from_me":false,"observed_at_ms":"1","change":"message",
                "provider_class":"chat","media_kind":null
            }),
        ),
        &[],
    )
    .await;
    assert_eq!(
        (observed["ok"].clone(), observed["value"].clone()),
        (json!(true), Value::Null)
    );
    let report = reports.try_recv().unwrap();
    assert_eq!(report.binding_id, "direct-binding");
    assert_eq!(report.provider_message_id, "source-group");
    assert_eq!(report.refusal, CoreRefusal::UnknownSender);
    write_frame(
        &mut client,
        &json!({"schema_version":1,"kind":"group_result","account_id":"fixture-account",
            "session_epoch":epoch,"command_id":command["command_id"],"observed_at_ms":"2",
            "result":{"state":"metadata","chat_id":"120000000000000001@g.us","creator_id":null,
                "members":[{"participant_id":"10000000001@c.us","admin":true}]}}),
    )
    .await
    .unwrap();
    assert!(matches!(
        asking.await.unwrap(),
        Ok(GroupResult::Metadata { members, .. }) if members.len() == 1
    ));
    // A result for an unknown command keeps the connection.
    write_frame(
        &mut client,
        &json!({"schema_version":1,"kind":"group_result","account_id":"fixture-account",
            "session_epoch":epoch,"command_id":"expired-command","observed_at_ms":"3",
            "result":{"state":"failed","code":"transport_timeout","dispatch":"unknown"}}),
    )
    .await
    .unwrap();
    let asking = tokio::spawn({
        let links = links.clone();
        async move { links.group("fixture-account", metadata(), deadline).await }
    });
    read_frame(&mut client).await;
    // The connection ends: the waiting command is unanswered and the link is gone.
    drop(client);
    serving.await.unwrap().unwrap();
    assert_eq!(
        asking.await.unwrap(),
        Err(crate::whatsapp::leaf_link::LinkError::Unanswered)
    );
    assert!(links.current("fixture-account").is_none());
    store.close().await;
}

#[tokio::test]
async fn a_group_result_from_another_epoch_closes_the_connection() {
    let scratch = Scratch::new();
    let store = Store::open(&scratch.0.join("core.sqlite")).await.unwrap();
    setup_peer(&store).await;
    let (mut client, server) = tokio::io::duplex(8192);
    let serving = tokio::spawn(serve_frames(
        server,
        Peer {
            store: store.clone(),
            peer: "fixture-peer".into(),
            session: None,
            links: LeafLinks::default(),
            link: None,
            refusals: None,
            egress: None,
            copies: CopyWait::default(),
        },
    ));
    send(
        &mut client,
        rpc("grant_session", json!({"account_id":"fixture-account"})),
        &[],
    )
    .await;
    write_frame(
        &mut client,
        &json!({"schema_version":1,"kind":"group_result","account_id":"fixture-account",
            "session_epoch":"999","command_id":"command","observed_at_ms":"3",
            "result":{"state":"failed","code":"transport_timeout","dispatch":"unknown"}}),
    )
    .await
    .unwrap();
    assert_eq!(
        serving.await.unwrap().map_err(|error| error.kind()),
        Err(ErrorKind::InvalidData)
    );
    store.close().await;
}

/// Inject a store failure on the sender session write, as a busy database
/// would: the error class is the one the report retry covers.
async fn fail_session_writes(scratch: &Scratch, on: bool) {
    use sqlx::Connection;
    let mut db = sqlx::SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new().filename(scratch.0.join("core.sqlite")),
    )
    .await
    .unwrap();
    let sql = if on {
        "CREATE TRIGGER fail_session_write BEFORE UPDATE ON whatsapp_sender_accounts
         WHEN NEW.state='ready' BEGIN SELECT RAISE(ABORT,'database is locked'); END"
    } else {
        "DROP TRIGGER fail_session_write"
    };
    sqlx::query(sql).execute(&mut db).await.unwrap();
    db.close().await.unwrap();
}

async fn sender_state(scratch: &Scratch) -> String {
    use sqlx::Connection;
    let mut db = sqlx::SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new().filename(scratch.0.join("core.sqlite")),
    )
    .await
    .unwrap();
    let state = sqlx::query_scalar("SELECT state FROM whatsapp_sender_accounts")
        .fetch_one(&mut db)
        .await
        .unwrap();
    db.close().await.unwrap();
    state
}

async fn granted_for_reports(
    scratch: &Scratch,
    store: &Store,
) -> (
    tokio::io::DuplexStream,
    tokio::task::JoinHandle<io::Result<()>>,
    Value,
) {
    setup_peer(store).await;
    // The Core sender account the grant installs and the leaf reports against.
    {
        use sqlx::Connection;
        let mut db = sqlx::SqliteConnection::connect_with(
            &sqlx::sqlite::SqliteConnectOptions::new().filename(scratch.0.join("core.sqlite")),
        )
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO whatsapp_sender_accounts(account_id,epoch,owner_kind,state)
             VALUES('fixture-account',0,'core','inactive')",
        )
        .execute(&mut db)
        .await
        .unwrap();
        db.close().await.unwrap();
    }
    let (mut client, server) = tokio::io::duplex(8192);
    let serving = tokio::spawn(serve_frames(
        server,
        Peer {
            store: store.clone(),
            peer: "fixture-peer".into(),
            session: None,
            links: LeafLinks::default(),
            link: None,
            refusals: None,
            egress: None,
            copies: CopyWait::default(),
        },
    ));
    let session = send(
        &mut client,
        rpc("grant_session", json!({"account_id":"fixture-account"})),
        &[],
    )
    .await;
    assert_eq!(sender_state(scratch).await, "connecting");
    let ready = json!({"schema_version":1,"kind":"session","state":"ready","observed_at_ms":"10",
        "account_id":"fixture-account","session_epoch":session["value"]["session_epoch"],
        "sequence":"1"});
    (client, serving, ready)
}

#[tokio::test]
async fn a_busy_store_on_a_leaf_report_is_retried_and_then_recorded() {
    let scratch = Scratch::new();
    let store = Store::open(&scratch.0.join("core.sqlite")).await.unwrap();
    let (mut client, serving, ready) = granted_for_reports(&scratch, &store).await;
    fail_session_writes(&scratch, true).await;
    write_frame(&mut client, &ready).await.unwrap();
    // The first attempts fail; the store recovers while the report still retries.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(sender_state(&scratch).await, "connecting");
    fail_session_writes(&scratch, false).await;
    let mut state = sender_state(&scratch).await;
    for _ in 0..40 {
        if state == "ready" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        state = sender_state(&scratch).await;
    }
    assert_eq!(state, "ready", "the report must be retried, not dropped");
    assert!(!serving.is_finished(), "a recovered report keeps the link");
    drop(client);
    serving.await.unwrap().unwrap();
    store.close().await;
}

#[tokio::test]
async fn a_leaf_report_that_stays_busy_closes_the_connection() {
    let scratch = Scratch::new();
    let store = Store::open(&scratch.0.join("core.sqlite")).await.unwrap();
    let (mut client, serving, ready) = granted_for_reports(&scratch, &store).await;
    fail_session_writes(&scratch, true).await;
    write_frame(&mut client, &ready).await.unwrap();
    let closed = tokio::time::timeout(std::time::Duration::from_secs(10), serving)
        .await
        .expect("the connection must close after the retry limit");
    assert_eq!(
        closed.unwrap().map_err(|error| error.kind()),
        Err(ErrorKind::InvalidData)
    );
    // The unrecorded report was never applied; closing retired the grant.
    assert_ne!(sender_state(&scratch).await, "ready");
    store.close().await;
}

#[tokio::test]
async fn an_unknown_private_sender_is_matched_by_number_and_observed_again() {
    let scratch = Scratch::new();
    let store = Store::open(&scratch.0.join("core.sqlite")).await.unwrap();
    let (owner, chat) = setup_peer(&store).await;
    store
        .grant_whatsapp_binding(&BindingGrant {
            scope: BindingScope {
                binding_id: "group-binding",
                chat_id: "3000@g.us",
                chat_kind: intake::ChatKind::Group,
            },
            account_id: "fixture-account",
            owner: &owner,
            conversation: &chat,
            pending_limit: 8,
            attachments_enabled: true,
            read_receipts_enabled: true,
        })
        .await
        .unwrap();
    for (sender_id, participant_id, role, label) in [
        ("2000@c.us", "fixture-owner", AuthorRole::Owner, "Owner"),
        ("4000@c.us", "fixture-member", AuthorRole::Member, "Member"),
    ] {
        store
            .grant_whatsapp_alias(
                &owner,
                "group-binding",
                &AliasGrant {
                    sender_id,
                    participant_id,
                    role,
                    label,
                },
            )
            .await
            .unwrap();
    }
    store
        .set_whatsapp_intake(&owner, "group-binding", BindingState::Enabled, false)
        .await
        .unwrap();
    let (mut client, server) = tokio::io::duplex(8192);
    let serving = tokio::spawn(serve_frames(
        server,
        Peer {
            store: store.clone(),
            peer: "fixture-peer".into(),
            session: None,
            links: LeafLinks::default(),
            link: None,
            refusals: None,
            egress: None,
            copies: CopyWait::default(),
        },
    ));
    let session = send(
        &mut client,
        rpc("grant_session", json!({"account_id":"fixture-account"})),
        &[],
    )
    .await;
    let epoch = session["value"]["session_epoch"].clone();
    let observed = rpc(
        "observe_inbound",
        json!({
            "account_id":"fixture-account","chat_id":"3000@g.us","chat_kind":"group",
            "session_epoch":epoch,"event_id":"event-private","provider_message_id":"source-private",
            "sender_id":"5000@lid","from_me":false,"observed_at_ms":"1","change":"message",
            "provider_class":"chat","media_kind":null
        }),
    );
    let ask = |chat: &str, phone: Value| {
        rpc(
            "match_sender",
            json!({"account_id":"fixture-account","session_epoch":epoch,"chat_id":chat,
                "sender_id":"5000@lid","phone_id":phone}),
        )
    };
    assert_eq!(
        send(&mut client, observed.clone(), &[]).await["value"],
        Value::Null
    );
    let unknown = json!({"state":"unknown","binding_id":"group-binding"});
    for (request, answer) in [
        (ask("9000@g.us", Value::Null), Value::Null),
        (ask("3000@g.us", Value::Null), unknown.clone()),
        (ask("3000@g.us", json!("4001@c.us")), unknown),
        (
            ask("3000@g.us", json!("4000@c.us")),
            json!({"state":"known","binding_id":"group-binding"}),
        ),
    ] {
        let response = send(&mut client, request, &[]).await;
        assert_eq!(
            (&response["ok"], &response["value"]),
            (&json!(true), &answer)
        );
    }
    for _ in 0..2 {
        let route = send(&mut client, observed.clone(), &[]).await;
        assert_eq!(route["value"]["sequence"], "1", "{route}");
        assert_eq!(route["value"]["scope"]["binding_id"], "group-binding");
    }
    store
        .revoke_whatsapp_alias(&owner, "group-binding", "5000@lid")
        .await
        .unwrap();
    let revoked = send(&mut client, ask("3000@g.us", json!("4000@c.us")), &[]).await;
    assert_eq!(
        (&revoked["ok"], &revoked["value"]),
        (&json!(true), &Value::Null)
    );
    drop(client);
    serving.await.unwrap().unwrap();
}
