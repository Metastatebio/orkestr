//! The egress runtime over the real route selector and mutual-TLS listener,
//! with a fake leaf on the socket. The cut's permission grant, policy
//! enrollment and export cut are written directly here; the switch writes
//! them in production.
use super::*;
use crate::whatsapp::leaf_link::LeafHandle;
use crate::whatsapp::listener::tests::{call, Pki};
use crate::whatsapp::route::{EgressOptions, WhatsAppRoute, ROUTE_FORMAT};
use orkestr_v2_application::runtime::RuntimeStoreError;
use orkestr_v2_store_sqlite::whatsapp_egress::{
    ExportBody, ExportDisposition, ExportGroup, ExportKey, ExportSource, ReplyPart,
    ReversalInventory, SendScope,
};
use serde_json::{json, Value};
use sqlx::{sqlite::SqliteConnectOptions, Connection, SqliteConnection};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

mod archive;
mod cut_notice;
mod host_results;
mod intake_dispatch;
mod presentation;
mod queued;
mod reply_files;
mod session_renewal;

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
                "egress_policy": {
                    "selector_sha256": "c".repeat(64), "owner_only_verified": true,
                    "has_listed_participants": false, "progress_updates": true, "deep_heartbeat": true,
                    "work_notices": false, "deep_updates": null, "local_reply_mirror": true,
                    "connected_assistant_label": null, "goal_footer_default": false,
                    "reply_prefix": "fixture:", "max_reply_chars": null, "append_debug_footer": false,
                    "footer_suppressed": false, "acknowledgement": null
                },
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
        self.select_outbox(mode, 0, 0);
    }

    /// The route file with the Legacy outbox at the cut and at the handback.
    fn select_outbox(&self, mode: &str, at_cut: i64, at_handback: i64) {
        let config = json!({
            "format": ROUTE_FORMAT,
            "mode": mode,
            "handback": (mode == "legacy").then(|| json!({
                "cut_generation": CUT,
                "bindings": {BINDING: {"legacy_outbox": at_handback}},
            })),
            "handover": {
                "cut_generation": CUT,
                "manifest_scope_sha256": "5".repeat(64),
                "bindings": {BINDING: {"legacy_thread": "fixture-thread", "legacy_outbox": at_cut}},
            },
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
        self.start_full(handle, None).await
    }

    /// Start with the server state the producer applies Core decisions
    /// through, as `main` passes it.
    async fn start_with_app(&self, app: crate::AppState) -> WhatsAppRoute {
        self.start_full(LeafHandle::default(), Some(app)).await
    }

    async fn start_full(&self, handle: LeafHandle, app: Option<crate::AppState>) -> WhatsAppRoute {
        WhatsAppRoute::start_with_egress(
            self.store.clone(),
            &self.pki.path("route.json"),
            handle,
            EgressOptions {
                credential: Some(EgressCredential::Token(self.token.clone())),
                export_root: self.pki.path("exports"),
                home: self.pki.dir.clone(),
                app,
            },
        )
        .await
    }

    #[cfg(target_os = "linux")]
    /// Server state for this store, with a native-attach hold directory.
    fn app(
        &self,
    ) -> (
        crate::AppState,
        crate::native::native_attach::fixture::Holds,
    ) {
        let mut app = crate::AppState::new(
            self.store.clone(),
            "synthetic-bootstrap-token-at-least-32-bytes".into(),
            "http://localhost".into(),
        )
        .unwrap();
        let holds = crate::native::native_attach::fixture::Holds::new();
        app.native_attach = Some(holds.holds.clone());
        (app, holds)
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
                &authority.producer(BINDING).unwrap(),
                BINDING,
                CUT,
                &fence,
            )
            .await
            .unwrap();
    }

    /// One planned single-part reply under the cut.
    async fn queue_planned(&self, authority: &EgressAuthority, cursor: i64, text: &str) -> String {
        let producer = &authority.producer(BINDING).unwrap();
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
        // A `core` plan's cursor is always the window's start + 1.
        let start = authority
            .store()
            .whatsapp_export_context(ACCOUNT, BINDING)
            .await
            .unwrap()
            .unwrap()
            .starts["core"];
        let source = ExportSource {
            key: ExportKey {
                binding_id: BINDING.into(),
                producer: "core".into(),
                export_id: export.clone(),
            },
            cut_generation: CUT,
            parent_public_message_id: format!("parent-{cursor}"),
            source_id: format!("source-{cursor}"),
            source_revision: 1,
            source_cursor: start + 1,
            adoption_ref: Some(format!("adopt-{cursor}")),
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
    let path = h.pki.path("manifest.json");
    let mut manifest: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    manifest["bindings"][0]["egress_policy"] = Value::Null;
    std::fs::write(&path, manifest.to_string()).unwrap();
    let route = h.start().await;
    let authority = wait_authority(&route).await;
    h.grant(&route, &authority).await;
    // The open cut makes the binding managed, so the Store refuses an
    // unplanned reply even without a policy; nothing is queued.
    let producer = &authority.producer(BINDING).unwrap();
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
    let refused = authority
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
        .expect_err("an open cut refuses an unplanned reply");
    assert!(matches!(refused, RuntimeStoreError::Fenced));
    let (mut leaf, epoch) = h.connect().await;
    quiet(&mut leaf, 1500).await;
    assert_eq!(h.sends().await.get("queued").copied(), None);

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
    // The reviewed policy must say the binding now lists participants.
    manifest["bindings"][0]["egress_policy"]["has_listed_participants"] = json!(true);
    manifest["bindings"][0]["egress_policy"]["owner_only_verified"] = json!(false);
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

/// One output through the production choke point (`producer::enqueue`).
async fn produce(authority: &EgressAuthority, kind: &str, text: &str) -> (Uuid, Vec<String>) {
    use crate::whatsapp::egress::{kinds, producer};
    let export_id = Uuid::new_v4();
    let output = producer::Output {
        kind: kinds::kind(kind).unwrap(),
        export_id,
        parts: vec![text.to_owned()],
        quote: None,
        document: None,
    };
    let ids = producer::enqueue(
        authority.store(),
        authority.credential(),
        &authority.producer(BINDING).unwrap(),
        &scope(),
        &output,
    )
    .await
    .unwrap();
    (export_id, ids)
}

async fn sealed(h: &Harness) -> Option<ReversalInventory> {
    let mut db = h.db().await;
    let json: Option<String> = sqlx::query_scalar(
        "SELECT inventory_json FROM whatsapp_reversal_inventories WHERE account_id=?",
    )
    .bind(ACCOUNT)
    .fetch_optional(&mut db)
    .await
    .unwrap();
    json.map(|json| serde_json::from_str(&json).unwrap())
}

fn disposition(inventory: &ReversalInventory, export_id: Uuid) -> ExportDisposition {
    let matches: Vec<_> = inventory
        .receipts
        .iter()
        .filter(|receipt| {
            receipt
                .source
                .key
                .export_id
                .ends_with(&export_id.to_string())
        })
        .collect();
    assert_eq!(matches.len(), 1, "one receipt per export: {inventory:?}");
    matches[0].disposition.clone()
}

/// Core to Legacy: delivered output is a `sent` receipt (Legacy skips it), a
/// rediscoverable output still queued at the reversal is handed back `unsent`
/// (Legacy sends it exactly once), and a repeated Legacy start returns the
/// same seal with no new send.
#[tokio::test]
async fn rollback_rehearsal_loses_and_duplicates_nothing() {
    let h = Harness::new().await;
    let route = h.start().await;
    let authority = wait_authority(&route).await;
    let (post, post_ids) = produce(&authority, "post_coordinator", "delivered post").await;
    let (reply, reply_ids) = produce(&authority, "reply_final", "delivered reply").await;
    let (mut leaf, _) = h.connect().await;
    let send = next_send(&mut leaf).await;
    assert_eq!(send["send_id"].as_str(), Some(post_ids[0].as_str()));
    report(&mut leaf, accepted(&send, "true_fixture_P1")).await;
    let send = next_send(&mut leaf).await;
    assert_eq!(send["send_id"].as_str(), Some(reply_ids[0].as_str()));
    report(&mut leaf, accepted(&send, "true_fixture_P2")).await;
    until(&h, "accepted", 2).await;
    drop(leaf);
    // Queued with no sender: neither delivered nor refused by policy.
    let (pending, _) = produce(&authority, "post_operator", "queued post").await;
    route.shutdown().await;

    h.select("legacy");
    let legacy = h.start().await;
    assert!(!legacy.listening());
    let inventory = sealed(&h).await.expect("sealed");
    assert_eq!(inventory.receipts.len(), 3);
    let ExportDisposition::Sent { provider_ids, .. } = disposition(&inventory, post) else {
        panic!("delivered post must be sent");
    };
    assert_eq!(provider_ids, vec!["true_fixture_P1".to_owned()]);
    let ExportDisposition::Sent { provider_ids, .. } = disposition(&inventory, reply) else {
        panic!("delivered reply must be sent");
    };
    assert_eq!(provider_ids, vec!["true_fixture_P2".to_owned()]);
    assert_eq!(
        disposition(&inventory, pending),
        ExportDisposition::Unsent {
            adoption_ref: format!("rediscover:whatsapp-egress:post_operator:{pending}")
        }
    );
    // Every send is in exactly one receipt; none is doubled.
    assert_eq!(h.sends().await.values().sum::<i64>(), 3);
    legacy.shutdown().await;

    // Legacy restarts: the same seal, no new send.
    let digest = |inventory: &ReversalInventory| serde_json::to_string(inventory).unwrap();
    let before = digest(&inventory);
    let again = h.start().await;
    assert_eq!(digest(&sealed(&h).await.unwrap()), before);
    assert_eq!(h.sends().await.values().sum::<i64>(), 3);
    again.shutdown().await;
}

/// Core-only output that was still queued has no Legacy payload to resend:
/// the seal refuses instead of settling it silently, and Legacy stays down.
#[tokio::test]
async fn queued_core_only_output_blocks_the_seal_instead_of_being_lost() {
    let h = Harness::new().await;
    let route = h.start().await;
    let authority = wait_authority(&route).await;
    let _ = produce(&authority, "reply_final", "never sent").await;
    route.shutdown().await;
    h.select("legacy");
    let legacy = h.start().await;
    assert!(sealed(&h).await.is_none());
    let queued_refused: i64 =
        sqlx::query_scalar("SELECT count(*) FROM whatsapp_sends WHERE state='refused'")
            .fetch_one(&mut h.db().await)
            .await
            .unwrap();
    assert_eq!(queued_refused, 1);
    legacy.shutdown().await;
}

/// Legacy to Core: the Legacy outbox at the cut is part of the seal. Output
/// Core delivered after the cut is a `sent` receipt (Legacy's rediscovery
/// copy is suppressed), and a Legacy outbox that moved while Core owned the
/// account refuses the seal (that would be a duplicate or a loss).
#[tokio::test]
async fn cut_rehearsal_keeps_the_legacy_outbox_and_refuses_a_moved_one() {
    let h = Harness::new().await;
    h.select_outbox("core", 3, 3);
    let route = h.start().await;
    let authority = wait_authority(&route).await;
    let (post, post_ids) = produce(&authority, "post_coordinator", "after the cut").await;
    let (mut leaf, _) = h.connect().await;
    let send = next_send(&mut leaf).await;
    assert_eq!(send["send_id"].as_str(), Some(post_ids[0].as_str()));
    report(&mut leaf, accepted(&send, "true_fixture_C1")).await;
    until(&h, "accepted", 1).await;
    drop(leaf);
    route.shutdown().await;

    // Legacy sent one more export while Core owned the account.
    h.select_outbox("legacy", 3, 4);
    let legacy = h.start().await;
    assert!(sealed(&h).await.is_none());
    legacy.shutdown().await;

    // The unchanged outbox seals: the post is `sent`, the outbox is covered.
    h.select_outbox("legacy", 3, 3);
    let legacy = h.start().await;
    let inventory = sealed(&h).await.expect("sealed");
    let ExportDisposition::Sent { provider_ids, .. } = disposition(&inventory, post) else {
        panic!("delivered post must be sent");
    };
    assert_eq!(provider_ids, vec!["true_fixture_C1".to_owned()]);
    assert_eq!(inventory.receipts.len(), 1);
    let outbox = inventory
        .coverage
        .iter()
        .find(|window| window.producer == "legacy_outbox")
        .expect("outbox window");
    assert_eq!(outbox.through, 3);
    assert_eq!(h.sends().await.values().sum::<i64>(), 1);
    legacy.shutdown().await;
}

#[tokio::test]
async fn a_duplicate_receipt_settles_once_and_keeps_the_connection() {
    let h = Harness::new().await;
    let route = h.start().await;
    let authority = wait_authority(&route).await;
    h.grant(&route, &authority).await;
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
    let id = h
        .queue_planned(&authority, 1, "retry after reconnect")
        .await;
    let (mut leaf, _) = h.connect().await;
    let send = next_send(&mut leaf).await;
    // Core counts whole seconds, so its own first wait can be over at once and
    // the retry could still go to this leaf: the test sets the due time itself.
    sqlx::raw_sql(
        "CREATE TRIGGER fixture_retry_waits AFTER UPDATE OF state ON whatsapp_sends
         WHEN NEW.state='retry_wait' BEGIN
           UPDATE whatsapp_sends SET retry_at_ms=9223372036854775807 WHERE send_id=NEW.send_id;
         END",
    )
    .execute(&mut h.db().await)
    .await
    .unwrap();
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
    let due = sqlx::query("UPDATE whatsapp_sends SET retry_at_ms=0 WHERE state='retry_wait'")
        .execute(&mut h.db().await)
        .await
        .unwrap();
    assert_eq!(due.rows_affected(), 1);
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

/// A chat created after the cut is bound into the running authority with its
/// own route and grant, and is refused (before any group exists) when the
/// manifest gave no default policy.
#[tokio::test]
async fn a_chat_created_after_the_cut_gets_its_own_route_and_grant() {
    use orkestr_v2_store_sqlite::whatsapp_switch::{
        register_default_egress_policy, whatsapp_chat_enrollable, ManifestAlias, ManifestBinding,
        ManifestChatKind, ManifestEgressPolicy, ManifestRole,
    };
    let h = Harness::new().await;
    let route = h.start().await;
    let authority = wait_authority(&route).await;
    let shared = route.egress().unwrap().shared().clone();

    let (owner, _) = h
        .store
        .credentials("synthetic-owner")
        .await
        .unwrap()
        .unwrap();
    // Isolated from every other test: the registry is keyed by this store's owner.
    register_default_egress_policy(&owner.to_string(), ACCOUNT, None);
    assert!(!whatsapp_chat_enrollable(&h.store, &owner, ACCOUNT)
        .await
        .unwrap());

    let template: ManifestEgressPolicy = serde_json::from_value(json!({
        "selector_sha256": "d".repeat(64), "owner_only_verified": true,
        "has_listed_participants": false, "progress_updates": true, "deep_heartbeat": true,
        "work_notices": false, "deep_updates": null, "local_reply_mirror": true,
        "connected_assistant_label": null, "goal_footer_default": false,
        "reply_prefix": null, "max_reply_chars": null, "append_debug_footer": false,
        "footer_suppressed": false, "acknowledgement": null
    }))
    .unwrap();
    register_default_egress_policy(&owner.to_string(), ACCOUNT, Some(template));
    assert!(whatsapp_chat_enrollable(&h.store, &owner, ACCOUNT)
        .await
        .unwrap());

    let conversation = Uuid::new_v4().to_string();
    sqlx::query("INSERT INTO conversations(id,owner_id,standalone) VALUES(?,?,1)")
        .bind(&conversation)
        .bind(owner.to_string())
        .execute(&mut h.db().await)
        .await
        .unwrap();
    let new = ManifestBinding {
        binding_id: "fixture-binding-new".into(),
        chat_id: "fixture-new@g.us".into(),
        chat_kind: ManifestChatKind::Group,
        conversation_id: conversation.clone(),
        pending_limit: 8,
        attachments_enabled: true,
        instructions_path: None,
        label_owner: false,
        egress_policy: None,
        aliases: vec![ManifestAlias {
            sender_id: "owner2@c.us".into(),
            participant_id: "owner".into(),
            role: ManifestRole::Owner,
            label: "Owner".into(),
        }],
    };
    h.store
        .enroll_whatsapp_binding(ACCOUNT, &owner, &new)
        .await
        .unwrap();
    assert!(authority.producer("fixture-binding-new").is_none());
    shared
        .add_binding(
            "fixture-binding-new",
            orkestr_v2_contracts::ConversationId(conversation.parse().unwrap()),
        )
        .await
        .unwrap();
    assert!(authority.producer("fixture-binding-new").is_some());
    assert!(shared.bindings().contains_key("fixture-binding-new"));
    route.shutdown().await;
}

#[tokio::test]
async fn refused_bindings_do_not_starve_the_candidate_page() {
    let h = Harness::new().await;
    let route = h.start().await;
    let authority = wait_authority(&route).await;
    h.grant(&route, &authority).await;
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

/// The registry writer canonicalizes the manifest's owner: an uppercase UUID
/// in the manifest finds the entry the readers look up by `OwnerId`.
#[tokio::test]
async fn an_uppercase_owner_id_in_the_manifest_registers_the_default_policy() {
    use orkestr_v2_store_sqlite::whatsapp_switch::whatsapp_chat_enrollable;
    let h = Harness::new().await;
    let path = h.pki.path("manifest.json");
    let mut manifest: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let upper = manifest["owner_id"].as_str().unwrap().to_uppercase();
    assert_ne!(upper, manifest["owner_id"].as_str().unwrap());
    manifest["owner_id"] = json!(upper);
    manifest["default_egress_policy"] = json!({
        "selector_sha256": "d".repeat(64), "owner_only_verified": true,
        "has_listed_participants": false, "progress_updates": true, "deep_heartbeat": true,
        "work_notices": false, "deep_updates": null, "local_reply_mirror": true,
        "connected_assistant_label": null, "goal_footer_default": false,
        "reply_prefix": null, "max_reply_chars": null, "append_debug_footer": false,
        "footer_suppressed": false, "acknowledgement": null
    });
    std::fs::write(&path, manifest.to_string()).unwrap();
    let route = h.start().await;
    assert!(
        route.egress().is_some(),
        "the cut must start with an uppercase owner id"
    );
    let (owner, _) = h
        .store
        .credentials("synthetic-owner")
        .await
        .unwrap()
        .unwrap();
    assert!(whatsapp_chat_enrollable(&h.store, &owner, ACCOUNT)
        .await
        .unwrap());
    route.shutdown().await;
}

/// The production cut from a Legacy enrollment: the route selector enrolls
/// the manifest under Legacy, then restarts with the Core route and the
/// handover. Coordinator posts and a Deep run's answer to a WhatsApp input
/// admitted at Core ingress must each become a `whatsapp_sends` row with no
/// test code queueing them, and the Core route must read as open. The
/// binding's reviewed policy has the reply prefix and the debug footer on:
/// every send carries the prefix, the writer line (with the post's label) and
/// the quota and queue lines, as the Legacy relay rendered them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cut_from_legacy_turns_a_post_and_a_run_reply_into_sends() {
    use orkestr_v2_application::runtime::{
        DispatchClaimResult, NativeSessionConfirmation, ProductionSupervisorConfig,
        ProductionTakeover, ProviderEvent, ProviderEventInput, ProviderKind, RuntimeStore,
    };
    use orkestr_v2_contracts::whatsapp_transport::ingress::IngressDisposition;
    use orkestr_v2_contracts::whatsapp_transport::{InboundChange, WireId};
    use orkestr_v2_contracts::{ConversationPostAuthor, ConversationPostRequest, OwnerId};
    use orkestr_v2_store_sqlite::whatsapp_ingress::{
        BindingScope, ChatKind, Completion, EventKind, Observation, Session,
    };

    let h = Harness::with_manifest_policy(true).await;
    // Enrollment under Legacy, as the re-enrollment train runs it.
    h.select("legacy");
    let route = h.start().await;
    assert!(route.egress().is_none());
    route.shutdown().await;
    assert!(
        h.store
            .whatsapp_egress_policy(&scope())
            .await
            .map_or(true, |policy| policy.revision == 0),
        "Legacy enrollment writes no egress policy"
    );

    // The cut: the same manifest, restarted with the Core route and handover.
    h.select("core");
    let route = h.start().await;
    let authority = wait_authority(&route).await;
    let producer = authority.producer(BINDING).expect("bound route");
    assert_eq!(
        authority
            .store()
            .whatsapp_core_route_refusal(authority.credential(), &producer, &scope())
            .await
            .unwrap(),
        None,
        "Core sends for the cut binding"
    );
    let (_, owner, conversation) = h
        .store
        .whatsapp_egress_route_scope(BINDING)
        .await
        .unwrap()
        .expect("egress binding");
    let owner = OwnerId(owner.parse().unwrap());
    let conversation = ConversationId(conversation.parse().unwrap());

    // A coordinator post through the service API's store call.
    h.store
        .create_conversation_post(
            &h.token,
            &owner,
            &conversation,
            &ConversationPostRequest {
                request_key: "cut-post".into(),
                author: ConversationPostAuthor::Coordinator,
                label: None,
                text: "Status after the cut.".into(),
                provider: None,
                model: None,
                reasoning_effort: None,
                include_needs_you_footer: false,
                approval: None,
            },
        )
        .await
        .unwrap();
    let (posted, text) = wait_send_text(&h, "Status after the cut.").await;
    assert!(
        posted.starts_with("whatsapp-egress:post_coordinator:"),
        "{posted}"
    );
    assert!(
        text.starts_with("fixture: Status after the cut.\n\n"),
        "{text}"
    );
    assert_footer(&text, "🤖 Coordinator · msg:*final*");

    // A labelled coordinator post with its own identity and a case ID.
    h.store
        .create_conversation_post(
            &h.token,
            &owner,
            &conversation,
            &ConversationPostRequest {
                request_key: "cut-post-working".into(),
                author: ConversationPostAuthor::Coordinator,
                label: Some("Coordinator · Working".into()),
                text: "Case ORK-921: checking the cut.".into(),
                provider: Some("codex".into()),
                model: Some("gpt-5.5".into()),
                reasoning_effort: Some("high".into()),
                include_needs_you_footer: false,
                approval: None,
            },
        )
        .await
        .unwrap();
    let (_, text) = wait_send_text(&h, "Case ORK-921: checking the cut.").await;
    assert!(
        text.starts_with("fixture: Case ORK-921: checking the cut.\n\n"),
        "{text}"
    );
    assert_footer(
        &text,
        "🤖 codex gpt-5.5/high · Coordinator · 🔵 Working · msg:*update*",
    );

    // A WhatsApp input admitted at Core ingress.
    let peer = h.pki.fingerprint("leaf");
    let epoch = h
        .store
        .begin_whatsapp_session(&peer, ACCOUNT)
        .await
        .unwrap();
    let session = Session {
        peer_id: &peer,
        account_id: ACCOUNT,
        epoch,
    };
    let binding = BindingScope {
        binding_id: BINDING,
        chat_id: CHAT,
        chat_kind: ChatKind::Group,
    };
    let reserved = h
        .store
        .reserve_whatsapp_ingress(
            &session,
            &binding,
            &Observation {
                event_id: "cut-event-1",
                provider_message_id: "cut-event-1",
                sender_id: "owner@c.us",
                from_me: false,
                expects_media: false,
                placeholder: false,
                kind: EventKind::Message,
                observed_at_ms: 1,
                replay_only: false,
            },
        )
        .await
        .unwrap()
        .expect("capacity");
    let wire = |value: &str| WireId::try_from(value.to_owned()).unwrap();
    let (event, sender) = (wire("cut-event-1"), wire("owner@c.us"));
    let admitted = h
        .store
        .complete_whatsapp_ingress(
            &session,
            &binding,
            Completion {
                event_id: &event,
                provider_message_id: &event,
                sender_id: &sender,
                from_me: false,
                sequence: reserved.sequence,
                change: InboundChange::Message {
                    skipped: vec![],
                    text: "What is the answer?".into(),
                    attachments: vec![],
                    quote: None,
                },
            },
        )
        .await
        .unwrap()
        .disposition;
    let IngressDisposition::Admitted { message_id, .. } = admitted else {
        panic!("not admitted: {admitted:?}");
    };

    // A Deep run answers it.
    let deep_store = h
        .store
        .authorize_supervisor(
            &h.token,
            ProductionSupervisorConfig {
                provider: ProviderKind::Codex,
                namespace: "fixture-cut-deep".into(),
                supervisor_key: "fixture-cut-supervisor".into(),
                takeover: ProductionTakeover::First,
            },
        )
        .await
        .unwrap();
    let deep = deep_store
        .ensure_role_bindings(&owner, &conversation)
        .await
        .unwrap()
        .deep;
    let deep = deep_store
        .confirm_native_session(NativeSessionConfirmation {
            session_id: deep.session_id,
            expected_generation: deep.generation,
            native_session_id: "synthetic-cut-deep".into(),
            protocol_version: "codex-rpc-1".into(),
            source_event_key: "ready:cut".into(),
        })
        .await
        .unwrap();
    let claim = deep_store
        .claim_next(
            &owner,
            &conversation,
            &deep.session_id,
            Duration::from_secs(60),
        )
        .await
        .unwrap()
        .expect("the WhatsApp input is claimable");
    assert_eq!(claim.message_id, message_id);
    let run = deep_store
        .admit_run(&claim, &deep.session_id, deep.generation, "run:cut")
        .await
        .unwrap();
    let DispatchClaimResult::Reserved(dispatch) = deep_store
        .claim_provider_dispatch(&run, "reserve:cut")
        .await
        .unwrap()
    else {
        panic!("fresh dispatch");
    };
    deep_store.consume_execution(&dispatch).await.unwrap();
    let provider = &run.provider;
    for (sequence, event) in [
        (1, ProviderEvent::Started),
        (2, ProviderEvent::Progress("The answer is 42.".into())),
        (3, ProviderEvent::CompletedProposal { synthetic: false }),
    ] {
        deep_store
            .append_provider_event(
                &owner,
                provider,
                &ProviderEventInput {
                    run_id: provider.run.run_id.clone(),
                    session_id: provider.run.session_id.clone(),
                    lease_generation: provider.run.lease_generation,
                    dispatch_fence: provider.run.dispatch_fence,
                    sequence,
                    event,
                },
            )
            .await
            .unwrap();
    }
    let (replied, text) = wait_send_text(&h, "The answer is 42.").await;
    assert!(replied.starts_with("whatsapp-egress:"), "{replied}");
    assert!(text.starts_with("fixture: The answer is 42.\n\n"), "{text}");
    // The run reported its provider but no model: a final names no model.
    assert_footer(&text, "🤖 codex · Agent · msg:*final*");

    // A route Core no longer owns is named, not silently skipped.
    sqlx::query("UPDATE whatsapp_sender_accounts SET owner_kind='legacy' WHERE account_id=?")
        .bind(ACCOUNT)
        .execute(&mut h.db().await)
        .await
        .unwrap();
    assert_eq!(
        authority
            .store()
            .whatsapp_core_route_refusal(authority.credential(), &producer, &scope())
            .await
            .unwrap(),
        Some("sender_not_core")
    );
    drop((producer, authority));
    route.shutdown().await;
}

/// The debug footer ends `text`: the writer line, both quota lines (the
/// harness has no quota source) and the queue and load line.
fn assert_footer(text: &str, writer: &str) {
    let (_, footer) = text.rsplit_once("\n\n").expect("a footer block");
    let lines: Vec<&str> = footer.lines().collect();
    assert_eq!(lines.len(), 4, "{text}");
    assert_eq!(lines[0], writer, "{text}");
    assert_eq!(
        &lines[1..3],
        ["codex: no data", "claude: no data"],
        "{text}"
    );
    let parts: Vec<&str> = lines[3].split(" · ").collect();
    assert!(parts.len() == 4 && parts[0].starts_with("q:"), "{text}");
    assert!(
        parts[1].starts_with("load:") && parts[1].ends_with('%'),
        "{text}"
    );
    assert!(
        parts[2].starts_with("api:") && parts[2].ends_with('%'),
        "{text}"
    );
    assert_eq!(parts[3], "help:/help", "{text}");
}

/// The effect ID and text of the first send whose text contains `needle`,
/// within ten seconds.
async fn wait_send_text(h: &Harness, needle: &str) -> (String, String) {
    let found = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let rows: Vec<(String, String)> = sqlx::query_as(
                "SELECT source_effect_id,json_extract(action_json,'$.text') FROM whatsapp_sends
                 WHERE binding_id=? ORDER BY sequence",
            )
            .bind(BINDING)
            .fetch_all(&mut h.db().await)
            .await
            .unwrap();
            if let Some(row) = rows.into_iter().find(|(_, text)| text.contains(needle)) {
                return row;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    match found {
        Ok(row) => row,
        Err(_) => panic!("no whatsapp_sends row with {needle:?}"),
    }
}

/// Idle cost, with the server state `main` passes: once every binding had
/// its pass, a producer with no new work reads nothing and opens no
/// transaction (no write commit, no rollback) for several ticks. Its first,
/// no-op pass over the binding commits no write transaction either.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idle_producer_reads_nothing_and_opens_no_transaction() {
    let h = Harness::with_manifest_policy(true).await;
    // With the server state main passes, native-attach holds included.
    let (app, _holds) = h.app();
    let route = h.start_with_app(app).await;
    let _authority = wait_authority(&route).await;
    let feed = h.store.changes().clone();
    let at_authority = feed.transactions();
    let shared = route.egress().unwrap().shared().clone();
    let stats = shared.clone();
    tokio::time::timeout(Duration::from_secs(10), async move {
        while stats.producer_stats().counts().1 == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the first binding pass");
    // Let the pass that follows the first one settle.
    tokio::time::sleep(produce::TICK * 2).await;
    let settled = feed.transactions();
    assert_eq!(
        settled.write_commits, at_authority.write_commits,
        "a binding pass with nothing to enqueue commits no write transaction"
    );
    let (reads, passes) = shared.producer_stats().counts();
    tokio::time::sleep(produce::TICK * 4).await;
    assert_eq!(feed.transactions(), settled, "idle: no transaction at all");
    assert_eq!(
        shared.producer_stats().counts(),
        (reads, passes),
        "idle: no work read and no binding pass"
    );
    route.shutdown().await;
}

/// A native hold is recorded when it changes, not on every pass: the pass
/// that first sees it commits it, a later pass with the same hold commits no
/// write transaction.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unchanged_native_hold_is_not_recorded_again() {
    let h = Harness::with_manifest_policy(true).await;
    let route = h.start().await;
    let _authority = wait_authority(&route).await;
    let shared = route.egress().unwrap().shared().clone();
    let (app, holds) = h.app();
    let (_, _, conversation) = h
        .store
        .whatsapp_egress_route_scope(BINDING)
        .await
        .unwrap()
        .unwrap();
    holds.hold(&ConversationId(conversation.parse().unwrap()));
    let mut producer = produce::Producer::new(shared, h.store.clone(), Some(app));
    let feed = h.store.changes().clone();
    let before = feed.transactions();
    producer.pass().await;
    let recorded = feed.transactions();
    let holds_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM native_attach_hold_intervals")
        .fetch_one(&mut h.db().await)
        .await
        .unwrap();
    assert_eq!(holds_rows, 1);
    assert!(
        recorded.write_commits > before.write_commits,
        "the new hold is recorded"
    );
    producer.force_due();
    producer.pass().await;
    assert_eq!(
        feed.transactions().write_commits,
        recorded.write_commits,
        "the same hold opens no write transaction"
    );
    route.shutdown().await;
}

/// A panic in one binding's pass is caught: the pass goes on, the binding is
/// backed off and counted as skipped in the ready line, and it passes again
/// after its back-off.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panicking_binding_pass_is_backed_off_and_degrades_the_ready_line() {
    let h = Harness::new().await;
    let route = h.start().await;
    let _authority = wait_authority(&route).await;
    let shared = route.egress().unwrap().shared().clone();
    let mut producer = produce::Producer::new(shared, h.store.clone(), None);
    producer.panic_next(BINDING);
    producer.pass().await;
    assert!(producer.backed_off(BINDING));
    assert_eq!(producer.last_summary(), Some((1, 0, 1)));
    producer.force_due();
    producer.pass().await;
    assert!(!producer.backed_off(BINDING));
    assert_eq!(producer.last_summary(), Some((1, 1, 0)));
    route.shutdown().await;
}

/// The supervisor restarts a producer task that ended while the runtime
/// runs, and ends itself when the stop sender is dropped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_supervisor_restarts_a_dead_producer_and_ends_with_its_sender() {
    let h = Harness::new().await;
    let shared = EgressShared::new(
        ACCOUNT,
        "fence".into(),
        CUT,
        h.pki.path("exports"),
        h.pki.dir.clone(),
        BTreeMap::new(),
    );
    shared
        .panic_run
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (stop, stopped) = watch::channel(false);
    let task = tokio::spawn(produce::supervise(
        shared.clone(),
        h.store.clone(),
        None,
        stopped,
    ));
    tokio::time::timeout(Duration::from_secs(15), async {
        while shared.producer_stats().restarts() == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("a restart after the injected panic");
    assert!(!task.is_finished(), "the restarted producer keeps running");
    // The same handle is shared with the dispatcher's sender.
    assert!(Arc::ptr_eq(
        &shared.work_notices(BINDING),
        &shared.work_notices(BINDING)
    ));
    drop(stop);
    tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("the supervisor ends with its sender")
        .unwrap();
}

/// With the routine goal footer on, a post carries the goals line composed
/// from the ledger's goals summary (title scrubbed and markup neutralised),
/// read only when the post is rendered; an operator note does not carry it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_routine_post_carries_the_ledger_goals_line() {
    use orkestr_v2_contracts::ledger::{
        GoalFields, GoalSet, GoalSetTarget, GoalStatus, LedgerCommand, LedgerCommandEnvelope,
    };
    use orkestr_v2_contracts::{ConversationPostAuthor, ConversationPostRequest, OwnerId};

    let h = Harness::with_manifest_policy(true).await;
    let path = h.pki.path("manifest.json");
    let mut manifest: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    manifest["bindings"][0]["egress_policy"]["goal_footer_default"] = json!(true);
    std::fs::write(&path, manifest.to_string()).unwrap();
    let route = h.start().await;
    let _authority = wait_authority(&route).await;
    let (_, owner, conversation) = h
        .store
        .whatsapp_egress_route_scope(BINDING)
        .await
        .unwrap()
        .expect("egress binding");
    let owner = OwnerId(owner.parse().unwrap());
    let conversation = ConversationId(conversation.parse().unwrap());
    let browser = format!("browser:{}", "cd".repeat(32));
    h.store.save_session(&browser, &owner).await.unwrap();
    assert!(h
        .store
        .ledger_enroll(&browser, &owner, &conversation, true)
        .await
        .unwrap());
    h.store
        .ledger_owner_command(
            &browser,
            &owner,
            &LedgerCommandEnvelope {
                command_id: "goal-1".into(),
                command: LedgerCommand::GoalSet(GoalSet {
                    target: GoalSetTarget::Create {
                        conversation_id: conversation.clone(),
                    },
                    position: None,
                    tell_thread: false,
                    fields: GoalFields {
                        title: "Publish the *sample*".into(),
                        objective: "The sample is public".into(),
                        status: GoalStatus::Active,
                        progress: None,
                        next_step: None,
                    },
                }),
            },
        )
        .await
        .unwrap();
    let post = |key: &str, author: ConversationPostAuthor, text: &str| ConversationPostRequest {
        request_key: key.into(),
        author,
        label: None,
        text: text.into(),
        provider: None,
        model: None,
        reasoning_effort: None,
        include_needs_you_footer: false,
        approval: None,
    };
    h.store
        .create_conversation_post(
            &h.token,
            &owner,
            &conversation,
            &post(
                "routine",
                ConversationPostAuthor::Coordinator,
                "Routine status.",
            ),
        )
        .await
        .unwrap();
    let (_, text) = wait_send_text(&h, "Routine status.").await;
    assert!(
        text.starts_with("fixture: Routine status.\n\nGoal 1: Publish the ＊sample＊\n\n🤖 "),
        "{text}"
    );
    h.store
        .create_conversation_post(
            &h.token,
            &owner,
            &conversation,
            &post("operator", ConversationPostAuthor::Operator, "Disk check."),
        )
        .await
        .unwrap();
    let (_, text) = wait_send_text(&h, "Disk check.").await;
    assert!(!text.contains("Goal 1:"), "{text}");
    route.shutdown().await;
}
