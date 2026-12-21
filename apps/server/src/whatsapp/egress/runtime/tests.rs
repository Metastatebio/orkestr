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
        Self::with_manifest_policy(false).await
    }

    /// `manifest_policy`: the binding carries a reviewed `egress_policy`, which
    /// the switch enrolls; otherwise tests write the policy directly.
    async fn with_manifest_policy(manifest_policy: bool) -> Self {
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
        let mut manifest = manifest;
        if manifest_policy {
            manifest["bindings"][0]["egress_policy"] = json!({
                "selector_sha256": "a".repeat(64),
                "owner_only_verified": false, "has_listed_participants": true,
                "progress_updates": true, "deep_heartbeat": true, "work_notices": false,
                "deep_updates": null, "local_reply_mirror": true,
                "connected_assistant_label": null, "goal_footer_default": false,
                "reply_prefix": "fixture:", "max_reply_chars": null,
                "append_debug_footer": true, "footer_suppressed": false,
                "acknowledgement": null
            });
        }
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
        self.start_with(LeafHandle::default()).await
    }

    async fn start_with(&self, handle: LeafHandle) -> WhatsAppRoute {
        WhatsAppRoute::start_with_egress(
            self.store.clone(),
            &self.pki.path("route.json"),
            handle,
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
        tx.commit().await.unwrap();
        self.open_cut().await;
    }

    /// Stand-in for M3's cut, for a policy the switch enrolled.
    async fn open_cut(&self) {
        let mut db = self.db().await;
        let mut tx = db.begin().await.unwrap();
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

    /// `count` queued sends of bindings outside the manifest, older than
    /// anything else: the dispatcher refuses them and they stay queued.
    async fn add_held_sends(&self, count: usize) {
        let mut db = self.db().await;
        let mut tx = db.begin().await.unwrap();
        for n in 0..count {
            for sql in [
                "INSERT INTO whatsapp_ingress_bindings(binding_id,account_id,chat_id,chat_kind,owner_id,
                    conversation_id,state,pending_limit)
                 SELECT 'held-'||?1,account_id,'held-'||?1||'@g.us',chat_kind,owner_id,conversation_id,
                    'enabled',8 FROM whatsapp_ingress_bindings WHERE binding_id=?2",
                "INSERT INTO whatsapp_egress_bindings(binding_id,owner_id,conversation_id,account_id,
                    chat_id,chat_kind,generation,enabled)
                 SELECT 'held-'||?1,owner_id,conversation_id,account_id,'held-'||?1||'@g.us',chat_kind,1,1
                 FROM whatsapp_egress_bindings WHERE binding_id=?2",
                "INSERT INTO automatic_reply_inputs(id,owner_id,conversation_id,source_namespace,
                    source_identity,provenance_json,dormant,held)
                 SELECT 'held-input-'||?1,owner_id,conversation_id,'fixture','held-'||?1,'{}',0,0
                 FROM whatsapp_ingress_bindings WHERE binding_id=?2",
                "INSERT INTO whatsapp_sends(send_id,binding_id,binding_generation,permission_revision,
                    automatic_reply_input_id,owner_id,conversation_id,account_id,chat_id,chat_kind,
                    source_effect_id,part_index,sequence,action_json,action_sha256,state,created_ms,updated_ms)
                 SELECT 'held-send-'||?1,'held-'||?1,1,0,'held-input-'||?1,owner_id,conversation_id,
                    account_id,'held-'||?1||'@g.us',chat_kind,'held-effect-'||?1,0,1,
                    '{\"type\":\"message\",\"text\":\"held\"}',?3,'queued',1000,1000
                 FROM whatsapp_egress_bindings WHERE binding_id=?2",
            ] {
                sqlx::query(sql)
                    .bind(n as i64)
                    .bind(BINDING)
                    .bind("e".repeat(64))
                    .execute(&mut *tx)
                    .await
                    .unwrap();
            }
        }
        tx.commit().await.unwrap();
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
    let (mut crashed_leaf, _) = h.connect().await;
    let send = next_send(&mut crashed_leaf).await;
    assert_eq!(send["send_id"].as_str(), Some(first.as_str()));
    // The process stops before the result arrives, like a crash: the leaf's
    // connection is still open, so the grant is not retired by a disconnect.
    drop(authority);
    route.shutdown().await;
    assert_eq!(h.sends().await.get("in_flight").copied(), Some(1));

    // Only the restart retires the previous grant, so the attempt becomes
    // ambiguous, and carries the grant and the queued send; nothing is
    // granted again.
    let route = h.start().await;
    until(&h, "terminal_unknown", 1).await;
    drop(crashed_leaf);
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

#[tokio::test]
async fn a_duplicate_receipt_settles_once_and_keeps_the_connection() {
    let h = Harness::new().await;
    let route = h.start().await;
    let authority = wait_authority(&route).await;
    h.grant(&route, &authority).await;
    h.enroll_policy_and_cut().await;
    let first = h.queue_planned(&authority, 1, "first").await;
    let second = h.queue_planned(&authority, 2, "second").await;
    let (mut leaf, _) = h.connect().await;
    let send = next_send(&mut leaf).await;
    assert_eq!(send["send_id"].as_str(), Some(first.as_str()));
    // The leaf repeats the same receipt id at every acknowledgement level.
    let receipt = accepted(&send, "true_fixture_DUP");
    for _ in 0..3 {
        report(&mut leaf, receipt.clone()).await;
    }
    until(&h, "accepted", 1).await;
    // The connection survived and the next send still goes out exactly once.
    let next = next_send(&mut leaf).await;
    assert_eq!(next["send_id"].as_str(), Some(second.as_str()));
    report(&mut leaf, receipt.clone()).await;
    report(&mut leaf, accepted(&next, "true_fixture_DUP2")).await;
    until(&h, "accepted", 2).await;
    quiet(&mut leaf, 800).await;
    drop(leaf);
    route.shutdown().await;
}

#[tokio::test]
async fn a_retry_waiting_send_goes_out_once_after_the_leaf_reconnects() {
    let h = Harness::new().await;
    let route = h.start().await;
    let authority = wait_authority(&route).await;
    h.grant(&route, &authority).await;
    h.enroll_policy_and_cut().await;
    let id = h
        .queue_planned(&authority, 1, "retry after reconnect")
        .await;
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
    until(&h, "retry_wait", 1).await;
    // The leaf goes away while the send waits; it was never written, so
    // nothing is ambiguous.
    drop(leaf);
    let (mut leaf, _) = h.connect().await;
    let retry = next_send(&mut leaf).await;
    assert_eq!(retry["send_id"].as_str(), Some(id.as_str()));
    assert_ne!(retry["attempt_id"], send["attempt_id"]);
    report(&mut leaf, accepted(&retry, "true_fixture_RC")).await;
    until(&h, "accepted", 1).await;
    quiet(&mut leaf, 1000).await;
    assert_eq!(h.sends().await.get("terminal_unknown"), None);
    drop(leaf);
    route.shutdown().await;
}

#[tokio::test]
async fn a_failed_write_kills_the_link_and_burns_no_queued_send() {
    let h = Harness::new().await;
    let handle = LeafHandle::default();
    let route = h.start_with(handle.clone()).await;
    let authority = wait_authority(&route).await;
    h.grant(&route, &authority).await;
    h.enroll_policy_and_cut().await;
    let (mut leaf, _) = h.connect().await;
    let link = handle.links().current(ACCOUNT).expect("the leaf's link");
    assert!(link.is_open() && link.sender_peer().is_some());

    // The dispatcher's reaction to a failed write: the link dies at once, so
    // nothing queued afterwards is reserved on it, and the connection ends.
    link.shutdown().await;
    assert!(!link.is_open() && link.sender_peer().is_none());
    assert!(link.try_send_frame(vec![0]).is_err());
    let ended = tokio::time::timeout(Duration::from_secs(10), read_frame(&mut leaf)).await;
    assert!(matches!(ended, Ok(Err(_))), "{ended:?}");
    drop(leaf);
    let first = h.queue_planned(&authority, 1, "after the dead link").await;
    let second = h.queue_planned(&authority, 2, "also after").await;
    // Several dispatcher passes later nothing was reserved or lost.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let sends = h.sends().await;
    assert_eq!(sends.get("queued").copied(), Some(2), "{sends:?}");
    assert_eq!(sends.get("in_flight"), None);
    assert_eq!(sends.get("terminal_unknown"), None);

    // The leaf reconnects and both go out, in order, once each.
    let (mut leaf, _) = h.connect().await;
    let send = next_send(&mut leaf).await;
    assert_eq!(send["send_id"].as_str(), Some(first.as_str()));
    report(&mut leaf, accepted(&send, "true_fixture_K1")).await;
    let send = next_send(&mut leaf).await;
    assert_eq!(send["send_id"].as_str(), Some(second.as_str()));
    report(&mut leaf, accepted(&send, "true_fixture_K2")).await;
    until(&h, "accepted", 2).await;
    drop(leaf);
    route.shutdown().await;
}

/// The egress credential file checks and the timer-credential refusal.
mod credential {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Files {
        _pki: Pki,
        home: std::path::PathBuf,
    }

    impl Files {
        fn new() -> Self {
            let pki = Pki::new();
            let home = std::fs::canonicalize(&pki.dir).unwrap();
            Self { _pki: pki, home }
        }

        fn private(&self, name: &str, text: &str) -> std::path::PathBuf {
            let path = self.home.join(name);
            std::fs::write(&path, text).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            path
        }

        fn config(&self, name: &str, token_file: &std::path::Path) -> std::path::PathBuf {
            self.private(
                name,
                &json!({"schema_version":1,"machine_token_file":token_file}).to_string(),
            )
        }

        fn credential(
            &self,
            path: &std::path::Path,
            timer: Option<&std::path::Path>,
        ) -> EgressCredential {
            EgressCredential::Config {
                home: self.home.clone(),
                path: path.to_path_buf(),
                timer_config: timer.map(std::path::Path::to_path_buf),
            }
        }
    }

    #[test]
    fn the_configured_token_is_read_without_a_timer_config() {
        let files = Files::new();
        let token = files.private("egress.token", &format!("{}\n", "cd".repeat(32)));
        let config = files.config("egress.json", &token);
        assert_eq!(files.credential(&config, None).read(), Ok("cd".repeat(32)));
    }

    #[test]
    fn the_timer_credential_is_refused_but_another_one_is_accepted() {
        let files = Files::new();
        let timer_token = files.private("timer.token", &"ab".repeat(32));
        let timer = files.config("timer.json", &timer_token);
        let same = files.config("egress-same.json", &timer_token);
        assert_eq!(
            files.credential(&same, Some(&timer)).read(),
            Err("egress credential must not be the timer credential")
        );
        let own = files.private("egress.token", &"cd".repeat(32));
        let config = files.config("egress.json", &own);
        assert_eq!(
            files.credential(&config, Some(&timer)).read(),
            Ok("cd".repeat(32))
        );
    }

    #[test]
    fn a_token_file_that_is_not_private_or_is_linked_is_refused_by_egress_name() {
        let files = Files::new();
        let token = files.private("egress.token", &"cd".repeat(32));
        let config = files.config("egress.json", &token);
        let credential = files.credential(&config, None);
        assert!(credential.read().is_ok());

        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o644)).unwrap();
        let refused = credential.read().unwrap_err();
        assert!(refused.starts_with("egress "), "{refused}");
        assert!(!refused.contains("timer"), "{refused}");

        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(credential.read().is_ok());
        let alias = files.home.join("egress.alias");
        std::fs::hard_link(&token, &alias).unwrap();
        assert!(credential.read().unwrap_err().starts_with("egress "));
        std::fs::remove_file(&alias).unwrap();

        // The configuration file itself is held to the same rule.
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(credential.read().unwrap_err().starts_with("egress "));
    }

    #[test]
    fn a_missing_or_unknown_configuration_is_refused() {
        let files = Files::new();
        let missing = files.home.join("absent.json");
        assert!(files.credential(&missing, None).read().is_err());
        let token = files.private("egress.token", &"cd".repeat(32));
        let extra = files.private(
            "extra.json",
            &json!({"schema_version":1,"machine_token_file":token,"extra":1}).to_string(),
        );
        assert_eq!(
            files.credential(&extra, None).read(),
            Err("invalid egress configuration")
        );
        let version = files.private(
            "version.json",
            &json!({"schema_version":2,"machine_token_file":token}).to_string(),
        );
        assert_eq!(
            files.credential(&version, None).read(),
            Err("unsupported egress configuration")
        );
    }
}

#[tokio::test]
async fn a_manifest_policy_enrolled_by_the_switch_drives_dispatch() {
    // No policy is written by hand: the Core start enrolls the manifest's.
    let h = Harness::with_manifest_policy(true).await;
    let route = h.start().await;
    let authority = wait_authority(&route).await;
    let policy = h.store.whatsapp_egress_policy(&scope()).await.unwrap();
    assert_eq!(policy.revision, 1);
    assert_eq!(
        policy.settings.presentation.reply_prefix.as_deref(),
        Some("fixture:")
    );
    assert!(!policy.settings.owner_only());
    h.grant(&route, &authority).await;
    h.open_cut().await;
    let id = h
        .queue_planned(&authority, 1, "from the manifest policy")
        .await;
    let (mut leaf, _) = h.connect().await;
    let send = next_send(&mut leaf).await;
    assert_eq!(send["send_id"].as_str(), Some(id.as_str()));
    report(&mut leaf, accepted(&send, "true_fixture_MP")).await;
    until(&h, "accepted", 1).await;
    drop(leaf);
    route.shutdown().await;

    // The restart, in the route selector's order, keeps the same policy
    // revision, so a send queued after it still goes out.
    let route = h.start().await;
    let authority = wait_authority(&route).await;
    assert_eq!(
        h.store.whatsapp_egress_policy(&scope()).await.unwrap(),
        policy
    );
    let again = h.queue_planned(&authority, 2, "after the restart").await;
    let (mut leaf, _) = h.connect().await;
    let send = next_send(&mut leaf).await;
    assert_eq!(send["send_id"].as_str(), Some(again.as_str()));
    report(&mut leaf, accepted(&send, "true_fixture_MP2")).await;
    until(&h, "accepted", 2).await;
    drop(leaf);
    route.shutdown().await;
}

#[tokio::test]
async fn refused_bindings_do_not_starve_the_candidate_page() {
    let h = Harness::new().await;
    let route = h.start().await;
    let authority = wait_authority(&route).await;
    h.grant(&route, &authority).await;
    h.enroll_policy_and_cut().await;
    // More refused sends than one page holds, all older than the valid one.
    h.add_held_sends(70).await;
    let id = h.queue_planned(&authority, 1, "behind the held ones").await;
    let (mut leaf, _) = h.connect().await;
    let send = next_send(&mut leaf).await;
    assert_eq!(send["send_id"].as_str(), Some(id.as_str()));
    report(&mut leaf, accepted(&send, "true_fixture_PG")).await;
    until(&h, "accepted", 1).await;
    // The held sends were never written and stay queued.
    assert_eq!(h.sends().await.get("queued").copied(), Some(70));
    quiet(&mut leaf, 800).await;
    drop(leaf);
    route.shutdown().await;
}
