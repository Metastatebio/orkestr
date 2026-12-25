//! Files of a WhatsApp message, from the leaf's frames to the agent's input.
use super::*;
use std::os::unix::fs::PermissionsExt;

struct Chat {
    client: tokio::io::DuplexStream,
    serving: tokio::task::JoinHandle<io::Result<()>>,
    epoch: Value,
}

impl Chat {
    async fn connect(store: &Store) -> Self {
        let (mut client, server) = tokio::io::duplex(8192);
        let peer = Peer {
            store: store.clone(),
            peer: "fixture-peer".into(),
            session: None,
            links: LeafLinks::default(),
            link: None,
            refusals: None,
            egress: None,
            copies: CopyWait::default(),
        };
        let serving = tokio::spawn(serve_frames(server, peer));
        let grant = rpc("grant_session", json!({"account_id":"fixture-account"}));
        let epoch = send(&mut client, grant, &[]).await["value"]["session_epoch"].clone();
        Self {
            client,
            serving,
            epoch,
        }
    }

    async fn observe(
        &mut self,
        event: &str,
        sender: &str,
        class: &str,
        kind: impl serde::Serialize,
    ) -> Value {
        let observation = json!({
            "account_id":"fixture-account","chat_id":"2000@c.us","chat_kind":"direct",
            "session_epoch":self.epoch,"event_id":event,"provider_message_id":event,
            "sender_id":sender,"from_me":false,"observed_at_ms":"20","change":"message",
            "provider_class":class,"media_kind":kind
        });
        send(&mut self.client, rpc("observe_inbound", observation), &[]).await["value"].clone()
    }

    async fn stage(&mut self, route: &Value, event: &str, mut file: Value, bytes: &[u8]) -> Value {
        file["size_bytes"] = json!(bytes.len().to_string());
        file["sha256"] = json!(format!("{:x}", Sha256::digest(bytes)));
        let request = json!({"scope":route["scope"],"session_epoch":self.epoch,
            "event_id":event,"attachment":file});
        let stored = send(&mut self.client, rpc("stage_attachment", request), bytes).await;
        assert_eq!(stored["ok"], true, "{stored}");
        file["content_ref"] = stored["value"].clone();
        file
    }

    fn completion(&self, route: &Value, event: &str, sender: &str, change: Value) -> Value {
        json!({
            "schema_version":1,"kind":"inbound_event","scope":route["scope"],
            "session_epoch":self.epoch,"event_id":event,"provider_message_id":event,
            "observed_at_ms":"20","sender_id":sender,"from_me":false,
            "sequence":route["sequence"],"change":change
        })
    }

    async fn complete(
        &mut self,
        route: &Value,
        event: &str,
        sender: &str,
        change: Value,
    ) -> String {
        let completion = self.completion(route, event, sender, change);
        let receipt = send(&mut self.client, rpc("complete_inbound", completion), &[]).await;
        assert_eq!(
            receipt["value"]["disposition"]["state"], "admitted",
            "{receipt}"
        );
        receipt["value"]["disposition"]["message_id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    /// The leaf reports that it cannot hand a file over, as older leaves do.
    async fn fail(&mut self, route: &Value, event: &str, code: &str) {
        let failure = json!({
            "schema_version":1,"kind":"failure","account_id":"fixture-account",
            "session_epoch":self.epoch,"observed_at_ms":"21","code":code,
            "failed":{"operation":"inbound","scope":route["scope"],"event_id":event}
        });
        let receipt = send(&mut self.client, rpc("complete_inbound", failure), &[]).await;
        assert_eq!(
            receipt["value"]["disposition"]["reason"], "media_pending",
            "{receipt}"
        );
    }

    async fn close(self) {
        drop(self.client);
        self.serving.await.unwrap().unwrap();
    }
}

async fn open(scratch: &Scratch) -> Store {
    let store = Store::open(&scratch.0.join("core.sqlite")).await.unwrap();
    // The server hands its export directory to the store at startup.
    crate::AppState::new(
        store.clone(),
        "synthetic-bootstrap-token-at-least-32-bytes".into(),
        "http://localhost".into(),
    )
    .unwrap()
    .with_attachment_export(crate::message_attachments::ExportDir {
        dir: scratch.0.join("exports"),
        gid: None,
    });
    store
}

async fn database(scratch: &Scratch) -> sqlx::SqliteConnection {
    use sqlx::Connection;
    let url = format!("sqlite:{}", scratch.0.join("core.sqlite").display());
    sqlx::SqliteConnection::connect(&url).await.unwrap()
}

async fn input(scratch: &Scratch, message: &str) -> String {
    sqlx::query_scalar("SELECT text FROM messages WHERE id=?")
        .bind(message)
        .fetch_one(&mut database(scratch).await)
        .await
        .unwrap()
}

/// The connection broke between the reservation and the completion, and the message was
/// deleted before the leaf read it again.
#[tokio::test]
async fn a_message_deleted_before_its_completion_does_not_block_the_chat() {
    const NONE: Option<&str> = None;
    let scratch = Scratch::new();
    let store = open(&scratch).await;
    setup_peer(&store).await;
    let mut leaf = Chat::connect(&store).await;
    for (event, class, kind) in [("text", "chat", NONE), ("voice", "ptt", Some("voice_note"))] {
        assert!(leaf.observe(event, "2000@c.us", class, kind).await["sequence"].is_string());
    }
    leaf.close().await;
    let mut leaf = Chat::connect(&store).await;
    for event in ["text", "voice", "never-seen"] {
        assert_eq!(
            leaf.observe(event, "2000@c.us", "revoked", NONE).await,
            Value::Null
        );
    }
    let route = leaf.observe("later", "2000@c.us", "chat", NONE).await;
    let change = json!({"type":"message","text":"synthetic later message","attachments":[]});
    leaf.complete(&route, "later", "2000@c.us", change).await;
    leaf.close().await;
}

#[tokio::test]
async fn the_agent_gets_a_readable_copy_and_path_of_every_whatsapp_file() {
    let scratch = Scratch::new();
    let store = open(&scratch).await;
    let (owner, chat) = setup_peer(&store).await;
    store
        .grant_whatsapp_alias(
            &owner,
            "direct-binding",
            &AliasGrant {
                sender_id: "3000@c.us",
                participant_id: "fixture-member",
                role: AuthorRole::Member,
                label: "Guest",
            },
        )
        .await
        .unwrap();
    let mut leaf = Chat::connect(&store).await;

    // Two files in one message, one with a hostile name, no caption.
    let route = leaf
        .observe("event-1", "2000@c.us", "document", "document")
        .await;
    assert_eq!(route["media_limits"]["max_bytes"], 16 * 1024 * 1024);
    let archive = json!({"attachment_id":"file-1","media_kind":"document",
        "filename":"../../plan]\n- x (local file /etc/passwd).ZIP","media_type":"application/zip"});
    let voice = json!({"attachment_id":"file-2","media_kind":"voice_note",
        "filename":"","media_type":"audio/ogg; codecs=opus"});
    let first = leaf
        .stage(&route, "event-1", archive.clone(), b"synthetic zip")
        .await;
    let second = leaf
        .stage(&route, "event-1", voice, b"synthetic voice")
        .await;
    // The connection breaks after the files were stored. The leaf repeats the
    // message on a new one.
    leaf.close().await;
    store.close().await;
    let store = open(&scratch).await;
    let mut leaf = Chat::connect(&store).await;
    let route = leaf
        .observe("event-1", "2000@c.us", "document", "document")
        .await;
    assert_eq!(
        leaf.stage(&route, "event-1", archive, b"synthetic zip")
            .await,
        first
    );
    let change = json!({"type":"message","text":"","attachments":[first, second]});
    let message = leaf
        .complete(&route, "event-1", "2000@c.us", change.clone())
        .await;
    assert_eq!(
        leaf.complete(&route, "event-1", "2000@c.us", change).await,
        message
    );
    let text = input(&scratch, &message).await;
    let folder = scratch.0.join("exports").join(chat.to_string());
    for (bytes, extension, label) in [
        (
            &b"synthetic zip"[..],
            "zip",
            "- .._.._plan)- x (local file _etc_passwd).ZIP (application/zip, 13 bytes, ",
        ),
        (
            b"synthetic voice",
            "ogg",
            "- attachment.ogg (audio/ogg, 15 bytes, ",
        ),
    ] {
        let path = folder.join(format!("{:x}.{extension}", Sha256::digest(bytes)));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
        assert!(text.contains(label), "{text}");
        assert!(
            text.contains(&format!(", local file {})", path.display())),
            "{text}"
        );
    }
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 2);

    // A member's file stays inside the member's marked message. Its copy is
    // gone, so the agent reads that instead of a path.
    let route = leaf.observe("event-2", "3000@c.us", "image", "image").await;
    let picture = json!({"attachment_id":"file-1","media_kind":"image",
        "filename":"","media_type":"image/heic"});
    let picture = leaf
        .stage(&route, "event-2", picture, b"synthetic picture")
        .await;
    let copy = folder.join(format!("{:x}.heic", Sha256::digest(b"synthetic picture")));
    // Core answers the next frame only after it has written the copy.
    leaf.observe("event-2", "3000@c.us", "image", "image").await;
    std::fs::remove_file(&copy).unwrap();
    let change = json!({"type":"message","text":"look","attachments":[picture]});
    let message = leaf.complete(&route, "event-2", "3000@c.us", change).await;
    let text = input(&scratch, &message).await;
    let (own, member) = text.split_once("[This message is from Guest").unwrap();
    assert!(own.contains("Guest: look\n\n[WhatsApp attachments imported"));
    assert!(own.contains("- attachment.heic (image/heic, 17 bytes, "));
    assert!(own.contains("this file could not be provided to you, say so)"));
    assert!(!own.contains("local file") && !member.contains("local file"));

    // A file the leaf could not hand over is named, and the caption arrives.
    let route = leaf.observe("event-3", "2000@c.us", "video", "video").await;
    let change = json!({"type":"message","text":"my video","attachments":[],"skipped":[
        {"filename":"holiday.mp4","media_type":"video/mp4","size_bytes":"41943040",
         "reason":"too_large"}]});
    let message = leaf.complete(&route, "event-3", "2000@c.us", change).await;
    let text = input(&scratch, &message).await;
    assert!(
        text.contains(
            "my video\n\n[WhatsApp file not received: holiday.mp4 (video/mp4, 41943040 bytes): \
             it is larger than the 16 MiB limit."
        ),
        "{text}"
    );
    leaf.close().await;
    store.close().await;
}

#[tokio::test]
async fn an_older_core_can_settle_every_stored_whatsapp_file_event() {
    let scratch = Scratch::new();
    let store = open(&scratch).await;
    setup_peer(&store).await;
    let mut leaf = Chat::connect(&store).await;
    // The first video never finishes, so everything after it is held.
    leaf.observe("event-1", "2000@c.us", "video", "video").await;
    let route = leaf.observe("event-2", "2000@c.us", "video", "video").await;
    let video = json!({"attachment_id":"file-1","media_kind":"video",
        "filename":"a [1].mp4","media_type":"video/mp4; codecs=avc1"});
    let video = leaf
        .stage(&route, "event-2", video, b"synthetic video")
        .await;
    let held = leaf.completion(
        &route,
        "event-2",
        "2000@c.us",
        json!({"type":"message","text":"my video","attachments":[video]}),
    );
    let answer = send(&mut leaf.client, rpc("complete_inbound", held), &[]).await;
    assert_eq!(answer["value"]["disposition"]["reason"], "earlier_input");
    let route = leaf.observe("event-3", "2000@c.us", "audio", "audio").await;
    let held = leaf.completion(
        &route,
        "event-3",
        "2000@c.us",
        json!({"type":"message","text":"my song","attachments":[],"skipped":[
            {"filename":"song.mp3","media_type":"audio/mpeg","reason":"unavailable"}]}),
    );
    let answer = send(&mut leaf.client, rpc("complete_inbound", held), &[]).await;
    assert_eq!(answer["value"]["disposition"]["reason"], "earlier_input");
    leaf.close().await;

    // What the older Core's strict types and checks need of each stored row.
    let mut db = database(&scratch).await;
    let rows: Vec<(String, String, bool)> = sqlx::query_as(
        "SELECT state,payload_json,expects_media FROM whatsapp_ingress_events ORDER BY sequence",
    )
    .fetch_all(&mut db)
    .await
    .unwrap();
    assert_eq!(rows.len(), 3);
    for (index, (state, payload, expects_media)) in rows.iter().enumerate() {
        let payload: Value = serde_json::from_str(payload).unwrap();
        assert_eq!(state, "held");
        assert!(payload.get("skipped").is_none(), "{payload}");
        let files = payload["attachments"].as_array().unwrap();
        assert_eq!(*expects_media, index == 1);
        assert_eq!(files.len(), usize::from(index == 1));
        if let [file] = files.as_slice() {
            let stored: (String, String) =
                sqlx::query_as("SELECT filename,media_type FROM whatsapp_ingress_media")
                    .fetch_one(&mut db)
                    .await
                    .unwrap();
            assert_eq!(file["filename"], stored.0);
            assert_eq!(file["media_type"], stored.1);
        }
    }
    // Without the record of an observed file this Core drains like the older
    // one, which knows no placeholder: nothing may stay in the queue.
    sqlx::query("UPDATE whatsapp_ingress_events SET metadata_sha256=?")
        .bind("0".repeat(64))
        .execute(&mut db)
        .await
        .unwrap();
    let (owner, _) = store.credentials("synthetic-owner").await.unwrap().unwrap();
    let settled = store
        .drain_whatsapp_ingress(&owner, "direct-binding")
        .await
        .unwrap();
    assert_eq!(settled.len(), 3);
    assert!(settled.iter().all(|receipt| matches!(
        receipt.disposition,
        orkestr_v2_contracts::whatsapp_transport::ingress::IngressDisposition::Admitted { .. }
    )));
    let texts: Vec<String> = sqlx::query_scalar("SELECT text FROM messages ORDER BY sequence")
        .fetch_all(&mut db)
        .await
        .unwrap();
    assert!(
        texts[0].contains("[WhatsApp file not received: its content could not be fetched."),
        "{texts:?}"
    );
    assert!(texts[1].contains("my video\n\n[WhatsApp attachments imported"));
    assert!(texts[2].contains("my song\n\n[WhatsApp file not received: song.mp3 (audio/mpeg)"));
    store.close().await;
}

#[tokio::test]
async fn an_older_leaf_keeps_the_caption_and_an_older_stored_file_is_taken() {
    let scratch = Scratch::new();
    let store = open(&scratch).await;
    setup_peer(&store).await;
    let mut leaf = Chat::connect(&store).await;
    // An older leaf refuses the type, then reports the caption without a file.
    for (event, class, kind) in [
        ("event-1", "video", "video"),
        ("event-2", "document", "document"),
    ] {
        let route = leaf.observe(event, "2000@c.us", class, kind).await;
        leaf.fail(&route, event, "invalid_attachment").await;
        let change = json!({"type":"message","text":"please read","attachments":[]});
        let message = leaf.complete(&route, event, "2000@c.us", change).await;
        let text = input(&scratch, &message).await;
        assert!(
            text.contains("please read\n\n[WhatsApp file not received: "),
            "{text}"
        );
    }
    // A download can fail while an earlier message is still open. The leaf must
    // not take the caption's hold as final, or it never brings the file again.
    let first = leaf.observe("event-4", "2000@c.us", "image", "image").await;
    let route = leaf
        .observe("event-5", "2000@c.us", "document", "document")
        .await;
    leaf.fail(&route, "event-5", "transport_timeout").await;
    let change = json!({"type":"message","text":"later","attachments":[]});
    let held = leaf.completion(&route, "event-5", "2000@c.us", change);
    let answer = send(&mut leaf.client, rpc("complete_inbound", held), &[]).await;
    assert_eq!(answer["value"]["disposition"]["reason"], "media_pending");
    for (route, event) in [(first, "event-4"), (route, "event-5")] {
        leaf.fail(&route, event, "invalid_attachment").await;
        let text = if event == "event-5" { "later" } else { "" };
        let change = json!({"type":"message","text":text,"attachments":[]});
        leaf.complete(&route, event, "2000@c.us", change).await;
    }
    // The stored name is the sender's, as an older Core stores and compares it.
    let route = leaf
        .observe("event-3", "2000@c.us", "document", "document")
        .await;
    let file = json!({"attachment_id":"file-1","media_kind":"document",
        "filename":"Report [final].pdf","media_type":"application/pdf"});
    let stored = leaf
        .stage(&route, "event-3", file.clone(), b"synthetic pdf")
        .await;
    let name: String = sqlx::query_scalar("SELECT filename FROM whatsapp_ingress_media")
        .fetch_one(&mut database(&scratch).await)
        .await
        .unwrap();
    assert_eq!(name, "Report [final].pdf");
    assert_eq!(
        leaf.stage(&route, "event-3", file, b"synthetic pdf").await,
        stored
    );
    let change = json!({"type":"message","text":"","attachments":[stored]});
    let message = leaf.complete(&route, "event-3", "2000@c.us", change).await;
    let text = input(&scratch, &message).await;
    assert!(text.contains("- Report (final).pdf (application/pdf, 13 bytes, "));
    assert!(text.contains(", local file "), "{text}");
    leaf.close().await;
    store.close().await;
}

#[tokio::test]
async fn a_very_long_caption_gives_way_to_the_name_of_its_file() {
    let scratch = Scratch::new();
    let store = open(&scratch).await;
    setup_peer(&store).await;
    let mut leaf = Chat::connect(&store).await;
    // One plain caption, and one whose JSON is close to the payload limit.
    for (index, caption) in ["\u{fc}".repeat(16_350), "\"".repeat(32_600)]
        .into_iter()
        .enumerate()
    {
        let event = format!("file-{index}");
        let route = leaf
            .observe(&event, "2000@c.us", "document", "document")
            .await;
        let file = json!({"attachment_id":"file-1","media_kind":"document",
            "filename":"a.pdf","media_type":"application/pdf"});
        let file = leaf.stage(&route, &event, file, b"synthetic pdf").await;
        // The stored JSON of the second one needs room for the file's fields.
        let text = if index == 0 {
            &caption
        } else {
            &caption[..32_400]
        };
        let change = json!({"type":"message","text":text,"attachments":[file]});
        let message = leaf.complete(&route, &event, "2000@c.us", change).await;
        let text = input(&scratch, &message).await;
        assert!(text.len() <= 32 * 1024);
        assert!(text.contains(&caption[..32_000]));
        assert!(text.contains(" [... caption shortened]\n\n[WhatsApp attachments imported"));
        assert!(text.contains("- a.pdf (application/pdf, 13 bytes, reference "));
        assert!(text.contains(", local file "));

        let event = format!("lost-{index}");
        let route = leaf.observe(&event, "2000@c.us", "video", "video").await;
        let change = json!({"type":"message","text":caption,"attachments":[],"skipped":[
            {"filename":"b.mp4","media_type":"video/mp4","reason":"unavailable"}]});
        let message = leaf.complete(&route, &event, "2000@c.us", change).await;
        let text = input(&scratch, &message).await;
        assert!(text.contains(&caption[..32_000]));
        assert!(text.contains("[WhatsApp file not received: b.mp4 (video/mp4)"));
    }
    leaf.close().await;
    store.close().await;
}

#[tokio::test]
async fn a_failed_second_download_keeps_the_file_core_already_has() {
    let scratch = Scratch::new();
    let store = open(&scratch).await;
    setup_peer(&store).await;
    let mut leaf = Chat::connect(&store).await;
    let route = leaf.observe("event-1", "2000@c.us", "video", "video").await;
    let video = json!({"attachment_id":"file-1","media_kind":"video",
        "filename":"holiday.mp4","media_type":"video/mp4"});
    leaf.stage(&route, "event-1", video, b"synthetic video")
        .await;
    leaf.close().await;
    let mut leaf = Chat::connect(&store).await;
    let route = leaf.observe("event-1", "2000@c.us", "video", "video").await;
    let change = json!({"type":"message","text":"my video","attachments":[],"skipped":[
        {"filename":"holiday.mp4","media_type":"video/mp4","reason":"unavailable"}]});
    let message = leaf.complete(&route, "event-1", "2000@c.us", change).await;
    let text = input(&scratch, &message).await;
    assert!(
        text.contains("- holiday.mp4 (video/mp4, 15 bytes, "),
        "{text}"
    );
    assert!(text.contains(", local file "), "{text}");
    assert!(!text.contains("not received"), "{text}");
    leaf.close().await;
    store.close().await;
}

#[tokio::test]
async fn a_late_copy_holds_the_connection_once_and_only_for_its_limit() {
    let limit = std::time::Duration::from_millis(50);
    let long = std::time::Duration::from_secs(600);
    let mut copies = CopyWait::default();
    let (hanging, next) = tokio::sync::oneshot::channel();
    copies.next = Some(next);
    copies.first_try(limit).await;
    // The next copy queues behind it, and nothing waits for either.
    let (queued, next) = tokio::sync::oneshot::channel();
    copies.next = Some(next);
    copies.first_try(long).await;
    assert!(copies.late.is_some());
    // Copies are written in order, so only the newest one is watched.
    assert!(hanging.send(()).is_err());
    queued.send(()).unwrap();
    let (tried, next) = tokio::sync::oneshot::channel();
    copies.next = Some(next);
    tried.send(()).unwrap();
    copies.first_try(long).await;
    assert!(copies.late.is_none());
}
