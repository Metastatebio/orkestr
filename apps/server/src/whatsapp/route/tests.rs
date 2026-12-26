//! Route selector rehearsal over the real mutual-TLS Unix socket: cut to Core,
//! inbound text and media through the leaf protocol, reversal to Legacy and
//! a repeated cut that replays the same provider events without duplicates.
use super::*;
use crate::whatsapp::listener::tests::{call, Pki};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

const ACCOUNT: &str = "fixture-sender";
const CHAT: &str = "fixture-group@g.us";

struct Fixture {
    pki: Pki,
    store: Store,
    route: PathBuf,
}

impl Fixture {
    async fn new() -> Self {
        let pki = Pki::new();
        let store = Store::open(&pki.path("core.sqlite3")).await.unwrap();
        let conversation = store
            .setup("synthetic-owner", "synthetic-hash")
            .await
            .unwrap();
        let (owner, _) = store.credentials("synthetic-owner").await.unwrap().unwrap();
        let manifest = json!({
            "format": "orkestr-whatsapp-route-manifest-v1",
            "account_id": ACCOUNT,
            "peer_id": pki.fingerprint("leaf"),
            "owner_id": owner.to_string(),
            "bindings": [{
                "binding_id": "fixture-binding", "chat_id": CHAT, "chat_kind": "group",
                "conversation_id": conversation.to_string(), "pending_limit": 8,
                "attachments_enabled": true,
                "aliases": [{"sender_id":"owner@c.us","participant_id":"owner","role":"owner","label":"Owner"}]
            }]
        });
        let mut manifest = manifest;
        // Every fixture of this account registers the same default policy, so
        // parallel tests never clear another one's template.
        manifest["default_egress_policy"] = json!({
            "selector_sha256": "d".repeat(64), "owner_only_verified": true,
            "has_listed_participants": false, "progress_updates": true, "deep_heartbeat": true,
            "work_notices": false, "deep_updates": null, "local_reply_mirror": true,
            "connected_assistant_label": null, "goal_footer_default": false,
            "reply_prefix": null, "max_reply_chars": null, "append_debug_footer": false,
            "footer_suppressed": false, "acknowledgement": null
        });
        std::fs::write(pki.path("manifest.json"), manifest.to_string()).unwrap();
        let route = pki.path("route.json");
        let fixture = Self { pki, store, route };
        fixture.select("core");
        fixture
    }

    fn select(&self, mode: &str) {
        self.select_cut(mode, 7);
    }

    fn select_cut(&self, mode: &str, cut: i64) {
        let config = json!({
            "format": ROUTE_FORMAT,
            "mode": mode,
            "handback": (mode == "legacy").then(|| json!({
                "cut_generation": cut,
                "bindings": {"fixture-binding": {"legacy_outbox": 0}},
            })),
            "handover": {
                "cut_generation": cut,
                "manifest_scope_sha256": "5".repeat(64),
                "bindings": {"fixture-binding": {"legacy_thread": "fixture-thread", "legacy_outbox": 0}},
            },
            "manifest": self.pki.path("manifest.json"),
            "listener": {
                "socket": self.pki.path("leaf.sock"),
                "certificate_chain": self.pki.path("core.pem"),
                "private_key": self.pki.path("core.key"),
                "client_ca": self.pki.path("leaf-ca.pem"),
            }
        });
        std::fs::write(&self.route, config.to_string()).unwrap();
    }

    async fn start(&self) -> WhatsAppRoute {
        WhatsAppRoute::start(self.store.clone(), &self.route).await
    }

    async fn owner(&self) -> Option<String> {
        self.store
            .whatsapp_route_report(ACCOUNT)
            .await
            .unwrap()
            .owner
    }

    async fn events(&self) -> i64 {
        let report = self.store.whatsapp_route_report(ACCOUNT).await.unwrap();
        report.ingress.values().sum()
    }
}

fn observation(epoch: &Value, event: &str, provider_class: &str, media: Value) -> Value {
    json!({
        "account_id": ACCOUNT, "chat_id": CHAT, "chat_kind": "group", "session_epoch": epoch,
        "event_id": event, "provider_message_id": format!("true_{event}_FIXTURE"),
        "sender_id": "owner@c.us", "from_me": false, "observed_at_ms": "1700000000000",
        "change": "message", "provider_class": provider_class, "media_kind": media
    })
}

fn completion(epoch: &Value, scope: &Value, event: &str, sequence: &Value, change: Value) -> Value {
    json!({
        "schema_version": 1, "kind": "inbound_event", "scope": scope, "session_epoch": epoch,
        "event_id": event, "provider_message_id": format!("true_{event}_FIXTURE"),
        "observed_at_ms": "1700000000000", "sender_id": "owner@c.us", "from_me": false,
        "sequence": sequence, "change": change
    })
}

/// Text plus one staged document, as the leaf sends them.
async fn deliver<S>(leaf: &mut S, epoch: &Value) -> (Value, Value)
where
    S: tokio::io::AsyncReadExt + tokio::io::AsyncWriteExt + Unpin,
{
    let text = call(
        leaf,
        "observe_inbound",
        observation(epoch, "text-1", "chat", Value::Null),
        &[],
    )
    .await
    .unwrap();
    let route = &text["value"];
    let admitted = call(
        leaf,
        "complete_inbound",
        completion(
            epoch,
            &route["scope"],
            "text-1",
            &route["sequence"],
            json!({"type":"message","text":"synthetic text","attachments":[]}),
        ),
        &[],
    )
    .await
    .unwrap();
    let media = call(
        leaf,
        "observe_inbound",
        observation(epoch, "doc-1", "document", json!("document")),
        &[],
    )
    .await
    .unwrap();
    let route = &media["value"];
    let bytes = b"synthetic document";
    let mut attachment = json!({
        "attachment_id": "file-1", "filename": "fixture.txt", "media_kind": "document",
        "media_type": "text/plain", "size_bytes": bytes.len().to_string(),
        "sha256": format!("{:x}", Sha256::digest(bytes))
    });
    let staged = call(
        leaf,
        "stage_attachment",
        json!({"scope": route["scope"], "session_epoch": epoch, "event_id": "doc-1", "attachment": attachment}),
        bytes,
    )
    .await
    .unwrap();
    attachment["content_ref"] = staged["value"].clone();
    let document = call(
        leaf,
        "complete_inbound",
        completion(
            epoch,
            &route["scope"],
            "doc-1",
            &route["sequence"],
            json!({"type":"message","text":"synthetic caption","attachments":[attachment]}),
        ),
        &[],
    )
    .await
    .unwrap();
    (admitted, document)
}

#[tokio::test]
async fn route_cut_reversal_and_repeat_keep_inbound_exactly_once() {
    let f = Fixture::new().await;
    let socket = f.pki.path("leaf.sock");

    // Cut: Core owns the account and the leaf completes text and media.
    let route = f.start().await;
    assert!(route.listening());
    assert_eq!(f.owner().await.as_deref(), Some("core"));
    let mut leaf = f.pki.connect(&socket, Some("leaf")).await.unwrap();
    let grant = call(
        &mut leaf,
        "grant_session",
        json!({"account_id": ACCOUNT}),
        &[],
    )
    .await
    .unwrap();
    assert_eq!(grant["ok"], true, "{grant}");
    let first = grant["value"]["session_epoch"].clone();
    let (text, document) = deliver(&mut leaf, &first).await;
    assert_eq!(text["value"]["disposition"]["state"], "admitted", "{text}");
    assert_eq!(
        document["value"]["disposition"]["state"], "admitted",
        "{document}"
    );
    drop(leaf);
    route.shutdown().await;
    assert!(!socket.exists());

    // Reversal: Legacy owns the account, no listener, and the old epoch is fenced.
    f.select("legacy");
    let reversed = f.start().await;
    assert!(!reversed.listening());
    assert!(!socket.exists());
    let report = f.store.whatsapp_route_report(ACCOUNT).await.unwrap();
    assert_eq!(report.owner.as_deref(), Some("legacy"));
    assert!(!report.transport_enabled);
    assert_eq!(report.ingress.get("admitted"), Some(&2));
    reversed.shutdown().await;

    // Repeat the cut: the leaf replays both events and Core returns the same receipts.
    // A re-cut needs a new cut: the reversal sealed the old one.
    f.select_cut("core", 8);
    let repeated = f.start().await;
    let mut leaf = f.pki.connect(&socket, Some("leaf")).await.unwrap();
    let grant = call(
        &mut leaf,
        "grant_session",
        json!({"account_id": ACCOUNT}),
        &[],
    )
    .await
    .unwrap();
    let third = grant["value"]["session_epoch"].clone();
    assert_ne!(third, first);
    let stale = call(
        &mut leaf,
        "observe_inbound",
        observation(&first, "text-1", "chat", Value::Null),
        &[],
    )
    .await
    .unwrap();
    assert_eq!(stale["ok"], false);
    let (replayed_text, replayed_document) = deliver(&mut leaf, &third).await;
    assert_eq!(replayed_text["value"], text["value"]);
    assert_eq!(replayed_document["value"], document["value"]);
    assert_eq!(f.events().await, 2);
    let report = f.store.whatsapp_route_report(ACCOUNT).await.unwrap();
    assert_eq!(report.ingress.get("admitted"), Some(&2));
    drop(leaf);
    repeated.shutdown().await;
}

#[tokio::test]
async fn route_refusals_leave_the_account_and_socket_untouched() {
    let f = Fixture::new().await;
    let socket = f.pki.path("leaf.sock");
    // A bad listener key refuses the cut before the owner moves.
    std::fs::set_permissions(
        f.pki.path("core.key"),
        std::os::unix::fs::PermissionsExt::from_mode(0o644),
    )
    .unwrap();
    let refused = f.start().await;
    assert!(!refused.listening());
    assert_eq!(f.owner().await.as_deref(), Some("legacy"));
    assert!(!socket.exists());
    std::fs::set_permissions(
        f.pki.path("core.key"),
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )
    .unwrap();

    // A manifest that contradicts the enrolled rows refuses as a whole.
    let mut manifest: Value =
        serde_json::from_slice(&std::fs::read(f.pki.path("manifest.json")).unwrap()).unwrap();
    manifest["bindings"][0]["chat_id"] = json!("other-group@g.us");
    std::fs::write(f.pki.path("manifest.json"), manifest.to_string()).unwrap();
    assert!(matches!(
        apply(&f.store, &f.route).await.err(),
        Some("manifest_conflict")
    ));
    std::fs::write(&f.route, b"{\"format\":\"orkestr-whatsapp-route-v1\"}").unwrap();
    assert!(matches!(
        apply(&f.store, &f.route).await.err(),
        Some("config_invalid")
    ));
    assert_eq!(f.owner().await.as_deref(), Some("legacy"));
    assert_eq!(f.events().await, 0);
}

#[tokio::test]
async fn missing_rules_block_neither_the_cut_nor_the_reversal() {
    let f = Fixture::new().await;
    let path = f.pki.path("manifest.json");
    let mut manifest: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    manifest["bindings"][0]["instructions_path"] = json!(f.pki.path("private-rules.md"));
    std::fs::write(&path, manifest.to_string()).unwrap();
    let route = f.start().await;
    assert!(route.listening());
    route.shutdown().await;
    f.select("legacy");
    let (applied, listener) = apply(&f.store, &f.route).await.unwrap();
    assert!(listener.is_none());
    assert_eq!(applied.owner, RouteOwner::Legacy);
    assert_eq!(f.owner().await.as_deref(), Some("legacy"));
}

#[tokio::test]
async fn route_reverses_with_a_corrupt_manifest() {
    let f = Fixture::new().await;
    let route = f.start().await;
    assert!(route.listening());
    route.shutdown().await;
    f.select("legacy");
    std::fs::write(f.pki.path("manifest.json"), b"{").unwrap();

    let (applied, listener) = apply(&f.store, &f.route).await.unwrap();
    assert_eq!(applied.owner, RouteOwner::Legacy);
    assert!(applied.enrollment.is_none());
    assert!(listener.is_none());
    assert_eq!(f.owner().await.as_deref(), Some("legacy"));
}

#[tokio::test]
async fn route_reverses_with_an_unreadable_listener_key() {
    let f = Fixture::new().await;
    let route = f.start().await;
    assert!(route.listening());
    route.shutdown().await;
    f.select("legacy");
    std::fs::remove_file(f.pki.path("core.key")).unwrap();

    let (applied, listener) = apply(&f.store, &f.route).await.unwrap();
    assert_eq!(applied.owner, RouteOwner::Legacy);
    assert!(applied.enrollment.is_some());
    assert!(listener.is_none());
    assert_eq!(f.owner().await.as_deref(), Some("legacy"));
}

#[tokio::test(start_paused = true)]
async fn route_retries_transient_store_errors_with_backoff() {
    let start = tokio::time::Instant::now();
    let mut attempts = Vec::new();
    retry_store(|| {
        attempts.push(start.elapsed());
        std::future::ready(if attempts.len() < 4 {
            Err(StoreError::Unavailable)
        } else {
            Ok(())
        })
    })
    .await
    .unwrap();
    assert_eq!(attempts, [0, 1, 3, 7].map(Duration::from_secs));

    let mut attempts = 0;
    let result = retry_store(|| {
        attempts += 1;
        std::future::ready(Err::<(), _>(StoreError::Conflict))
    })
    .await;
    assert!(matches!(result, Err(StoreError::Conflict)));
    assert_eq!(attempts, 1);
}

#[tokio::test]
async fn route_reverses_with_only_legacy_mode() {
    let f = Fixture::new().await;
    let route = f.start().await;
    assert!(route.listening());
    route.shutdown().await;
    std::fs::write(&f.route, br#"{"mode":"legacy"}"#).unwrap();

    let (applied, listener) = apply(&f.store, &f.route).await.unwrap();
    assert_eq!(applied.owner, RouteOwner::Legacy);
    assert!(applied.enrollment.is_none());
    assert!(listener.is_none());
    assert_eq!(f.owner().await.as_deref(), Some("legacy"));
}

async fn unknown_attempt(f: &Fixture, age_ms: i64) -> sqlx::SqlitePool {
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    let db = SqlitePoolOptions::new()
        .connect_with(SqliteConnectOptions::new().filename(f.pki.path("core.sqlite3")))
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO automatic_reply_inputs(id,owner_id,conversation_id,source_namespace,
            source_identity,provenance_json,dormant,held)
         SELECT 'fixture-input',owner_id,conversation_id,'fixture','source','{}',0,0
         FROM whatsapp_ingress_bindings WHERE binding_id='fixture-binding'",
    )
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO whatsapp_sends(send_id,binding_id,binding_generation,permission_revision,
            automatic_reply_input_id,owner_id,conversation_id,account_id,chat_id,chat_kind,
            source_effect_id,part_index,sequence,action_json,action_sha256,state,created_ms,updated_ms)
         SELECT 'fixture-send',binding_id,grant_generation,0,'fixture-input',owner_id,conversation_id,
            account_id,chat_id,chat_kind,'fixture-effect',0,1,'{}',hex(zeroblob(32)),
            'terminal_unknown',0,unixepoch()*1000-?
         FROM whatsapp_ingress_bindings WHERE binding_id='fixture-binding'",
    ).bind(age_ms).execute(&db).await.unwrap();
    sqlx::query(
        "INSERT INTO whatsapp_send_attempts(attempt_id,send_id,attempt_number,account_id,chat_id,
            sender_epoch,state,created_ms,updated_ms)
         VALUES('fixture-attempt','fixture-send',1,?, ?,1,'unknown',0,0)",
    )
    .bind(ACCOUNT)
    .bind(CHAT)
    .execute(&db)
    .await
    .unwrap();
    db
}

#[tokio::test]
async fn route_listener_reconciles_a_correlated_provider_ack() {
    use tokio::io::AsyncWriteExt;
    let f = Fixture::new().await;
    let route = f.start().await;
    let db = unknown_attempt(&f, 0).await;
    let mut leaf = f
        .pki
        .connect(&f.pki.path("leaf.sock"), Some("leaf"))
        .await
        .unwrap();
    let grant = call(
        &mut leaf,
        "grant_session",
        json!({"account_id":ACCOUNT}),
        &[],
    )
    .await
    .unwrap();
    let epoch = &grant["value"]["session_epoch"];
    for (ack, correlation) in [(2, true), (3, false)] {
        let mut frame = json!({
            "kind":"provider_ack", "account_id":ACCOUNT, "chat_id":CHAT, "session_epoch":epoch,
            "provider_message_id":"fixture-provider", "observed_at_ms":"1234", "ack":ack,
        });
        if correlation {
            frame["binding_id"] = json!("fixture-binding");
            frame["send_id"] = json!("fixture-send");
            frame["attempt_id"] = json!("fixture-attempt");
        }
        let bytes = serde_json::to_vec(&frame).unwrap();
        leaf.write_u32(bytes.len() as u32).await.unwrap();
        leaf.write_u32(0).await.unwrap();
        leaf.write_all(&bytes).await.unwrap();
        // Wait for Core to consume the preceding ACK on the same connection.
        assert_eq!(
            call(
                &mut leaf,
                "observe_inbound",
                observation(epoch, "fixture", "chat", Value::Null),
                &[]
            )
            .await
            .unwrap()["ok"],
            true
        );
        let state: String =
            sqlx::query_scalar("SELECT state FROM whatsapp_sends WHERE send_id='fixture-send'")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(state, if correlation { "delivered" } else { "read" });
    }
    route.shutdown().await;
}

#[tokio::test]
async fn route_listener_posts_the_expired_unknown_without_a_later_send() {
    let f = Fixture::new().await;
    let route = f.start().await;
    let db = unknown_attempt(&f, 30 * 1000).await;
    let count = || {
        sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM conversation_posts WHERE request_key='unknown-released:fixture-send'",
    ).fetch_one(&db)
    };
    assert_eq!(count().await.unwrap(), 0);
    sqlx::query("UPDATE whatsapp_sends SET updated_ms=unixepoch()*1000-60000")
        .execute(&db)
        .await
        .unwrap();
    let tick = crate::whatsapp::listener::UNKNOWN_RELEASE_TICK;
    tokio::time::timeout(tick * 2, async {
        while count().await.unwrap() == 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    f.store.release_due_whatsapp_unknowns().await.unwrap();
    assert_eq!(count().await.unwrap(), 1);
    route.shutdown().await;
}

#[tokio::test]
async fn the_cut_enrolls_manifest_policies_and_a_legacy_start_does_not() {
    let f = Fixture::new().await;
    let path = f.pki.path("manifest.json");
    let mut manifest: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    manifest["bindings"][0]["egress_policy"] = json!({
        "selector_sha256": "c".repeat(64), "owner_only_verified": true,
        "has_listed_participants": false, "progress_updates": true, "deep_heartbeat": true,
        "work_notices": false, "deep_updates": null, "local_reply_mirror": true,
        "connected_assistant_label": null, "goal_footer_default": false,
        "reply_prefix": "fixture:", "max_reply_chars": null, "append_debug_footer": true,
        "footer_suppressed": false, "acknowledgement": null
    });
    std::fs::write(&path, manifest.to_string()).unwrap();
    let scope = orkestr_v2_store_sqlite::whatsapp_egress::SendScope {
        binding_id: "fixture-binding".into(),
        account_id: ACCOUNT.into(),
        chat_id: CHAT.into(),
        chat_kind: "group".into(),
    };

    f.select("legacy");
    f.start().await.shutdown().await;
    assert_eq!(f.owner().await.as_deref(), Some("legacy"));
    let policy = f.store.whatsapp_egress_policy(&scope).await.unwrap();
    assert_eq!(policy.revision, 0);

    f.select("core");
    let route = f.start().await;
    assert!(route.listening());
    let policy = f.store.whatsapp_egress_policy(&scope).await.unwrap();
    assert_eq!(policy.revision, 1);
    assert_eq!(
        policy.settings.presentation.reply_prefix.as_deref(),
        Some("fixture:")
    );
    route.shutdown().await;
    // A restart keeps the enrolled policy.
    let route = f.start().await;
    assert_eq!(
        f.store.whatsapp_egress_policy(&scope).await.unwrap(),
        policy
    );
    route.shutdown().await;
}

fn policy_json() -> Value {
    json!({
        "selector_sha256": "c".repeat(64), "owner_only_verified": true,
        "has_listed_participants": false, "progress_updates": true, "deep_heartbeat": true,
        "work_notices": false, "deep_updates": null, "local_reply_mirror": true,
        "connected_assistant_label": null, "goal_footer_default": false,
        "reply_prefix": "fixture:", "max_reply_chars": null, "append_debug_footer": true,
        "footer_suppressed": false, "acknowledgement": null
    })
}

#[tokio::test]
async fn a_policy_that_contradicts_its_binding_keeps_core_off() {
    let f = Fixture::new().await;
    let path = f.pki.path("manifest.json");
    let mut manifest: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    // Owner-only, yet the binding lists a member.
    manifest["bindings"][0]["egress_policy"] = policy_json();
    manifest["bindings"][0]["aliases"]
        .as_array_mut()
        .unwrap()
        .push(json!({"sender_id":"member@c.us","participant_id":"member","role":"member","label":"Member"}));
    std::fs::write(&path, manifest.to_string()).unwrap();
    f.select("core");
    let route = f.start().await;
    assert!(!route.listening());
    // The manifest is refused before anything is enrolled.
    assert_eq!(f.owner().await, None);
    route.shutdown().await;
}

#[tokio::test]
async fn a_policy_the_store_refuses_keeps_the_move_rolled_back() {
    let f = Fixture::new().await;
    let path = f.pki.path("manifest.json");
    let mut manifest: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    manifest["bindings"][0]["egress_policy"] = policy_json();
    std::fs::write(&path, manifest.to_string()).unwrap();
    f.select("core");
    f.start().await.shutdown().await;
    f.select("legacy");
    f.start().await.shutdown().await;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    let db = SqlitePoolOptions::new()
        .connect_with(SqliteConnectOptions::new().filename(f.pki.path("core.sqlite3")))
        .await
        .unwrap();
    // A stored policy of a newer binding generation than the live one.
    sqlx::query("UPDATE whatsapp_egress_policies SET binding_generation=99")
        .execute(&db)
        .await
        .unwrap();
    f.select("core");
    let route = f.start().await;
    assert!(!route.listening());
    assert_eq!(f.owner().await.as_deref(), Some("legacy"));
    route.shutdown().await;
}

/// Three linked chats: 0 is read by the owner only, 1 has listed participants,
/// 2 has another owner-only policy. `unreadable` names those without a file.
/// `linked_twice`: a shared group is linked to chat 0's conversation as well.
async fn unreadable_rules(unreadable: &[usize], linked_twice: bool) {
    let f = Fixture::new().await;
    let db = sqlx::SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new().filename(f.pki.path("core.sqlite3")),
    )
    .await
    .unwrap();
    let (owner, _) = f
        .store
        .credentials("synthetic-owner")
        .await
        .unwrap()
        .unwrap();
    let path = f.pki.path("manifest.json");
    let mut manifest: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let mut route: Value = serde_json::from_slice(&std::fs::read(&f.route).unwrap()).unwrap();
    let mut chats = Vec::new();
    for chat in 0..3 {
        let mut binding = manifest["bindings"][0].clone();
        if chat > 0 {
            let id = uuid::Uuid::new_v4().to_string();
            sqlx::query("INSERT INTO conversations(id,owner_id,standalone) VALUES(?,?,1)")
                .bind(&id)
                .bind(owner.to_string())
                .execute(&db)
                .await
                .unwrap();
            binding["conversation_id"] = json!(id);
        }
        let id = format!("binding-{chat}");
        binding["binding_id"] = json!(id);
        binding["chat_id"] = json!(format!("fixture-{chat}@g.us"));
        binding["instructions_path"] = json!(f.pki.path(&format!("rules-{chat}.md")));
        let mut policy = manifest["default_egress_policy"].clone();
        policy["owner_only_verified"] = json!(chat != 1);
        policy["has_listed_participants"] = json!(chat == 1);
        binding["egress_policy"] = policy;
        if !unreadable.contains(&chat) {
            std::fs::write(f.pki.path(&format!("rules-{chat}.md")), b"rules").unwrap();
        }
        route["handover"]["bindings"][&id] =
            json!({"legacy_thread": format!("fixture-thread-{chat}"), "legacy_outbox": 0});
        chats.push(binding);
    }
    route["handover"]["bindings"]
        .as_object_mut()
        .unwrap()
        .remove("fixture-binding");
    manifest["bindings"] = json!(chats);
    std::fs::write(&path, manifest.to_string()).unwrap();
    std::fs::write(&f.route, route.to_string()).unwrap();

    let started = f.start().await;
    assert!(started.listening());
    if linked_twice {
        sqlx::query(
            "INSERT INTO whatsapp_ingress_bindings(binding_id,account_id,chat_id,chat_kind,owner_id,
                 conversation_id,state,pending_limit,attachments_enabled,read_receipts_enabled)
             SELECT 'shared',account_id,'fixture-shared@g.us',chat_kind,owner_id,conversation_id,
                 state,pending_limit,attachments_enabled,read_receipts_enabled
             FROM whatsapp_ingress_bindings WHERE binding_id='binding-0'",
        )
        .execute(&db)
        .await
        .unwrap();
    }
    let mut leaf = f
        .pki
        .connect(&f.pki.path("leaf.sock"), Some("leaf"))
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
    let epoch = grant["value"]["session_epoch"].clone();
    for (n, word) in ["/help", "first", "second"].iter().enumerate() {
        for chat in 0..3 {
            let event = format!("event-{chat}-{n}");
            let mut seen = observation(&epoch, &event, "chat", Value::Null);
            seen["chat_id"] = json!(format!("fixture-{chat}@g.us"));
            let reserved = call(&mut leaf, "observe_inbound", seen, &[]).await.unwrap();
            let done = completion(
                &epoch,
                &reserved["value"]["scope"],
                &event,
                &reserved["value"]["sequence"],
                json!({"type":"message","text":word,"attachments":[]}),
            );
            let done = call(&mut leaf, "complete_inbound", done, &[])
                .await
                .unwrap();
            // A command needs no rules while nothing waits ahead of it.
            let held = n > 0 && unreadable.contains(&chat);
            assert_eq!(
                done["value"]["disposition"]["state"],
                if held { "held" } else { "admitted" },
                "{chat} {word}: {done}"
            );
        }
    }
    let words = |chat: usize| {
        let conversation = chats[chat]["conversation_id"].as_str().unwrap().to_owned();
        let db = db.clone();
        async move {
            sqlx::query_scalar::<_, String>(
                "SELECT text FROM messages WHERE conversation_id=? ORDER BY sequence",
            )
            .bind(conversation)
            .fetch_all(&db)
            .await
            .unwrap()
        }
    };
    let firing = || async {
        sqlx::query_scalar::<_, String>(
            "SELECT name FROM operator_alerts WHERE source='whatsapp:chat-rules'
             AND state='firing' AND action_item=1 ORDER BY name",
        )
        .fetch_all(&db)
        .await
        .unwrap()
    };
    let posts = || async {
        sqlx::query_scalar::<_, String>(
            "SELECT conversation_id FROM conversation_posts
             WHERE request_key LIKE 'chat-rules-waiting:%' ORDER BY rowid",
        )
        .fetch_all(&db)
        .await
        .unwrap()
    };
    // Every pass and every start finds the same outage once.
    for _ in 0..2 {
        f.store.watch_whatsapp_chat_rules().await.unwrap();
    }
    drop(leaf);
    started.shutdown().await;
    let started = f.start().await;
    assert!(started.listening());
    f.store.watch_whatsapp_chat_rules().await.unwrap();
    let names: Vec<_> = unreadable.iter().map(|n| format!("binding-{n}")).collect();
    assert_eq!(firing().await, names);
    let mut told: Vec<_> = unreadable
        .iter()
        .filter(|chat| **chat != 1 && !linked_twice)
        .map(|chat| chats[*chat]["conversation_id"].as_str().unwrap().to_owned())
        .collect();
    let mut got = posts().await;
    told.sort();
    got.sort();
    assert_eq!(got, told, "the owner's own chats, once each");
    for chat in unreadable {
        assert_eq!(words(*chat).await.len(), 1);
    }

    // The file is back: without a restart the messages go on in order.
    for chat in unreadable {
        std::fs::write(f.pki.path(&format!("rules-{chat}.md")), b"rules").unwrap();
    }
    f.store.watch_whatsapp_chat_rules().await.unwrap();
    assert!(firing().await.is_empty());
    for chat in 0..3 {
        let words = words(chat).await;
        assert_eq!(words.len(), 3, "{words:?}");
        for (text, end) in words[1..].iter().zip(["first", "second"]) {
            assert!(
                text.starts_with("[Chat rules v") && text.ends_with(end),
                "{text}"
            );
        }
    }
    started.shutdown().await;
}

#[tokio::test]
async fn one_unreadable_rules_file_holds_only_its_chat() {
    unreadable_rules(&[0], false).await;
}

#[tokio::test]
async fn a_conversation_with_a_shared_link_too_gets_no_notice() {
    unreadable_rules(&[0], true).await;
}

#[tokio::test]
async fn a_shared_chat_gets_no_notice_about_its_rules() {
    unreadable_rules(&[1], false).await;
}

#[tokio::test]
async fn all_rules_files_unreadable_still_starts_the_route() {
    unreadable_rules(&[0, 1, 2], false).await;
}
