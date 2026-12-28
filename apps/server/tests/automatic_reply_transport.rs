//! Real ordinary Store capabilities and fake owned Unix sockets; no registration.
#[path = "../src/runtime/automatic_reply_transport.rs"]
mod automatic_reply_transport;
#[path = "automatic_reply_transport/egress_answers.rs"]
mod egress_answers;
#[path = "automatic_reply_transport/egress_apply.rs"]
mod egress_apply;
#[path = "automatic_reply_transport/egress_observer_extras.rs"]
mod egress_observer_extras;
#[path = "automatic_reply_transport/egress_restart.rs"]
mod egress_restart;
#[path = "automatic_reply_transport/egress_rj.rs"]
mod egress_rj;
#[path = "automatic_reply_transport/egress_sources.rs"]
mod egress_sources;
#[path = "automatic_reply_transport/file_failures.rs"]
mod file_failures;
#[path = "automatic_reply_transport/fixture.rs"]
mod fixture;
#[path = "automatic_reply_transport/ingress_commands.rs"]
mod ingress_commands;
#[path = "automatic_reply_transport/table_files.rs"]
mod table_files;
use automatic_reply_transport::*;
use fixture::{Case, MEDIA};
use orkestr_v2_application::runtime::RuntimeStoreError;
use orkestr_v2_contracts::{AutomaticReplyHoldReason, AutomaticReplySendState, EventId};
use orkestr_v2_server::automatic_reply_transport::{FrozenReply as WhatsAppReply, ReplyTransport};
use orkestr_v2_store_sqlite::{whatsapp_egress::SenderPeer, Store};
use serde_json::{json, Value};
use sqlx::Connection;
use std::{
    io::{Read, Write},
    os::unix::net::UnixStream,
    time::Duration,
};
use uuid::Uuid;

async fn start(
    c: &Case,
    output: &[u8],
    socket: UnixStream,
) -> Result<ReplyStart, TransportFailure> {
    reserve_and_consume(
        &c.bound,
        &c.token,
        &c.producer,
        FrozenReply {
            input_id: c.input,
            request_key: "reply:1",
            output,
        },
        socket,
    )
    .await
}
fn pair() -> (UnixStream, UnixStream) {
    let (a, b) = UnixStream::pair().unwrap();
    b.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    (a, b)
}
fn eof(mut peer: UnixStream) -> Vec<u8> {
    let mut bytes = Vec::new();
    peer.read_to_end(&mut bytes).unwrap();
    bytes
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exact_frozen_bytes_once_and_full_write_stays_unknown() {
    let c = Case::new(true).await;
    let (socket, peer) = pair();
    let mut bytes = b"frozen synthetic reply".to_vec();
    let ReplyStart::Writing(mut writer) = start(&c, &bytes, socket).await.unwrap() else {
        panic!()
    };
    bytes.fill(b'x'); // no caller substitution after Core consumed the snapshot
    assert_eq!(
        writer.step(3).unwrap(),
        WriteProgress::Pending { written_bytes: 3 }
    );
    while writer.step(4).unwrap() != WriteProgress::ReadyToFinish {}
    let receipt = writer.finish().await.unwrap();
    assert_eq!(receipt.state, AutomaticReplySendState::DeliveryUnknown);
    assert_eq!(receipt.written_bytes, 22);
    assert_eq!(eof(peer), b"frozen synthetic reply");
    let (socket, peer) = pair();
    let ReplyStart::Replay(replay) = start(&c, b"frozen synthetic reply", socket).await.unwrap()
    else {
        panic!()
    };
    assert_eq!(replay, receipt);
    assert!(eof(peer).is_empty());
    c.cleanup().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn default_disabled_closes_without_native_bytes() {
    let c = Case::new(false).await;
    let (socket, peer) = pair();
    assert!(matches!(
        start(&c, b"synthetic", socket).await,
        Err(TransportFailure::Store(RuntimeStoreError::Fenced))
    ));
    assert!(eof(peer).is_empty());
    c.cleanup().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disable_hold_replacement_and_revoke_refuse_every_actual_suffix() {
    for mode in 0..4 {
        for prefix in [0, 3] {
            let c = Case::new(true).await;
            let (socket, peer) = pair();
            let ReplyStart::Writing(mut writer) =
                start(&c, b"synthetic reply", socket).await.unwrap()
            else {
                panic!()
            };
            if prefix > 0 {
                assert_eq!(
                    writer.step(prefix).unwrap(),
                    WriteProgress::Pending {
                        written_bytes: prefix
                    }
                );
            }
            match mode {
                0 => c.permission(false, 1, "disable").await,
                1 => c
                    .store
                    .hold_automatic_reply_input_authenticated(
                        &c.token,
                        &c.conversation,
                        c.input,
                        AutomaticReplyHoldReason::OperatorPreserved,
                    )
                    .await
                    .unwrap(),
                2 => {
                    c.bound
                        .bind_automatic_reply_route(
                            &c.token,
                            &c.conversation,
                            c.producer.route_id(),
                            "synthetic-other-account",
                            c.producer.route_generation(),
                        )
                        .await
                        .unwrap();
                }
                _ => c.store.revoke_session(&c.token).await.unwrap(),
            }
            assert!(matches!(writer.step(4), Err(TransportFailure::Store(_))));
            assert!(matches!(writer.step(4), Err(TransportFailure::Closed)));
            assert_eq!(eof(peer), b"synthetic reply"[..prefix]);
            assert!(writer.finish().await.is_err());
            c.cleanup().await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peer_failure_poisons_closes_and_cannot_reissue() {
    let c = Case::new(true).await;
    let (socket, peer) = pair();
    drop(peer);
    let ReplyStart::Writing(mut writer) = start(&c, b"synthetic", socket).await.unwrap() else {
        panic!()
    };
    let Err(TransportFailure::Socket(error)) = writer.step(4) else {
        panic!()
    };
    assert!(matches!(
        error.kind(),
        std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
    ));
    assert!(matches!(writer.step(4), Err(TransportFailure::Closed)));
    let (socket, peer) = pair();
    let ReplyStart::Replay(receipt) = start(&c, b"synthetic", socket).await.unwrap() else {
        panic!()
    };
    assert_eq!(receipt.state, AutomaticReplySendState::DeliveryUnknown);
    assert_eq!(receipt.written_bytes, 0);
    assert!(eof(peer).is_empty());
    c.cleanup().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_wouldblock_is_zero_known_bytes_then_resumes_exact_suffix() {
    let c = Case::new(true).await;
    let (mut socket, mut peer) = pair();
    socket.set_nonblocking(true).unwrap();
    // Fill only this synthetic endpoint before transferring it, to force EAGAIN.
    let filler = [b'z'; 4096];
    let mut filled = 0;
    loop {
        match socket.write(&filler) {
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
            other => panic!("unexpected fill {other:?}"),
        }
    }
    let ReplyStart::Writing(mut writer) = start(&c, b"synthetic", socket).await.unwrap() else {
        panic!()
    };
    assert_eq!(
        writer.step(4).unwrap(),
        WriteProgress::Pending { written_bytes: 0 }
    );
    let mut prior = vec![0; filled];
    peer.read_exact(&mut prior).unwrap();
    assert!(prior.iter().all(|b| *b == b'z'));
    assert_eq!(writer.step(16384).unwrap(), WriteProgress::ReadyToFinish);
    assert_eq!(writer.finish().await.unwrap().written_bytes, 9);
    assert_eq!(eof(peer), b"synthetic");
    c.cleanup().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn early_finish_and_drop_never_write_remaining_bytes() {
    for finish in [false, true] {
        let c = Case::new(true).await;
        let (socket, peer) = pair();
        let ReplyStart::Writing(mut writer) = start(&c, b"synthetic", socket).await.unwrap() else {
            panic!()
        };
        writer.step(2).unwrap();
        if finish {
            assert!(writer.finish().await.is_err());
        } else {
            drop(writer);
        }
        assert_eq!(eof(peer), b"sy");
        let (socket, peer) = pair();
        assert!(matches!(
            start(&c, b"synthetic", socket).await.unwrap(),
            ReplyStart::Replay(_)
        ));
        assert!(eof(peer).is_empty());
        c.cleanup().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_bytes_then_disabled_finish_stays_unknown_without_reissue() {
    let c = Case::new(true).await;
    let (socket, peer) = pair();
    let ReplyStart::Writing(mut writer) = start(&c, b"synthetic", socket).await.unwrap() else {
        panic!()
    };
    assert_eq!(writer.step(16384).unwrap(), WriteProgress::ReadyToFinish);
    c.permission(false, 1, "disable").await;
    assert!(matches!(
        writer.finish().await,
        Err(TransportFailure::Store(_))
    ));
    assert_eq!(eof(peer), b"synthetic");
    c.permission(true, 2, "enable-again").await;
    let (socket, peer) = pair();
    let ReplyStart::Replay(receipt) = start(&c, b"synthetic", socket).await.unwrap() else {
        panic!()
    };
    assert_eq!(receipt.state, AutomaticReplySendState::DeliveryUnknown);
    assert_eq!(receipt.written_bytes, 9);
    assert!(eof(peer).is_empty());
    c.cleanup().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_step_limit_is_terminal_without_any_write() {
    for limit in [0, 16385] {
        let c = Case::new(true).await;
        let (socket, peer) = pair();
        let ReplyStart::Writing(mut writer) = start(&c, b"synthetic", socket).await.unwrap() else {
            panic!()
        };
        assert!(matches!(
            writer.step(limit),
            Err(TransportFailure::Store(RuntimeStoreError::InvalidInput))
        ));
        assert!(matches!(writer.step(1), Err(TransportFailure::Closed)));
        assert!(eof(peer).is_empty());
        c.cleanup().await;
    }
}

fn whatsapp<'a>(c: &'a Case, peer: &SenderPeer) -> ReplyTransport<'a> {
    ReplyTransport::new(
        &c.store,
        &c.bound,
        &c.producer,
        &c.token,
        peer.clone(),
        &c.root,
    )
}

async fn ready(transport: &ReplyTransport<'_>, peer: &SenderPeer, sequence: u32) {
    let report = json!({
        "schema_version": 1, "kind": "session", "state": "ready", "observed_at_ms": "10",
        "account_id": peer.account_id, "session_epoch": peer.epoch.to_string(),
        "sequence": sequence.to_string(),
    });
    transport.observe(&json_bytes(&report)).await.unwrap();
}

fn json_bytes(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap()
}

fn unpack_frame(bytes: &[u8]) -> (Value, &[u8]) {
    let json_len = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
    let binary_len = u32::from_be_bytes(bytes[4..8].try_into().unwrap()) as usize;
    let (json, binary) = bytes[8..].split_at(json_len);
    assert_eq!(binary.len(), binary_len);
    (serde_json::from_slice(json).unwrap(), binary)
}

async fn send_whatsapp(
    transport: &ReplyTransport<'_>,
    id: &str,
    writes: &mut Vec<Vec<u8>>,
) -> Value {
    transport
        .send(id, |bytes| {
            writes.push(bytes.to_vec());
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    let (send, binary) = unpack_frame(writes.last().unwrap());
    assert!(binary.is_empty());
    assert_eq!(send["kind"], "send");
    assert_eq!(send["send_id"], id);
    send
}

fn read_request(send: &Value) -> Value {
    json!({
        "kind": "request", "id": Uuid::new_v4(), "method": "read_attachment",
        "value": {
            "scope": send["scope"], "session_epoch": send["session_epoch"],
            "attempt_id": send["attempt_id"], "attachment": send["action"]["attachment"],
        },
    })
}

async fn assert_read_fenced(transport: &ReplyTransport<'_>, request: &Value) {
    assert!(matches!(
        transport
            .read_attachment(&json_bytes(request), |_| panic!(
                "unexpected attachment write"
            ))
            .await,
        Err(RuntimeStoreError::Fenced)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn whatsapp_attachment_release_allows_another_writer_and_stops_after_receipt() {
    let c = Case::new(true).await;
    let scope = c.provision_whatsapp().await;
    let text = c.export_attachment().await;
    let reply = WhatsAppReply {
        owner: &c.owner,
        conversation: &c.conversation,
        scope: &scope,
        input_id: c.input,
        effect: &EventId(Uuid::new_v4()),
        text: &text,
    };
    let peer = c.install_peer().await;
    let transport = whatsapp(&c, &peer);
    ready(&transport, &peer, 1).await;
    let ids = transport.queue(&reply).await.unwrap();
    assert_eq!(ids.len(), 1);
    let mut writes = Vec::new();
    let send = send_whatsapp(&transport, &ids[0], &mut writes).await;
    let request = read_request(&send);
    let mut other_chat = request.clone();
    other_chat["value"]["scope"]["chat_id"] = json!("456@g.us");
    assert_read_fenced(&transport, &other_chat).await;

    transport
        .read_attachment(&json_bytes(&request), |bytes| {
            // This session report needs its own Store writer transaction.
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(async {
                    tokio::time::timeout(Duration::from_secs(2), ready(&transport, &peer, 2))
                        .await
                        .expect("attachment writer held the Store lock");
                });
            });
            let (response, binary) = unpack_frame(bytes);
            assert_eq!(
                response,
                json!({
                    "kind": "response", "id": request["id"], "ok": true,
                    "value": send["action"]["attachment"]["content_ref"],
                })
            );
            assert_eq!(binary, MEDIA);
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();

    let receipt = json!({
        "schema_version": 1, "kind": "receipt", "receipt_id": "receipt:fixture",
        "scope": send["scope"], "session_epoch": send["session_epoch"],
        "send_id": send["send_id"], "attempt_id": send["attempt_id"], "observed_at_ms": "20",
        "result": { "state": "accepted", "provider_message_id": "provider:fixture" },
    });
    transport.observe(&json_bytes(&receipt)).await.unwrap();
    assert_read_fenced(&transport, &request).await;
    transport.disconnected().await.unwrap();

    let replacement = c.install_peer().await;
    let current = whatsapp(&c, &replacement);
    ready(&current, &replacement, 1).await;
    assert_eq!(current.queue(&reply).await.unwrap(), ids);
    assert!(matches!(
        current
            .send(&ids[0], |_| panic!("unexpected second send"))
            .await,
        Err(RuntimeStoreError::Fenced)
    ));
    assert_eq!(
        transport.observe(&json_bytes(&receipt)).await,
        Err(RuntimeStoreError::Fenced)
    );
    assert_eq!(writes.len(), 1);
    c.cleanup().await;
}

#[tokio::test]
async fn whatsapp_unknown_cannot_replay_or_release_media_after_restart() {
    let mut c = Case::new(true).await;
    let scope = c.provision_whatsapp().await;
    let text = c.export_attachment().await;
    let effect = EventId(Uuid::new_v4());
    let peer = c.install_peer().await;
    let transport = whatsapp(&c, &peer);
    ready(&transport, &peer, 1).await;
    let ids = transport
        .queue(&WhatsAppReply {
            owner: &c.owner,
            conversation: &c.conversation,
            scope: &scope,
            input_id: c.input,
            effect: &effect,
            text: &text,
        })
        .await
        .unwrap();
    assert_eq!(ids.len(), 1);
    let mut writes = Vec::new();
    let send = send_whatsapp(&transport, &ids[0], &mut writes).await;
    let mut request = read_request(&send);
    let mut refusal = json!({
        "schema_version": 1, "kind": "failure", "account_id": peer.account_id,
        "session_epoch": send["session_epoch"], "observed_at_ms": "20", "code": "transport_timeout",
        "failed": {
            "operation": "send", "scope": send["scope"], "send_id": send["send_id"],
            "attempt_id": send["attempt_id"], "dispatch": "confirmed_not_sent",
        },
    });
    transport.observe(&json_bytes(&refusal)).await.unwrap();
    refusal["observed_at_ms"] = json!("30");
    refusal["failed"]["dispatch"] = json!("not_attempted");
    assert_eq!(
        transport.observe(&json_bytes(&refusal)).await,
        Err(RuntimeStoreError::Conflict)
    );
    assert_read_fenced(&transport, &request).await;

    c.store.close().await;
    let reopened = Store::open(&c.root.join("core.sqlite3")).await.unwrap();
    c.bound = c.bound.reattach_supervisor(&reopened).await.unwrap();
    c.store = reopened;
    let retired = whatsapp(&c, &peer);
    retired.disconnected().await.unwrap();
    let replacement = c.install_peer().await;
    let current = whatsapp(&c, &replacement);
    ready(&current, &replacement, 1).await;
    assert_eq!(
        retired.observe(&json_bytes(&refusal)).await,
        Err(RuntimeStoreError::Fenced)
    );
    assert_eq!(
        current.observe(&json_bytes(&refusal)).await,
        Err(RuntimeStoreError::Fenced)
    );
    assert_read_fenced(&retired, &request).await;
    assert_read_fenced(&current, &request).await;
    let epoch = json!(replacement.epoch.to_string());
    refusal["session_epoch"] = epoch.clone();
    request["value"]["session_epoch"] = epoch;
    assert_eq!(
        current.observe(&json_bytes(&refusal)).await,
        Err(RuntimeStoreError::Fenced)
    );
    assert_read_fenced(&current, &request).await;

    let replay_input = c
        .bound
        .register_automatic_reply_input(&c.token, &c.producer, Uuid::new_v4(), "synthetic-replay")
        .await
        .unwrap()
        .input_id;
    let replayed = current
        .queue(&WhatsAppReply {
            owner: &c.owner,
            conversation: &c.conversation,
            scope: &scope,
            input_id: replay_input,
            effect: &effect,
            text: &text,
        })
        .await
        .unwrap();
    assert_eq!(replayed, ids);
    assert!(matches!(
        current
            .send(&ids[0], |_| panic!("unexpected second send"))
            .await,
        Err(RuntimeStoreError::Fenced)
    ));
    assert_eq!(writes.len(), 1);
    c.cleanup().await;
}

#[tokio::test]
async fn terminal_file_failure_queues_one_not_sent_line() {
    let c = Case::new(true).await;
    let scope = c.provision_whatsapp().await;
    let text = c.export_attachment().await;
    let peer = c.install_peer().await;
    let transport = whatsapp(&c, &peer);
    ready(&transport, &peer, 1).await;
    let ids = transport
        .queue(&WhatsAppReply {
            owner: &c.owner,
            conversation: &c.conversation,
            scope: &scope,
            input_id: c.input,
            effect: &EventId(Uuid::new_v4()),
            text: &text,
        })
        .await
        .unwrap();
    let mut writes = Vec::new();
    let send = send_whatsapp(&transport, &ids[0], &mut writes).await;
    let refusal = json!({
        "schema_version": 1, "kind": "failure", "account_id": peer.account_id,
        "session_epoch": send["session_epoch"], "observed_at_ms": "20",
        "code": "invalid_attachment",
        "failed": {
            "operation": "send", "scope": send["scope"], "send_id": send["send_id"],
            "attempt_id": send["attempt_id"], "dispatch": "not_attempted",
        },
    });
    let wire = json_bytes(&refusal);
    // Nothing runs after the report: a crash cannot lose the line.
    transport.observe(&wire).await.unwrap();
    transport.observe(&wire).await.unwrap();
    let driver = egress_sources::binding(&c, egress_sources::send_scope(&scope));
    assert_eq!(driver.drive_posts().await.unwrap(), 1);
    assert_eq!(driver.drive_posts().await.unwrap(), 0);
    let mut db = sqlx::SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new().filename(c.root.join("core.sqlite3")),
    )
    .await
    .unwrap();
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT json_extract(action_json,'$.text') FROM whatsapp_sends
         WHERE sequence>1",
    )
    .fetch_all(&mut db)
    .await
    .unwrap();
    assert_eq!(
        rows,
        ["Not sent on WhatsApp: fixture.txt (could not be sent). It is in the Orkestr app."]
    );
    db.close().await.unwrap();
    c.cleanup().await;
}

#[tokio::test]
async fn pre_send_admission_withdraws_work_after_its_approval_is_missing() {
    use orkestr_v2_server::whatsapp_egress::{kinds, producer};
    use orkestr_v2_store_sqlite::whatsapp_egress::SendScope;

    let c = Case::new(true).await;
    let scope = c.provision_whatsapp().await;
    let scope = SendScope {
        binding_id: scope.binding_id.into(),
        account_id: scope.account_id.into(),
        chat_id: scope.chat_id.into(),
        chat_kind: "group".into(),
    };
    let peer = c.install_peer().await;
    let transport = whatsapp(&c, &peer);
    ready(&transport, &peer, 1).await;
    let output = producer::Output {
        kind: kinds::kind("work_notice").unwrap(),
        export_id: Uuid::new_v4(),
        parts: vec!["synthetic work update".into()],
        quote: None,
        document: None,
    };
    let sends = producer::enqueue(&c.bound, &c.token, &c.producer, &scope, &output)
        .await
        .unwrap();
    assert!(matches!(
        transport
            .send(&sends[0], |_| panic!("withdrawn work was written"))
            .await,
        Err(RuntimeStoreError::Fenced)
    ));
    let rows = c
        .bound
        .whatsapp_egress_outputs(
            &c.token,
            &c.producer,
            &scope,
            &[output.effect(&output.export_id.to_string())],
        )
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, "refused");
    assert!(!rows[0].attempted);
    c.cleanup().await;
}

#[tokio::test]
async fn an_attempt_reserved_but_never_written_retries_under_a_new_attempt() {
    let c = Case::new(true).await;
    let scope = c.provision_whatsapp().await;
    let reply = WhatsAppReply {
        owner: &c.owner,
        conversation: &c.conversation,
        scope: &scope,
        input_id: c.input,
        effect: &EventId(Uuid::new_v4()),
        text: "never written",
    };
    let peer = c.install_peer().await;
    let transport = whatsapp(&c, &peer);
    ready(&transport, &peer, 1).await;
    let ids = transport.queue(&reply).await.unwrap();
    // The attempt is committed, then the second Store step fails before any write.
    let pending = c
        .bound
        .begin_whatsapp_attempt(&c.token, &c.producer, &peer, &ids[0], None)
        .await
        .unwrap();
    let first_attempt = pending.dispatch().attempt_id.clone();
    assert!(
        transport
            .release_unwritten(&pending.dispatch().scope, &ids[0], &first_attempt)
            .await
    );
    drop(pending);
    // It waits to retry instead of staying in flight on the live connection.
    // Core counts whole seconds, so its own first wait can be over at once:
    // the test sets the due time itself.
    let mut db = sqlx::SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new().filename(c.root.join("core.sqlite3")),
    )
    .await
    .unwrap();
    let set_due = "UPDATE whatsapp_sends SET retry_at_ms=? WHERE send_id=? AND state='retry_wait'";
    let later = sqlx::query(set_due)
        .bind(i64::MAX)
        .bind(&ids[0])
        .execute(&mut db)
        .await
        .unwrap();
    assert_eq!(later.rows_affected(), 1);
    assert!(matches!(
        transport
            .send(&ids[0], |_| panic!("written before the retry was due"))
            .await,
        Err(RuntimeStoreError::Fenced)
    ));
    let due = sqlx::query(set_due)
        .bind(0)
        .bind(&ids[0])
        .execute(&mut db)
        .await
        .unwrap();
    assert_eq!(due.rows_affected(), 1);
    db.close().await.unwrap();
    let mut writes = Vec::new();
    let send = send_whatsapp(&transport, &ids[0], &mut writes).await;
    assert_ne!(send["attempt_id"], json!(first_attempt));
    assert_eq!(writes.len(), 1);
    c.cleanup().await;
}

#[tokio::test]
async fn send_retries_under_a_new_attempt_when_transmit_fails_before_any_write() {
    let c = Case::new(true).await;
    let scope = c.provision_whatsapp().await;
    let reply = WhatsAppReply {
        owner: &c.owner,
        conversation: &c.conversation,
        scope: &scope,
        input_id: c.input,
        effect: &EventId(Uuid::new_v4()),
        text: "fails before the write",
    };
    let peer = c.install_peer().await;
    let transport = whatsapp(&c, &peer);
    ready(&transport, &peer, 1).await;
    let ids = transport.queue(&reply).await.unwrap();
    // Fault injection: once the first attempt is committed, the send row leaves
    // `in_flight` before `transmit_whatsapp` takes its authority check, so it
    // fails before the write closure can run. Later attempts are untouched.
    let mut db = sqlx::SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new().filename(c.root.join("core.sqlite3")),
    )
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER fail_first_transmit AFTER UPDATE OF state ON whatsapp_sends
         WHEN NEW.state='in_flight'
           AND (SELECT count(*) FROM whatsapp_send_attempts WHERE send_id=NEW.send_id)=1
         BEGIN UPDATE whatsapp_sends SET state='queued' WHERE send_id=NEW.send_id; END",
    )
    .execute(&mut db)
    .await
    .unwrap();
    // First call: the transmit step fails before the closure; nothing is written.
    let mut first_writes = 0;
    let first = transport
        .send(&ids[0], |_| {
            first_writes += 1;
            Ok(())
        })
        .await;
    assert!(
        matches!(first, Err(RuntimeStoreError::Fenced)),
        "the unwritten attempt is surfaced as a retryable error"
    );
    assert_eq!(first_writes, 0);
    let attempts: Vec<(String, String)> = sqlx::query_as(
        "SELECT attempt_id,state FROM whatsapp_send_attempts WHERE send_id=? ORDER BY attempt_number",
    )
    .bind(&ids[0])
    .fetch_all(&mut db)
    .await
    .unwrap();
    assert_eq!(attempts.len(), 1);
    assert_ne!(
        attempts[0].1, "in_flight",
        "the unwritten attempt must not stay in flight"
    );
    let first_attempt = attempts[0].0.clone();
    // The retry waits for its backoff, then runs under a new attempt and writes once.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let mut writes = Vec::new();
    let send = send_whatsapp(&transport, &ids[0], &mut writes).await;
    assert_ne!(send["attempt_id"], json!(first_attempt));
    assert_eq!(writes.len(), 1);
    db.close().await.unwrap();
    c.cleanup().await;
}

#[tokio::test]
async fn a_write_that_ran_is_never_retried_and_ends_terminal_unknown() {
    let c = Case::new(true).await;
    let scope = c.provision_whatsapp().await;
    let reply = WhatsAppReply {
        owner: &c.owner,
        conversation: &c.conversation,
        scope: &scope,
        input_id: c.input,
        effect: &EventId(Uuid::new_v4()),
        text: "written then failed",
    };
    let peer = c.install_peer().await;
    let transport = whatsapp(&c, &peer);
    ready(&transport, &peer, 1).await;
    let ids = transport.queue(&reply).await.unwrap();
    // The write closure runs (the leaf observes the bytes) and then reports a
    // failure: whether the frame arrived is unknown, so it must never be retried.
    let mut writes = Vec::new();
    let first = transport
        .send(&ids[0], |bytes| {
            writes.push(bytes.to_vec());
            Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
        })
        .await;
    assert!(matches!(first, Ok(Err(_))), "the failed write is surfaced");
    assert_eq!(writes.len(), 1);
    // Even after the backoff a retry would have been due, nothing is redispatched.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(matches!(
        transport
            .send(&ids[0], |_| panic!("a written attempt was retried"))
            .await,
        Err(RuntimeStoreError::Fenced)
    ));
    // The dropped link settles the attempt as unknown; a new connection still
    // cannot send it again.
    transport.disconnected().await.unwrap();
    let replacement = c.install_peer().await;
    let current = whatsapp(&c, &replacement);
    ready(&current, &replacement, 1).await;
    assert!(matches!(
        current
            .send(&ids[0], |_| panic!("a written attempt was retried"))
            .await,
        Err(RuntimeStoreError::Fenced)
    ));
    let mut db = sqlx::SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new().filename(c.root.join("core.sqlite3")),
    )
    .await
    .unwrap();
    let attempts: Vec<(String,)> =
        sqlx::query_as("SELECT state FROM whatsapp_send_attempts WHERE send_id=?")
            .bind(&ids[0])
            .fetch_all(&mut db)
            .await
            .unwrap();
    assert_eq!(attempts.len(), 1, "no second attempt was reserved");
    let (state,): (String,) = sqlx::query_as("SELECT state FROM whatsapp_sends WHERE send_id=?")
        .bind(&ids[0])
        .fetch_one(&mut db)
        .await
        .unwrap();
    assert_eq!(state, "terminal_unknown");
    assert_eq!(writes.len(), 1);
    db.close().await.unwrap();
    c.cleanup().await;
}
