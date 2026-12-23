//! SVG reply files on the wire, and the line for a file WhatsApp did not take.
use super::egress_sources::{binding, send_scope, sends};
use super::*;
use orkestr_v2_server::whatsapp_egress::reply_files::{not_sent_line, SEND_FAILED};
use orkestr_v2_store_sqlite::whatsapp_egress::SendScope;
use sha2::{Digest, Sha256};

const SVG: &[u8] = b"<svg>unparsed bytes</svg>";
const GENERIC: &str =
    "fixture: WhatsApp could not confirm one earlier reply. Later replies can continue.";

async fn sql(c: &Case, statement: &str) {
    let mut db = sqlx::SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new().filename(c.root.join("core.sqlite3")),
    )
    .await
    .unwrap();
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
    assert_eq!(
        sends(&c).await.pop().unwrap().2,
        not_sent_line("chart.svg", SEND_FAILED)
    );
    c.cleanup().await;
}

/// The wait for an unconfirmed send ends: the chat gets one more message.
async fn released_line(c: &Case, scope: SendScope) -> String {
    sql(
        c,
        "UPDATE whatsapp_sends SET created_ms=0,updated_ms=unixepoch()*1000-900000",
    )
    .await;
    for _ in 0..2 {
        c.store.release_due_whatsapp_unknowns().await.unwrap();
    }
    let driver = binding(c, scope);
    assert_eq!(driver.drive_posts().await.unwrap(), 1);
    assert_eq!(driver.drive_posts().await.unwrap(), 0);
    let queued = sends(c).await;
    assert_eq!(queued.len(), 2);
    queued[1].2.clone()
}

#[tokio::test]
async fn a_failed_upload_ends_in_the_plain_not_sent_line() {
    for code in ["transport_unavailable", "provider_rejected"] {
        let c = Case::new(true).await;
        let scope = c.provision_whatsapp().await;
        let (peer, _, send) = sent_svg(&c, &scope).await;
        whatsapp(&c, &peer)
            .observe(&failure(&send, code, "unknown"))
            .await
            .unwrap();
        // Nothing is claimed while the outcome is still open.
        c.store.release_due_whatsapp_unknowns().await.unwrap();
        assert_eq!(sends(&c).await.len(), 1);
        assert_eq!(
            released_line(&c, send_scope(&scope)).await,
            "Not sent on WhatsApp: chart.svg (could not be sent). It is in the Orkestr app."
        );
        c.cleanup().await;
    }
}

#[tokio::test]
async fn a_file_that_may_have_arrived_is_not_named_as_unsent() {
    for case in ["timeout", "unmatched_ack", "lost_session"] {
        let c = Case::new(true).await;
        let scope = c.provision_whatsapp().await;
        let (peer, _, send) = sent_svg(&c, &scope).await;
        let transport = whatsapp(&c, &peer);
        let code = match case {
            "timeout" => "transport_timeout",
            _ => "transport_unavailable",
        };
        transport
            .observe(&failure(&send, code, "unknown"))
            .await
            .unwrap();
        match case {
            "unmatched_ack" => transport
                .observe(&json_bytes(&json!({
                    "kind": "provider_ack", "account_id": peer.account_id,
                    "chat_id": send["scope"]["chat_id"], "session_epoch": send["session_epoch"],
                    "provider_message_id": "provider:unmatched", "observed_at_ms": "30", "ack": 1,
                })))
                .await
                .unwrap(),
            "lost_session" => {
                transport.disconnected().await.unwrap();
                let replacement = c.install_peer().await;
                ready(&whatsapp(&c, &replacement), &replacement, 1).await;
            }
            _ => {}
        }
        assert_eq!(
            released_line(&c, send_scope(&scope)).await,
            GENERIC,
            "{case}"
        );
        c.cleanup().await;
    }
}
