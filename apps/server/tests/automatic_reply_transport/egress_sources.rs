//! Core-native egress sources queue posts and digests once, in order, and
//! only for a binding whose sender Core owns.
use super::fixture::Case;
use orkestr_v2_contracts::{ConversationPostAuthor, ConversationPostRequest, ConversationSettings};
use orkestr_v2_server::whatsapp_egress::{
    adapter_exports::{Audience, ExportIdentity},
    identity,
    sources::{Binding, GoalsLine, RelaySettings, SourceReport},
};
use orkestr_v2_server::whatsapp_rendering::DebugFooter;
use orkestr_v2_store_sqlite::{whatsapp_egress::SendScope, PostListing};
use sqlx::{sqlite::SqliteConnectOptions, Connection, SqliteConnection};

pub(super) fn binding<'a>(c: &'a Case, scope: SendScope) -> Binding<'a> {
    Binding {
        store: &c.store,
        producer_store: &c.bound,
        credential: &c.token,
        producer: &c.producer,
        scope,
        owner: c.owner.clone(),
        conversation: c.conversation.clone(),
        audience: Audience { scrub_paths: true },
        routine: false,
        goals: GoalsLine::Fixed(None),
        settings: ConversationSettings::defaults(c.conversation.clone()),
        agent: ExportIdentity::default(),
        relay: RelaySettings {
            reply_prefix: "fixture:".into(),
            limit: 40_000,
            append_debug_footer: false,
            footer_suppressed: false,
        },
        footer: DebugFooter::default(),
        attachment_export: None,
        work_notices: false,
    }
}

pub(super) fn send_scope(scope: &orkestr_v2_contracts::whatsapp_transport::Scope) -> SendScope {
    SendScope {
        binding_id: scope.binding_id.as_str().into(),
        account_id: scope.account_id.as_str().into(),
        chat_id: scope.chat_id.as_str().into(),
        chat_kind: "group".into(),
    }
}

async fn post(c: &Case, key: &str, author: ConversationPostAuthor, text: &str) -> uuid::Uuid {
    c.store
        .create_conversation_post(
            &c.token,
            &c.owner,
            &c.conversation,
            &ConversationPostRequest {
                request_key: key.into(),
                author,
                label: None,
                text: text.into(),
                provider: None,
                model: None,
                reasoning_effort: None,
                include_needs_you_footer: false,
                approval: None,
            },
        )
        .await
        .unwrap()
        .post
        .id
}

pub(super) async fn sends(c: &Case) -> Vec<(String, i64, String)> {
    let mut db = SqliteConnection::connect_with(
        &SqliteConnectOptions::new().filename(c.root.join("core.sqlite3")),
    )
    .await
    .unwrap();
    let rows = sqlx::query_as(
        "SELECT source_effect_id,sequence,json_extract(action_json,'$.text') FROM whatsapp_sends ORDER BY sequence",
    )
    .fetch_all(&mut db)
    .await
    .unwrap();
    db.close().await.unwrap();
    rows
}

#[tokio::test]
async fn posts_queue_once_in_order_and_are_marked_delivered() {
    let c = Case::new(true).await;
    let scope = send_scope(&c.provision_whatsapp().await);
    let first = post(
        &c,
        "first",
        ConversationPostAuthor::Coordinator,
        "Status: green.",
    )
    .await;
    let second = post(
        &c,
        "second",
        ConversationPostAuthor::Operator,
        "Disk at /var/lib/x/disk.img is 80% full.",
    )
    .await;
    let driver = binding(&c, scope);
    assert_eq!(driver.drive_posts().await.unwrap(), 2);
    let queued = sends(&c).await;
    let reply = |id: uuid::Uuid| identity::uuid5(identity::POST, &format!("reply:{id}"));
    assert_eq!(
        queued,
        vec![
            (
                format!("whatsapp-egress:post_coordinator:{}", reply(first)),
                1,
                "fixture: Status: green.".to_owned()
            ),
            (
                format!("whatsapp-egress:post_operator:{}", reply(second)),
                2,
                "fixture: Disk at disk.img (not attached) is 80% full.".to_owned()
            ),
        ]
    );
    let pending = c
        .store
        .conversation_posts(
            &c.token,
            &c.owner,
            &c.conversation,
            PostListing::Pending,
            20,
        )
        .await
        .unwrap();
    assert!(pending.is_empty());
    // A later pass finds nothing and queues nothing twice.
    assert_eq!(driver.drive_posts().await.unwrap(), 0);
    assert_eq!(sends(&c).await.len(), 2);
    c.cleanup().await;
}

#[tokio::test]
async fn adapter_served_binding_keeps_posts_and_digests_pending() {
    let c = Case::new(true).await;
    let scope = send_scope(&c.provision_whatsapp().await);
    let mut db = SqliteConnection::connect_with(
        &SqliteConnectOptions::new().filename(c.root.join("core.sqlite3")),
    )
    .await
    .unwrap();
    sqlx::query("UPDATE whatsapp_sender_accounts SET owner_kind='legacy'")
        .execute(&mut db)
        .await
        .unwrap();
    db.close().await.unwrap();
    post(
        &c,
        "kept",
        ConversationPostAuthor::Coordinator,
        "Kept for the adapter.",
    )
    .await;
    let driver = binding(&c, scope);
    assert_eq!(driver.drive_posts().await.unwrap(), 0);
    assert_eq!(driver.drive_digests().await.unwrap(), 0);
    // The refusal is reported, so the producer counts the binding as not open.
    let fenced = SourceReport {
        taken: 0,
        fenced: true,
    };
    assert_eq!(driver.drive_posts_report().await.unwrap(), fenced);
    assert_eq!(driver.drive_digests_report().await.unwrap(), fenced);
    assert!(sends(&c).await.is_empty());
    let pending = c
        .store
        .conversation_posts(
            &c.token,
            &c.owner,
            &c.conversation,
            PostListing::Pending,
            20,
        )
        .await
        .unwrap();
    assert_eq!(pending.len(), 1);
    c.cleanup().await;
}

#[tokio::test]
async fn long_post_queues_its_first_part_then_the_stored_document() {
    use orkestr_v2_server::message_attachments::ExportDir;
    use orkestr_v2_server::whatsapp_egress::relay;
    let c = Case::new(true).await;
    let scope = send_scope(&c.provision_whatsapp().await);
    let text = "Sentence number one is here. ".repeat(60);
    let id = post(&c, "long", ConversationPostAuthor::Coordinator, &text).await;
    let mut driver = binding(&c, scope.clone());
    driver.relay.limit = 1_000;
    let export = ExportDir {
        dir: c.root.join("exports"),
        gid: None,
    };
    driver.attachment_export = Some(&export);
    assert_eq!(driver.drive_posts().await.unwrap(), 1);
    assert_eq!(driver.drive_posts().await.unwrap(), 0);
    let mut db = SqliteConnection::connect_with(
        &SqliteConnectOptions::new().filename(c.root.join("core.sqlite3")),
    )
    .await
    .unwrap();
    // Part, text, file name, media type, file length and digest.
    type Part = (
        i64,
        String,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<String>,
    );
    let rows: Vec<Part> = sqlx::query_as(
        "SELECT s.part_index, json_extract(s.action_json,'$.text'),
                    json_extract(s.action_json,'$.attachment.filename'),
                    json_extract(s.action_json,'$.attachment.media_type'),
                    f.byte_length, f.sha256
             FROM whatsapp_sends s LEFT JOIN whatsapp_send_files f USING(send_id)
             ORDER BY s.sequence",
    )
    .fetch_all(&mut db)
    .await
    .unwrap();
    db.close().await.unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0].0, 0);
    assert!(rows[0].1.starts_with("fixture: Sentence number one"));
    assert!(rows[0]
        .1
        .ends_with(&format!("\n\n{}", relay::ATTACHED_MARKER)));
    assert!(rows[0].2.is_none());
    let reply = identity::uuid5(identity::POST, &format!("reply:{id}"));
    let document = text.trim();
    assert_eq!(rows[1].0, 1);
    assert_eq!(rows[1].1, "");
    assert_eq!(
        rows[1].2.as_deref(),
        Some(relay::document_name(&reply.to_string()).as_str())
    );
    assert_eq!(rows[1].3.as_deref(), Some("text/markdown"));
    assert_eq!(rows[1].4, Some(document.len() as i64));
    let sha = rows[1].5.clone().unwrap();
    let copy = export
        .dir
        .join(c.conversation.to_string())
        .join(format!("{sha}.md"));
    assert_eq!(std::fs::read_to_string(copy).unwrap(), document);
    c.cleanup().await;
}

#[tokio::test]
async fn background_posts_follow_the_work_notice_gate() {
    let c = Case::new(true).await;
    let scope = send_scope(&c.provision_whatsapp().await);
    let key = |hex: &str| format!("codex-coordinator-background-1800000000-{}", hex.repeat(32));
    post(
        &c,
        &key("a"),
        ConversationPostAuthor::Coordinator,
        "Dropped while the gate is off.",
    )
    .await;
    let mut driver = binding(&c, scope);
    // Gate off: taken from the adapter's list but never sent.
    assert_eq!(driver.drive_posts().await.unwrap(), 1);
    assert!(sends(&c).await.is_empty());
    let id = post(
        &c,
        &key("b"),
        ConversationPostAuthor::Coordinator,
        "Background progress.",
    )
    .await;
    driver.work_notices = true;
    assert_eq!(driver.drive_posts().await.unwrap(), 1);
    let reply = identity::uuid5(identity::POST, &format!("reply:{id}"));
    assert_eq!(
        sends(&c).await,
        vec![(
            format!("whatsapp-egress:post_work_status:{reply}"),
            1,
            "fixture: Background progress.".to_owned()
        )]
    );
    c.cleanup().await;
}

/// A post whose send committed but whose delivery mark did not is adopted on
/// the next pass, even though its live footer has changed since: exactly one
/// send, the post marked delivered, and later posts flow.
#[tokio::test]
async fn a_lost_delivery_mark_is_adopted_after_the_footer_changed() {
    let c = Case::new(true).await;
    let scope = send_scope(&c.provision_whatsapp().await);
    let footer = |load_pct| DebugFooter {
        load_pct,
        ..DebugFooter::default()
    };
    let mut first = binding(&c, scope.clone());
    first.relay.append_debug_footer = true;
    first.footer = footer(10);
    let id = post(
        &c,
        "first",
        ConversationPostAuthor::Coordinator,
        "First status.",
    )
    .await;
    assert_eq!(first.drive_posts().await.unwrap(), 1);
    assert_eq!(sends(&c).await.len(), 1);
    assert!(sends(&c).await[0].2.contains("load:10%"));
    // The mark did not commit (busy timeout or restart between the writes).
    let mut db = SqliteConnection::connect_with(
        &SqliteConnectOptions::new().filename(c.root.join("core.sqlite3")),
    )
    .await
    .unwrap();
    sqlx::query("DROP TRIGGER conversation_posts_fixed")
        .execute(&mut db)
        .await
        .unwrap();
    sqlx::query("UPDATE conversation_posts SET delivered_ms=NULL WHERE id=?")
        .bind(id.to_string())
        .execute(&mut db)
        .await
        .unwrap();
    db.close().await.unwrap();
    let mut again = binding(&c, scope.clone());
    again.relay.append_debug_footer = true;
    again.footer = footer(11);
    assert_eq!(
        again.drive_posts().await.unwrap(),
        1,
        "the queued send is adopted"
    );
    assert_eq!(sends(&c).await.len(), 1, "no second send");
    let pending = c
        .store
        .conversation_posts(
            &c.token,
            &c.owner,
            &c.conversation,
            PostListing::Pending,
            20,
        )
        .await
        .unwrap();
    assert!(pending.is_empty(), "the post is marked delivered");
    post(
        &c,
        "second",
        ConversationPostAuthor::Coordinator,
        "Second status.",
    )
    .await;
    assert_eq!(again.drive_posts().await.unwrap(), 1);
    let queued = sends(&c).await;
    assert_eq!(queued.len(), 2);
    assert!(queued[1].2.contains("Second status.") && queued[1].2.contains("load:11%"));
    c.cleanup().await;
}

/// A post or a timer digest with a file marker takes the file along; one that
/// cannot go is named.
#[tokio::test]
async fn posts_and_digests_carry_their_files() {
    use orkestr_v2_server::message_attachments::ExportDir;
    let c = Case::new(true).await;
    let scope = send_scope(&c.provision_whatsapp().await);
    let marker = c.export_attachment().await;
    post(
        &c,
        "with-file",
        ConversationPostAuthor::Coordinator,
        &format!("Post with a file.\n{marker}"),
    )
    .await;
    let unknown = uuid::Uuid::new_v4();
    let mut db = SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(c.root.join("core.sqlite3"))
            .foreign_keys(false),
    )
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO timer_digests(id,owner_id,namespace,conversation_id,slot_ms,text,item_count,
           created_ms,delivered_ms) VALUES(?,?,?,?,1,?,1,1,NULL)",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(c.owner.to_string())
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(c.conversation.to_string())
    .bind(format!(
        "Digest with files.\n{marker}\n[orkestr-attachment manifest={unknown} reference={unknown} name=\"lost.pdf\"]\n- 07:00 Low signal {marker}"
    ))
    .execute(&mut db)
    .await
    .unwrap();
    db.close().await.unwrap();
    let export = ExportDir {
        dir: c.root.clone(),
        gid: None,
    };
    let mut driver = binding(&c, scope);
    driver.attachment_export = Some(&export);
    assert_eq!(driver.drive_posts().await.unwrap(), 1);
    assert_eq!(driver.drive_digests().await.unwrap(), 1);
    let rows = sends(&c).await;
    let texts: Vec<&str> = rows.iter().map(|row| row.2.as_str()).collect();
    assert_eq!(texts.len(), 4, "{texts:?}");
    assert!(texts[0].contains("Post with a file.") && texts[1].is_empty());
    assert!(texts[2].contains("Digest with files.") && texts[3].is_empty());
    assert!(texts[2].contains("Not sent on WhatsApp: lost.pdf (unavailable)."));
    // A digest line that carries a flattened marker shows no raw marker.
    assert!(texts[2].contains("- 07:00 Low signal "));
    assert!(!texts[2].contains("orkestr-attachment"), "{}", texts[2]);
    c.cleanup().await;
}

/// A digest collects several answers: every file goes, in further messages if
/// one is full.
#[tokio::test]
async fn a_digest_with_many_files_sends_them_all() {
    use orkestr_v2_server::message_attachments::ExportDir;
    let c = Case::new(true).await;
    let scope = send_scope(&c.provision_whatsapp().await);
    let markers = files(&c, 9).await;
    let mut db = raw(&c).await;
    sqlx::query(
        "INSERT INTO timer_digests(id,owner_id,namespace,conversation_id,slot_ms,text,item_count,
           created_ms,delivered_ms) VALUES(?,?,?,?,1,?,1,1,NULL)",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(c.owner.to_string())
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(c.conversation.to_string())
    .bind(format!("Digest: nine files.\n{markers}"))
    .execute(&mut db)
    .await
    .unwrap();
    db.close().await.unwrap();
    let export = ExportDir {
        dir: c.root.clone(),
        gid: None,
    };
    let mut driver = binding(&c, scope);
    driver.attachment_export = Some(&export);
    assert_eq!(driver.drive_digests().await.unwrap(), 1);
    assert_eq!(driver.drive_digests().await.unwrap(), 0);
    let texts: Vec<String> = sends(&c).await.into_iter().map(|row| row.2).collect();
    // Two texts and nine files.
    assert_eq!(texts.len(), 11, "{texts:?}");
    assert!(texts[0].contains("Digest: nine files."));
    assert!(texts[8].contains("file-7.txt, file-8.txt"), "{texts:?}");
    assert_eq!(texts.iter().filter(|text| text.is_empty()).count(), 9);
    assert!(!texts.concat().contains("Not sent"));
    c.cleanup().await;
}

async fn raw(c: &Case) -> SqliteConnection {
    SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(c.root.join("core.sqlite3"))
            .foreign_keys(false),
    )
    .await
    .unwrap()
}

/// `count` distinct agent files; their marker lines.
async fn files(c: &Case, count: usize) -> String {
    let mut markers = Vec::new();
    for index in 0..count {
        let name = format!("file-{index}.txt");
        let (manifest, reference) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        markers.push(
            c.export_file(manifest, reference, (&name, "text/plain"), name.as_bytes())
                .await,
        );
    }
    markers.join("\n")
}

/// The generated document takes one of the eight places: the last file is
/// named, everything else goes, and so does the next post.
#[tokio::test]
async fn a_long_post_with_eight_files_names_the_one_that_does_not_fit() {
    use orkestr_v2_server::message_attachments::ExportDir;
    let c = Case::new(true).await;
    let scope = send_scope(&c.provision_whatsapp().await);
    let text = "Sentence number one is here. ".repeat(60);
    let markers = files(&c, 8).await;
    let author = ConversationPostAuthor::Coordinator;
    post(&c, "long", author, &format!("{text}\n{markers}")).await;
    post(&c, "next", author, "The next post.").await;
    let export = ExportDir {
        dir: c.root.clone(),
        gid: None,
    };
    let mut driver = binding(&c, scope);
    driver.relay.limit = 1_000;
    driver.attachment_export = Some(&export);
    assert_eq!(driver.drive_posts().await.unwrap(), 2);
    let rows = sends(&c).await;
    // Preview, "Not sent" line, document, seven files, the next post.
    assert_eq!(rows.len(), 11, "{rows:?}");
    assert_eq!(
        rows[1].2,
        "Not sent on WhatsApp: file-7.txt (more than 8 files). It is in the Orkestr app."
    );
    assert!(rows[2..10].iter().all(|row| row.2.is_empty()));
    assert!(rows[10].2.contains("The next post."));
    c.cleanup().await;
}

/// Without a place for the document the texts go alone, once, and later posts
/// follow.
#[tokio::test]
async fn refused_file_parts_are_named_and_hold_nothing_back() {
    let c = Case::new(true).await;
    let scope = send_scope(&c.provision_whatsapp().await);
    let text = "Sentence number one is here. ".repeat(60);
    let author = ConversationPostAuthor::Coordinator;
    let id = post(&c, "long", author, &text).await;
    post(&c, "next", author, "The next post.").await;
    let mut driver = binding(&c, scope);
    driver.relay.limit = 1_000;
    assert_eq!(driver.drive_posts().await.unwrap(), 2);
    assert_eq!(driver.drive_posts().await.unwrap(), 0);
    let rows = sends(&c).await;
    let reply = identity::uuid5(identity::POST, &format!("reply:{id}"));
    let name = orkestr_v2_server::whatsapp_egress::relay::document_name(&reply.to_string());
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert!(rows[0].2.contains("Sentence number one"));
    assert_eq!(
        rows[1].2,
        format!("Not sent on WhatsApp: {name} (could not be sent). It is in the Orkestr app.")
    );
    assert!(rows[2].2.contains("The next post."));
    c.cleanup().await;
}

/// The document was stored, but its post was not queued; then the copy of a
/// file disappears and the text changes. The stored document goes.
#[tokio::test]
async fn a_document_stored_before_an_interrupted_enqueue_is_used_again() {
    use orkestr_v2_server::message_attachments::ExportDir;
    let c = Case::new(true).await;
    let scope = send_scope(&c.provision_whatsapp().await);
    let marker = files(&c, 1).await;
    let text = "Sentence number one is here. ".repeat(60);
    let author = ConversationPostAuthor::Coordinator;
    post(&c, "long", author, &format!("{text}\n{marker}")).await;
    let export = ExportDir {
        dir: c.root.clone(),
        gid: None,
    };
    let mut driver = binding(&c, scope);
    driver.relay.limit = 1_000;
    driver.attachment_export = Some(&export);
    let mut db = raw(&c).await;
    sqlx::query(
        "CREATE TRIGGER interrupted BEFORE INSERT ON whatsapp_sends
         BEGIN SELECT RAISE(ABORT,'interrupted'); END",
    )
    .execute(&mut db)
    .await
    .unwrap();
    assert!(driver.drive_posts().await.is_err());
    sqlx::query("DROP TRIGGER interrupted")
        .execute(&mut db)
        .await
        .unwrap();
    let folder = c.root.join(c.conversation.to_string());
    for entry in std::fs::read_dir(&folder).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|extension| extension == "txt") {
            std::fs::remove_file(path).unwrap();
        }
    }
    assert_eq!(driver.drive_posts().await.unwrap(), 1);
    let rows = sends(&c).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    let bytes: i64 = sqlx::query_scalar("SELECT byte_length FROM whatsapp_send_files")
        .fetch_one(&mut db)
        .await
        .unwrap();
    db.close().await.unwrap();
    assert_eq!(bytes, text.trim().len() as i64);
    c.cleanup().await;
}
