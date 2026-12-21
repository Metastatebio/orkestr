//! The egress runtime over the real route selector and mutual-TLS listener,
//! with a fake leaf on the socket. The cut's permission grant, policy
//! enrollment and export cut are written directly here; the switch writes
//! them in production.
use super::*;
use crate::whatsapp::leaf_link::LeafHandle;
use crate::whatsapp::listener::tests::{call, Pki};
use crate::whatsapp::route::{EgressOptions, WhatsAppRoute, ROUTE_FORMAT};
use orkestr_v2_store_sqlite::whatsapp_egress::{
    enroll_whatsapp_egress_policy_in, open_whatsapp_export_cut_in, EgressSettings, ExportBody,
    ExportCohort, ExportGroup, ExportKey, ExportSource, ReplyPart, SendScope,
};
use serde_json::{json, Value};
use sqlx::{sqlite::SqliteConnectOptions, Connection, SqliteConnection};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

const ACCOUNT: &str = "fixture-sender";
const CHAT: &str = "fixture-group@g.us";
const BINDING: &str = "fixture-binding";
const CUT: i64 = 7;

type Leaf = tokio_rustls::client::TlsStream<tokio::net::UnixStream>;

struct Harness {
    pki: Pki,
    store: Store,
    token: String,
}

fn scope() -> SendScope {
    SendScope {
        binding_id: BINDING.into(),
        account_id: ACCOUNT.into(),
        chat_id: CHAT.into(),
        chat_kind: "group".into(),
    }
}

impl Harness {
    async fn new() -> Self {
        let pki = Pki::new();
        let store = Store::open(&pki.path("core.sqlite3")).await.unwrap();
        let conversation = store
            .setup("synthetic-owner", "synthetic-hash")
            .await
            .unwrap();
        let (owner, _) = store.credentials("synthetic-owner").await.unwrap().unwrap();
        let token = "ab".repeat(32);
        store.save_session(&token, &owner).await.unwrap();
        let manifest = json!({
            "format": "orkestr-whatsapp-route-manifest-v1",
            "account_id": ACCOUNT,
            "peer_id": pki.fingerprint("leaf"),
            "owner_id": owner.to_string(),
            "bindings": [{
                "binding_id": BINDING, "chat_id": CHAT, "chat_kind": "group",
                "conversation_id": conversation.to_string(), "pending_limit": 8,
                "attachments_enabled": true,
                "aliases": [{"sender_id":"owner@c.us","participant_id":"owner","role":"owner","label":"Owner"}]
            }]
        });
        std::fs::write(pki.path("manifest.json"), manifest.to_string()).unwrap();
        let harness = Self { pki, store, token };
        harness.select("core");
        harness
    }

    fn select(&self, mode: &str) {
        let config = json!({
            "format": ROUTE_FORMAT,
            "mode": mode,
            "manifest": self.pki.path("manifest.json"),
            "listener": {
                "socket": self.pki.path("leaf.sock"),
                "certificate_chain": self.pki.path("core.pem"),
                "private_key": self.pki.path("core.key"),
                "client_ca": self.pki.path("leaf-ca.pem"),
            }
        });
        std::fs::write(self.pki.path("route.json"), config.to_string()).unwrap();
    }

    async fn start(&self) -> WhatsAppRoute {
        WhatsAppRoute::start_with_egress(
            self.store.clone(),
            &self.pki.path("route.json"),
            LeafHandle::default(),
            EgressOptions {
                credential: Some(EgressCredential::Token(self.token.clone())),
                export_root: self.pki.path("exports"),
            },
        )
        .await
    }

    async fn db(&self) -> SqliteConnection {
        SqliteConnection::connect_with(
            &SqliteConnectOptions::new().filename(self.pki.path("core.sqlite3")),
        )
        .await
        .unwrap()
    }

    /// Stand-in for the cut's grant: enable the binding's egress route under
    /// the handover's fence.
    async fn grant(&self, route: &WhatsAppRoute, authority: &EgressAuthority) {
        let fence = route.egress().unwrap().shared().fence().to_owned();
        authority
            .store()
            .grant_whatsapp_egress_route(
                authority.credential(),
                authority.producer(BINDING).unwrap(),
                &fence,
            )
            .await
            .unwrap();
    }

    /// Stand-in for the switch: the reviewed policy and the export cut.
    async fn enroll_policy_and_cut(&self) {
        let mut db = self.db().await;
        let mut tx = db.begin().await.unwrap();
        let generation: i64 = sqlx::query_scalar(
            "SELECT grant_generation FROM whatsapp_ingress_bindings WHERE binding_id=?",
        )
        .bind(BINDING)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        let mut settings = EgressSettings::default();
        settings.presentation.reply_prefix = Some("fixture:".into());
        enroll_whatsapp_egress_policy_in(&mut tx, &scope(), generation, &settings, &"a".repeat(64))
            .await
            .unwrap();
        open_whatsapp_export_cut_in(
            &mut tx,
            ACCOUNT,
            CUT,
            &"b".repeat(64),
            &[ExportCohort {
                route: scope(),
                legacy_thread: "fixture-thread".into(),
                producer_starts: [
                    ("legacy_outbox".into(), 0),
                    ("legacy_rediscovery".into(), 0),
                    ("reply".into(), 0),
                ]
                .into(),
            }],
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    /// One planned single-part reply under the cut.
    async fn queue_planned(&self, authority: &EgressAuthority, cursor: i64, text: &str) -> String {
        let producer = authority.producer(BINDING).unwrap();
        let export = format!("export-{cursor}");
        let input = authority
            .store()
            .register_automatic_reply_input(
                authority.credential(),
                producer,
                Uuid::from_u128(0x5eed),
                &export,
            )
            .await
            .unwrap()
            .input_id;
        let source = ExportSource {
            key: ExportKey {
                binding_id: BINDING.into(),
                producer: "reply".into(),
                export_id: export.clone(),
            },
            cut_generation: CUT,
            parent_public_message_id: format!("parent-{cursor}"),
            source_id: format!("source-{cursor}"),
            source_revision: 1,
            source_cursor: cursor,
            adoption_ref: None,
        };
        let action = json!({"type":"message","text":text}).to_string();
        let ids = authority
            .store()
            .queue_whatsapp_export(
                authority.credential(),
                producer,
                &scope(),
                &source,
                input,
                |_| {
                    Ok(ExportBody::Output(vec![ExportGroup {
                        input,
                        effect_id: export.clone(),
                        parts: vec![ReplyPart {
                            action_json: action,
                            file: None,
                        }],
                    }]))
                },
            )
            .await
            .unwrap();
        ids.into_iter().next().unwrap()
    }

    async fn sends(&self) -> BTreeMap<String, i64> {
        self.store
            .whatsapp_route_report(ACCOUNT)
            .await
            .unwrap()
            .sends
    }

    /// A leaf session that reported readiness.
    async fn connect(&self) -> (Leaf, Value) {
        let mut leaf = self
            .pki
            .connect(&self.pki.path("leaf.sock"), Some("leaf"))
            .await
            .unwrap();
        let grant = call(
            &mut leaf,
            "grant_session",
            json!({"account_id": ACCOUNT}),
            &[],
        )
        .await
        .unwrap();
        assert_eq!(grant["ok"], true, "{grant}");
        let epoch = grant["value"]["session_epoch"].clone();
        report(
            &mut leaf,
            json!({"schema_version":1,"kind":"session","account_id":ACCOUNT,
                   "session_epoch":epoch,"sequence":"1","observed_at_ms":"1","state":"ready"}),
        )
        .await;
        (leaf, epoch)
    }
}

async fn wait_authority(route: &WhatsAppRoute) -> Arc<EgressAuthority> {
    let shared = route.egress().expect("egress runtime").shared().clone();
    tokio::time::timeout(Duration::from_secs(10), async move {
        loop {
            if let Some(authority) = shared.authority() {
                return authority;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("egress authority")
}

async fn report(leaf: &mut Leaf, value: Value) {
    let bytes = serde_json::to_vec(&value).unwrap();
    leaf.write_u32(bytes.len() as u32).await.unwrap();
    leaf.write_u32(0).await.unwrap();
    leaf.write_all(&bytes).await.unwrap();
    leaf.flush().await.unwrap();
}

async fn read_frame(leaf: &mut Leaf) -> std::io::Result<Value> {
    let size = leaf.read_u32().await? as usize;
    assert_eq!(leaf.read_u32().await?, 0);
    let mut body = vec![0; size];
    leaf.read_exact(&mut body).await?;
    Ok(serde_json::from_slice(&body).unwrap())
}

async fn next_send(leaf: &mut Leaf) -> Value {
    let frame = tokio::time::timeout(Duration::from_secs(10), read_frame(leaf))
        .await
        .expect("a send frame")
        .unwrap();
    assert_eq!(frame["kind"], "send", "{frame}");
    frame
}

async fn quiet(leaf: &mut Leaf, millis: u64) {
    if let Ok(frame) = tokio::time::timeout(Duration::from_millis(millis), read_frame(leaf)).await {
        panic!("unexpected frame {frame:?}");
    }
}

fn accepted(send: &Value, provider: &str) -> Value {
    json!({"schema_version":1,"kind":"receipt","scope":send["scope"],
           "session_epoch":send["session_epoch"],"send_id":send["send_id"],
           "attempt_id":send["attempt_id"],"receipt_id":format!("receipt-{provider}"),
           "observed_at_ms":"10","result":{"state":"accepted","provider_message_id":provider}})
}

async fn until(harness: &Harness, state: &str, count: i64) {
    let reached = tokio::time::timeout(Duration::from_secs(10), async {
        while harness.sends().await.get(state).copied().unwrap_or(0) != count {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    if reached.is_err() {
        panic!("{state}={count} not reached: {:?}", harness.sends().await);
    }
}

#[test]
fn runtime_blockers_keep_the_switched_layout_gated() {
    assert!(!RUNTIME_BLOCKERS.is_empty());
    assert_eq!(
        crate::whatsapp_egress_blocker_count(),
        crate::whatsapp::egress::kinds::switch_blockers().count() + RUNTIME_BLOCKERS.len()
    );
}

#[tokio::test]
async fn planned_sends_dispatch_in_order_and_settle_by_receipt() {
    let h = Harness::new().await;
    let route = h.start().await;
    let authority = wait_authority(&route).await;
    h.grant(&route, &authority).await;
    h.enroll_policy_and_cut().await;
    let first = h.queue_planned(&authority, 1, "first").await;
    let second = h.queue_planned(&authority, 2, "second").await;
    let (mut leaf, epoch) = h.connect().await;

    let send = next_send(&mut leaf).await;
    assert_eq!(
        (send["send_id"].as_str(), &send["session_epoch"]),
        (Some(first.as_str()), &epoch)
    );
    assert_eq!(send["action"]["text"], "first");
    assert_eq!(send["scope"]["binding_id"], BINDING);
    // The second part waits for the first one's outcome.
    quiet(&mut leaf, 800).await;
    report(&mut leaf, accepted(&send, "true_fixture_P1")).await;
    let next = next_send(&mut leaf).await;
    assert_eq!(next["send_id"].as_str(), Some(second.as_str()));
    report(&mut leaf, accepted(&next, "true_fixture_P2")).await;
    until(&h, "accepted", 2).await;
    quiet(&mut leaf, 800).await;
    drop(leaf);
    route.shutdown().await;
}

#[tokio::test]
async fn a_retryable_refusal_retries_the_same_send_under_a_new_attempt() {
    let h = Harness::new().await;
    let route = h.start().await;
    let authority = wait_authority(&route).await;
    h.grant(&route, &authority).await;
    h.enroll_policy_and_cut().await;
    let id = h.queue_planned(&authority, 1, "retry me").await;
    let (mut leaf, _) = h.connect().await;
    let send = next_send(&mut leaf).await;
    report(
        &mut leaf,
        json!({"schema_version":1,"kind":"failure","account_id":ACCOUNT,
               "session_epoch":send["session_epoch"],"observed_at_ms":"11",
               "code":"session_unavailable",
               "failed":{"operation":"send","scope":send["scope"],"send_id":send["send_id"],
                         "attempt_id":send["attempt_id"],"dispatch":"not_attempted"}}),
    )
    .await;
    let retry = next_send(&mut leaf).await;
    assert_eq!(retry["send_id"].as_str(), Some(id.as_str()));
    assert_ne!(retry["attempt_id"], send["attempt_id"]);
    assert_eq!(retry["action"], send["action"]);
    report(&mut leaf, accepted(&retry, "true_fixture_R1")).await;
    until(&h, "accepted", 1).await;
    drop(leaf);
    route.shutdown().await;
}

#[tokio::test]
async fn a_restart_mid_send_never_resends_and_a_late_correlated_ack_settles() {
    let h = Harness::new().await;
    let route = h.start().await;
    let authority = wait_authority(&route).await;
    h.grant(&route, &authority).await;
    h.enroll_policy_and_cut().await;
    let first = h.queue_planned(&authority, 1, "in flight at restart").await;
    let second = h.queue_planned(&authority, 2, "after the restart").await;
    let (mut leaf, _) = h.connect().await;
    let send = next_send(&mut leaf).await;
    assert_eq!(send["send_id"].as_str(), Some(first.as_str()));
    // The process stops before the result arrives.
    drop(leaf);
    drop(authority);
    route.shutdown().await;

    // The restart retires the previous grant, so the attempt becomes
    // ambiguous, and carries the grant and the queued send; nothing is
    // granted again.
    let route = h.start().await;
    until(&h, "terminal_unknown", 1).await;
    let _authority = wait_authority(&route).await;
    let (mut leaf, epoch) = h.connect().await;
    // The ambiguous send is never written again and holds the next one.
    quiet(&mut leaf, 1500).await;
    assert_eq!(h.sends().await.get("queued").copied(), Some(1));
    report(
        &mut leaf,
        json!({"kind":"provider_ack","account_id":ACCOUNT,"chat_id":CHAT,
               "session_epoch":epoch,"provider_message_id":"true_fixture_LATE",
               "observed_at_ms":"30","ack":1,"binding_id":BINDING,
               "send_id":send["send_id"],"attempt_id":send["attempt_id"]}),
    )
    .await;
    until(&h, "accepted", 1).await;
    let next = next_send(&mut leaf).await;
    assert_eq!(next["send_id"].as_str(), Some(second.as_str()));
    report(&mut leaf, accepted(&next, "true_fixture_P2")).await;
    until(&h, "accepted", 2).await;
    drop(leaf);
    route.shutdown().await;
}

#[tokio::test]
async fn a_restart_delivers_a_queued_send_exactly_once() {
    let h = Harness::new().await;
    let route = h.start().await;
    let authority = wait_authority(&route).await;
    h.grant(&route, &authority).await;
    h.enroll_policy_and_cut().await;
    let id = h
        .queue_planned(&authority, 1, "queued before restart")
        .await;
    drop(authority);
    route.shutdown().await;

    // The restart carries the grant and the queued send; nothing is granted again.
    let route = h.start().await;
    let _authority = wait_authority(&route).await;
    let (mut leaf, _) = h.connect().await;
    let send = next_send(&mut leaf).await;
    assert_eq!(send["send_id"].as_str(), Some(id.as_str()));
    report(&mut leaf, accepted(&send, "true_fixture_ONCE")).await;
    until(&h, "accepted", 1).await;
    drop(leaf);
    let (mut leaf, _) = h.connect().await;
    quiet(&mut leaf, 1000).await;
    drop(leaf);
    route.shutdown().await;
}

#[tokio::test]
async fn a_manifest_binding_without_policy_refuses_to_send() {
    let h = Harness::new().await;
    let route = h.start().await;
    let authority = wait_authority(&route).await;
    h.grant(&route, &authority).await;
    // Without a policy the binding is unmanaged, so the Store accepts an
    // unplanned reply; the runtime still refuses to dispatch it.
    let producer = authority.producer(BINDING).unwrap();
    let input = authority
        .store()
        .register_automatic_reply_input(
            authority.credential(),
            producer,
            Uuid::from_u128(0x5eed),
            "unplanned",
        )
        .await
        .unwrap()
        .input_id;
    authority
        .store()
        .queue_whatsapp_reply(
            authority.credential(),
            producer,
            input,
            &scope(),
            "whatsapp-egress:reply_final:unplanned",
            &[ReplyPart {
                action_json: json!({"type":"message","text":"no policy"}).to_string(),
                file: None,
            }],
        )
        .await
        .unwrap();
    let (mut leaf, epoch) = h.connect().await;
    quiet(&mut leaf, 1500).await;
    assert_eq!(h.sends().await.get("queued").copied(), Some(1));

    // A report this grant cannot settle is dropped; the connection stays up.
    report(
        &mut leaf,
        json!({"schema_version":1,"kind":"receipt",
               "scope":{"binding_id":BINDING,"account_id":ACCOUNT,"chat_id":CHAT,"chat_kind":"group"},
               "session_epoch":epoch,"send_id":"unknown-send","attempt_id":"unknown-attempt",
               "receipt_id":"stale","observed_at_ms":"10",
               "result":{"state":"accepted","provider_message_id":"true_fixture_X"}}),
    )
    .await;
    let again = call(
        &mut leaf,
        "grant_session",
        json!({"account_id": ACCOUNT}),
        &[],
    )
    .await
    .unwrap();
    assert_eq!(again["ok"], false);
    // A malformed report still closes the connection.
    report(
        &mut leaf,
        json!({"schema_version":1,"kind":"receipt","bogus":true}),
    )
    .await;
    let closed = tokio::time::timeout(Duration::from_secs(5), read_frame(&mut leaf)).await;
    assert!(matches!(closed, Ok(Err(_))), "{closed:?}");
    route.shutdown().await;
}

#[tokio::test]
async fn the_legacy_layout_starts_no_egress() {
    let h = Harness::new().await;
    h.select("legacy");
    let route = h.start().await;
    assert!(!route.listening());
    assert!(route.egress().is_none());
    let supervisors: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM production_supervisors WHERE namespace='orkestr:whatsapp-egress'",
    )
    .fetch_one(&mut h.db().await)
    .await
    .unwrap();
    assert_eq!(supervisors, 0);
    assert_eq!(
        h.store
            .whatsapp_route_report(ACCOUNT)
            .await
            .unwrap()
            .owner
            .as_deref(),
        Some("legacy")
    );
    route.shutdown().await;
}

#[tokio::test]
async fn a_changed_manifest_refuses_the_queued_send_at_restart() {
    let h = Harness::new().await;
    let route = h.start().await;
    let authority = wait_authority(&route).await;
    h.grant(&route, &authority).await;
    h.enroll_policy_and_cut().await;
    h.queue_planned(&authority, 1, "queued under the old manifest")
        .await;
    drop(authority);
    route.shutdown().await;

    // Another reviewed manifest: a new member alias changes its digest.
    let path = h.pki.path("manifest.json");
    let mut manifest: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    manifest["bindings"][0]["aliases"]
        .as_array_mut()
        .unwrap()
        .push(json!({"sender_id":"member@c.us","participant_id":"member","role":"member","label":"Member"}));
    std::fs::write(&path, manifest.to_string()).unwrap();
    let route = h.start().await;
    let _authority = wait_authority(&route).await;
    until(&h, "refused", 1).await;
    let (mut leaf, _) = h.connect().await;
    quiet(&mut leaf, 1500).await;
    assert_eq!(h.sends().await.get("queued"), None);
    drop(leaf);
    route.shutdown().await;
}
