//! The acknowledgement observer slice queues one plain acknowledgement for
//! an owner input that nothing covers, through the binding's egress store.
use super::fixture::Case;
use orkestr_v2_contracts::ConversationSettings;
use orkestr_v2_server::whatsapp_egress::{
    acknowledgement,
    adapter_exports::{Audience, ExportIdentity},
    observer::{self, replay::ReplayView, BindingPolicy, ObserverState},
    sources::{Binding, GoalsLine, RelaySettings},
};
use orkestr_v2_server::whatsapp_rendering::DebugFooter;
use orkestr_v2_store_sqlite::whatsapp_egress::SendScope;
use serde_json::json;
use sqlx::{sqlite::SqliteConnectOptions, Connection, SqliteConnection};

fn relay() -> RelaySettings {
    RelaySettings {
        reply_prefix: "fixture:".into(),
        limit: 40_000,
        append_debug_footer: true,
        footer_suppressed: false,
    }
}

#[tokio::test]
async fn acknowledgement_is_queued_once_in_the_input_language() {
    let c = Case::new(true).await;
    let wire = c.provision_whatsapp().await;
    let scope = SendScope {
        binding_id: wire.binding_id.as_str().into(),
        account_id: wire.account_id.as_str().into(),
        chat_id: wire.chat_id.as_str().into(),
        chat_kind: "group".into(),
    };
    let mut policy = BindingPolicy::new(relay(), 0);
    policy.acknowledgement = Some(json!({
        "text": "Got it, on it.", "queuedText": "Got it, queued.", "language": "en", "sinceMs": 0,
        "group": {"deterministicAcknowledgement": true},
    }));
    let binding = observer::Binding {
        sources: Binding {
            store: &c.store,
            producer_store: &c.bound,
            credential: &c.token,
            producer: &c.producer,
            scope,
            owner: c.owner.clone(),
            conversation: c.conversation.clone(),
            audience: Audience { scrub_paths: false },
            routine: false,
            goals: GoalsLine::Fixed(None),
            settings: ConversationSettings::defaults(c.conversation.clone()),
            agent: ExportIdentity::default(),
            relay: relay(),
            footer: DebugFooter::default(),
            attachment_export: None,
            work_notices: false,
        },
        policy,
        export_root: None,
    };
    let now = 1_800_000_030_000_i64;
    let view = ReplayView::from_script(&json!({
        "GET /whatsapp-inputs?after_sequence=0&limit=50": {"body": {"inputs": [
            {"message_id": "m-owner", "event_id": "e-owner", "sequence": 5,
             "observed_at_ms": now - 25_000, "author_role": "owner"},
            {"message_id": "m-member", "event_id": "e-member", "sequence": 6,
             "observed_at_ms": now - 25_000, "author_role": "member"}]}},
        "GET /whatsapp-inputs?after_sequence=6&limit=50": {"body": {"inputs": []}},
        "GET ?after=4&limit=1": {"body": {"messages": [
            {"message_id": "m-owner", "text": "Kannst du das bitte prüfen"}]}},
        "GET ?after=5&limit=1": {"body": {"messages": [
            {"message_id": "m-member", "text": "Can you check"}]}},
        "__journal__": [],
    }));
    let mut state = ObserverState::default();
    let report = observer::drive_binding(&binding, &view, &mut state, now, 0)
        .await
        .unwrap();
    let identity = acknowledgement::identity("m-owner");
    assert!(
        report.queued.contains(&("relay_working_ack", identity)),
        "{report:?}"
    );
    let again = observer::drive_binding(&binding, &view, &mut state, now + 1000, 1000)
        .await
        .unwrap();
    assert!(!again
        .queued
        .iter()
        .any(|(kind, _)| *kind == "relay_working_ack"));
    let mut db = SqliteConnection::connect_with(
        &SqliteConnectOptions::new().filename(c.root.join("core.sqlite3")),
    )
    .await
    .unwrap();
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT source_effect_id, json_extract(action_json,'$.text') FROM whatsapp_sends ORDER BY sequence",
    )
    .fetch_all(&mut db)
    .await
    .unwrap();
    db.close().await.unwrap();
    assert_eq!(
        rows,
        vec![(
            format!("whatsapp-egress:relay_working_ack:{identity}"),
            acknowledgement::TEXTS[2].2.to_owned()
        )]
    );
    c.cleanup().await;
}

#[tokio::test]
async fn work_slice_queues_a_started_line_through_the_gate() {
    let c = Case::new(true).await;
    let wire = c.provision_whatsapp().await;
    let scope = SendScope {
        binding_id: wire.binding_id.as_str().into(),
        account_id: wire.account_id.as_str().into(),
        chat_id: wire.chat_id.as_str().into(),
        chat_kind: "group".into(),
    };
    let mut policy = BindingPolicy::new(relay(), 0);
    policy.work_notices = true;
    policy.owner_only_verified = true;
    let mut sources = Binding {
        store: &c.store,
        producer_store: &c.bound,
        credential: &c.token,
        producer: &c.producer,
        scope,
        owner: c.owner.clone(),
        conversation: c.conversation.clone(),
        audience: Audience { scrub_paths: false },
        routine: false,
        goals: GoalsLine::Fixed(None),
        settings: ConversationSettings::defaults(c.conversation.clone()),
        agent: ExportIdentity::default(),
        relay: relay(),
        footer: DebugFooter::default(),
        attachment_export: None,
        work_notices: true,
    };
    sources.relay.append_debug_footer = false;
    let binding = observer::Binding {
        sources,
        policy,
        export_root: None,
    };
    let now = 1_800_000_000_000_i64;
    let view = ReplayView::from_script(&json!({
        "GET /ledger/whatsapp-activity": {"body": {
            "conversation_id": c.conversation.to_string(),
            "rows": [{"task": "7a5c0000-0000-4000-8000-000000000001", "state": "running",
                      "title": "Build the image", "expires_ms": now + 600_000}]}},
        "GET /whatsapp-inputs?after_sequence=0&limit=50": {"body": {"inputs": []}},
    }));
    let mut state = ObserverState::default();
    let report = observer::drive_binding(&binding, &view, &mut state, now, 0)
        .await
        .unwrap();
    let queued: Vec<_> = report
        .queued
        .iter()
        .filter(|(kind, _)| *kind == "work_notice")
        .collect();
    assert_eq!(queued.len(), 1, "{report:?}");
    // The next read waits for the poll interval.
    let again = observer::drive_binding(&binding, &view, &mut state, now + 1000, 1000)
        .await
        .unwrap();
    assert!(again.queued.is_empty(), "{again:?}");
    let mut db = SqliteConnection::connect_with(
        &SqliteConnectOptions::new().filename(c.root.join("core.sqlite3")),
    )
    .await
    .unwrap();
    let texts: Vec<(String,)> =
        sqlx::query_as("SELECT json_extract(action_json,'$.text') FROM whatsapp_sends")
            .fetch_all(&mut db)
            .await
            .unwrap();
    db.close().await.unwrap();
    assert_eq!(
        texts,
        vec![("fixture: 🔵 Started · Build the image".to_owned(),)]
    );
    c.cleanup().await;
}
