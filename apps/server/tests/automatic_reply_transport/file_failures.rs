//! SVG reply files on the wire, and the line for a file that did not arrive or may not have.
use super::egress_sources::{binding, send_scope, sends};
use super::*;
use orkestr_v2_server::whatsapp_egress::reply_files::{not_sent_line, SEND_FAILED};
use sha2::{Digest, Sha256};

const SVG: &[u8] = b"<svg>unparsed bytes</svg>";

async fn database(c: &Case) -> sqlx::SqliteConnection {
    sqlx::SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new().filename(c.root.join("core.sqlite3")),
    )
    .await
    .unwrap()
}

async fn sql(c: &Case, statement: &str) {
    let mut db = database(c).await;
    sqlx::query(statement).execute(&mut db).await.unwrap();
    db.close().await.unwrap();
}

fn failure(send: &Value, code: &str, dispatch: &str) -> Vec<u8> {
    json_bytes(&json!({
        "schema_version": 1, "kind": "failure", "account_id": send["scope"]["account_id"],
        "session_epoch": send["session_epoch"], "observed_at_ms": "20", "code": code,
        "failed": {
            "operation": "send", "scope": send["scope"], "send_id": send["send_id"],
            "attempt_id": send["attempt_id"], "dispatch": dispatch,
        },
    }))
}

/// Queue and send one `chart.svg`; the peer, the send ID and its wire command.
async fn sent_svg(
    c: &Case,
    scope: &orkestr_v2_contracts::whatsapp_transport::Scope,
) -> (SenderPeer, String, Value) {
    let text = c
        .export_file(
            Uuid::new_v4(),
            Uuid::new_v4(),
            ("chart.svg", "image/svg+xml"),
            SVG,
        )
        .await;
    let peer = c.install_peer().await;
    let transport = whatsapp(c, &peer);
    ready(&transport, &peer, 1).await;
    let reply = WhatsAppReply {
        owner: &c.owner,
        conversation: &c.conversation,
        scope,
        input_id: c.input,
        effect: &EventId(Uuid::new_v4()),
        text: &text,
    };
    let ids = transport.queue(&reply).await.unwrap();
    // The same output is adopted: its archive has the same bytes.
    assert_eq!(transport.queue(&reply).await.unwrap(), ids);
    let send = send_whatsapp(&transport, &ids[0], &mut Vec::new()).await;
    (peer, ids[0].clone(), send)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_svg_reaches_the_leaf_as_a_zip_document() {
    let c = Case::new(true).await;
    let scope = c.provision_whatsapp().await;
    let (peer, _, send) = sent_svg(&c, &scope).await;
    let attachment = &send["action"]["attachment"];
    assert_eq!(attachment["filename"], "chart.svg.zip");
    assert_eq!(attachment["media_type"], "application/zip");
    assert_eq!(attachment["media_kind"], "document");
    let transport = whatsapp(&c, &peer);
    // Every read builds the same archive.
    for _ in 0..2 {
        transport
            .read_attachment(&json_bytes(&read_request(&send)), |bytes| {
                let (_, zip) = unpack_frame(bytes);
                assert_eq!(attachment["size_bytes"], zip.len().to_string());
                assert_eq!(attachment["sha256"], format!("{:x}", Sha256::digest(zip)));
                assert!(zip.starts_with(b"PK\x03\x04"));
                assert_eq!(&zip[30..39], b"chart.svg");
                assert_eq!(&zip[39..39 + SVG.len()], SVG);
                Ok(())
            })
            .await
            .unwrap()
            .unwrap();
    }
    // A changed delivery copy is never archived and released.
    let copy = c
        .root
        .join(c.conversation.to_string())
        .join(format!("{:x}.svg", Sha256::digest(SVG)));
    std::fs::write(copy, [b'x'; 25]).unwrap();
    assert_read_fenced(&transport, &read_request(&send)).await;
    c.cleanup().await;
}

#[tokio::test]
async fn a_refused_svg_is_named_without_the_archive_suffix() {
    let c = Case::new(true).await;
    let scope = c.provision_whatsapp().await;
    let (peer, _, send) = sent_svg(&c, &scope).await;
    whatsapp(&c, &peer)
        .observe(&failure(&send, "invalid_attachment", "not_attempted"))
        .await
        .unwrap();
    let driver = binding(&c, send_scope(&scope));
    assert_eq!(driver.drive_posts().await.unwrap(), 1);
    assert_eq!(
        sends(&c).await.pop().unwrap().2,
        not_sent_line("chart.svg", SEND_FAILED)
    );
    c.cleanup().await;
}

/// Move the moment the file was handed over `seconds` into the past.
async fn age_file(c: &Case, seconds: i64) {
    sql(
        c,
        &format!(
            "UPDATE whatsapp_send_attempts SET created_ms=(unixepoch()-{seconds})*1000
             WHERE send_id=(SELECT send_id FROM whatsapp_sends WHERE sequence=1)"
        ),
    )
    .await;
}

/// A slow upload is neither called missing nor overtaken for three minutes
/// from its start, whatever the leaf reported and also across a restart.
#[tokio::test]
async fn a_slow_file_holds_the_chat_for_three_minutes() {
    for case in [
        "pending",
        "transport_timeout",
        "transport_unavailable",
        "restart",
    ] {
        let c = Case::new(true).await;
        let scope = c.provision_whatsapp().await;
        let (peer, _, send) = sent_svg(&c, &scope).await;
        age_file(&c, 170).await;
        match case {
            "pending" => {}
            "restart" => c.store.retire_whatsapp_sender(&peer).await.unwrap(),
            code => whatsapp(&c, &peer)
                .observe(&failure(&send, code, "unknown"))
                .await
                .unwrap(),
        }
        let driver = binding(&c, send_scope(&scope));
        let open = if case == "pending" {
            "in_flight"
        } else {
            "terminal_unknown"
        };
        for (age, state, notices) in [(170, open, 0), (180, "terminal_unknown", 1)] {
            age_file(&c, age).await;
            c.store.release_due_whatsapp_unknowns().await.unwrap();
            let sent: String =
                sqlx::query_scalar("SELECT state FROM whatsapp_sends WHERE sequence=1")
                    .fetch_one(&mut database(&c).await)
                    .await
                    .unwrap();
            assert_eq!(sent, state, "{case} {age}");
            assert_eq!(driver.drive_posts().await.unwrap(), notices, "{case} {age}");
        }
        c.cleanup().await;
    }
}

/// The confirmation arrives after the hold ended and before the notice went
/// out: the chat is not told that the file may be missing.
#[tokio::test]
async fn a_file_confirmed_before_its_notice_went_out_is_not_named() {
    let c = Case::new(true).await;
    let scope = c.provision_whatsapp().await;
    let (peer, _, send) = sent_svg(&c, &scope).await;
    age_file(&c, 180).await;
    c.store.release_due_whatsapp_unknowns().await.unwrap();
    whatsapp(&c, &peer)
        .observe(&json_bytes(&json!({
            "schema_version": 1, "kind": "receipt", "receipt_id": "receipt:late",
            "scope": send["scope"], "session_epoch": send["session_epoch"],
            "send_id": send["send_id"], "attempt_id": send["attempt_id"],
            "observed_at_ms": "20",
            "result": {"state": "accepted", "provider_message_id": "provider:late"},
        })))
        .await
        .unwrap();
    let driver = binding(&c, send_scope(&scope));
    driver.drive_posts().await.unwrap();
    assert_eq!(sends(&c).await.len(), 1);
    // The post is done with, not waiting for the next pass.
    assert_eq!(driver.drive_posts().await.unwrap(), 0);
    c.cleanup().await;
}

/// WhatsApp confirms nothing any more: the notice about the file is not
/// followed by one about the notice.
#[tokio::test]
async fn an_unconfirmed_notice_makes_no_further_notice() {
    let c = Case::new(true).await;
    let scope = c.provision_whatsapp().await;
    let (peer, _, _) = sent_svg(&c, &scope).await;
    age_file(&c, 180).await;
    c.store.release_due_whatsapp_unknowns().await.unwrap();
    let driver = binding(&c, send_scope(&scope));
    assert_eq!(driver.drive_posts().await.unwrap(), 1);
    let notice: String = sqlx::query_scalar("SELECT send_id FROM whatsapp_sends WHERE sequence=2")
        .fetch_one(&mut database(&c).await)
        .await
        .unwrap();
    send_whatsapp(&whatsapp(&c, &peer), &notice, &mut Vec::new()).await;
    sql(
        &c,
        "UPDATE whatsapp_sends SET created_ms=0,updated_ms=unixepoch()*1000-60000
         WHERE sequence=2",
    )
    .await;
    c.store.release_due_whatsapp_unknowns().await.unwrap();
    let state: String = sqlx::query_scalar("SELECT state FROM whatsapp_sends WHERE sequence=2")
        .fetch_one(&mut database(&c).await)
        .await
        .unwrap();
    assert_eq!(state, "terminal_unknown");
    assert_eq!(driver.drive_posts().await.unwrap(), 0);
    assert_eq!(sends(&c).await.len(), 2);
    c.cleanup().await;
}

/// Whatever the leaf reported after it called WhatsApp Web, the file may have
/// arrived: the chat gets the name without a claim, once, when the hold ends.
#[tokio::test]
async fn an_unconfirmed_file_is_named_as_possibly_missing_in_its_own_chat() {
    for code in [
        "transport_unavailable",
        "transport_timeout",
        "provider_rejected",
    ] {
        let c = Case::new(true).await;
        let scope = c.provision_whatsapp().await;
        let (peer, _, send) = sent_svg(&c, &scope).await;
        whatsapp(&c, &peer)
            .observe(&failure(&send, code, "unknown"))
            .await
            .unwrap();
        // Nothing is said while the outcome is still open.
        c.store.release_due_whatsapp_unknowns().await.unwrap();
        let mut driver = binding(&c, send_scope(&scope));
        assert_eq!(driver.drive_posts().await.unwrap(), 0);
        age_file(&c, 900).await;
        for _ in 0..2 {
            c.store.release_due_whatsapp_unknowns().await.unwrap();
        }
        // A second chat of the same conversation neither sends nor takes it.
        for statement in [
            "INSERT INTO whatsapp_ingress_bindings(binding_id,account_id,chat_id,chat_kind,
                 owner_id,conversation_id,state,pending_limit)
             SELECT 'other-binding',account_id,'456@g.us',chat_kind,owner_id,conversation_id,state,
                 pending_limit FROM whatsapp_ingress_bindings",
            "INSERT INTO whatsapp_egress_bindings(binding_id,owner_id,conversation_id,
                 account_id,chat_id,chat_kind,generation,enabled)
             SELECT binding_id,owner_id,conversation_id,account_id,chat_id,chat_kind,
                 grant_generation,1 FROM whatsapp_ingress_bindings
             WHERE binding_id='other-binding'",
        ] {
            sql(&c, statement).await;
        }
        let own = driver.scope.clone();
        driver.scope.binding_id = "other-binding".into();
        driver.scope.chat_id = "456@g.us".into();
        let other = driver.drive_posts_report().await.unwrap();
        assert_eq!((other.taken, other.fenced), (0, false));
        assert_eq!(sends(&c).await.len(), 1);

        driver.scope = own;
        assert_eq!(driver.drive_posts().await.unwrap(), 1);
        assert_eq!(driver.drive_posts().await.unwrap(), 0);
        let queued = sends(&c).await;
        assert_eq!(queued.len(), 2);
        assert_eq!(
            queued[1].2,
            "May not have arrived on WhatsApp: chart.svg. It is in the Orkestr app."
        );
        c.cleanup().await;
    }
}
