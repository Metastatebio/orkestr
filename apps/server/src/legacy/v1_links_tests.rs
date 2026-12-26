use super::*;
use crate::conversation_resources_http::tests::{case, send, Case};
use orkestr_v2_contracts::{ArchivedImportRequest, ArchivedMessage};
use serde_json::{json, Value};

const INSTANCE: &str = "ins_AAAAAAAAAAAAAAAAAAAAAA";
const OTHER_INSTANCE: &str = "ins_BBBBBBBBBBBBBBBBBBBBBA";
const GROUP_REF: &str = "thr_AAAAAAAAAAAAAAAAAAAAAQ";
const MIGRATED_REF: &str = "thr_AAAAAAAAAAAAAAAAAAAAAw";
const UNKNOWN_REF: &str = "thr_AAAAAAAAAAAAAAAAAAAABQ";

fn with_ref(mut thread: Value, reference: &str) -> Value {
    thread["publicRef"] = json!(reference);
    thread["canonicalPath"] = json!(format!("/instance/{INSTANCE}/thread/{reference}"));
    thread
}
fn group(id: &str) -> Value {
    json!({"id": id, "name": "Synthetic group", "lastActivityAt": "2026-01-01T00:00:00Z",
        "binding": {"connector": "whatsapp", "enabled": true, "chatId": "000@g.us"}})
}
/// Synthetic V1 registry: a group and a migrated group, each with a synthetic public reference.
fn registry() -> Value {
    json!({"threads": [
        with_ref(group("synthetic-group"), GROUP_REF),
        with_ref(group("synthetic-migrated"), MIGRATED_REF),
    ]})
}

/// Moves the V1 thread into the case's conversation.
async fn import(case: &Case, thread: &str) {
    let store = &case.state.store;
    let owner = store.credentials("synthetic-owner").await.unwrap().unwrap();
    store
        .import_archived_history(
            &case.bearer,
            &owner.0,
            &case.conversation,
            &ArchivedImportRequest {
                source_instance: "synthetic-v1".into(),
                source_thread_id: thread.into(),
                snapshot_id: format!("snapshot-{thread}"),
                messages: vec![ArchivedMessage {
                    source_message_id: format!("{thread}-message"),
                    source_position: 1,
                    source_cursor: 1,
                    role: "user".into(),
                    phase: None,
                    state: Some("completed".into()),
                    source_kind: None,
                    created_at: None,
                    updated_at: None,
                    text: "Synthetic archived message".into(),
                    attachments: vec![],
                }],
            },
        )
        .await
        .unwrap();
}

#[test]
fn targets_prefer_the_migrated_conversation() {
    let threads = sidebar_v1::parse_registry(&registry()).unwrap();
    assert_eq!(threads[0].public_ref.as_deref(), Some(GROUP_REF));
    assert_eq!(threads[0].instance_ref.as_deref(), Some(INSTANCE));
    let migrated = ConversationId(Uuid::from_u128(7));
    let conversations = HashMap::from([("synthetic-migrated".to_string(), migrated.clone())]);
    assert_eq!(
        target(&threads, &conversations, MIGRATED_REF, Some(INSTANCE)),
        Some(V1LinkTarget::Conversation {
            conversation_id: migrated.clone()
        })
    );
    // Another instance, a thread without a conversation or an unknown reference: nothing.
    assert_eq!(
        target(&threads, &conversations, MIGRATED_REF, Some(OTHER_INSTANCE)),
        None
    );
    assert_eq!(target(&threads, &conversations, GROUP_REF, None), None);
    assert_eq!(target(&threads, &conversations, UNKNOWN_REF, None), None);
}

#[tokio::test]
async fn old_v1_links_redirect_and_resolve_for_the_owner() {
    let mut case = case().await;
    let auth = case.auth();
    // The page route only redirects to a UI fragment, without authentication.
    let response = redirect(Path((INSTANCE.to_owned(), GROUP_REF.to_owned()))).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers()[header::LOCATION],
        format!("/#v1-link/{INSTANCE}/{GROUP_REF}").as_str()
    );
    for (instance, thread) in [(INSTANCE, "thr_short"), ("ins_x", GROUP_REF)] {
        let response = redirect(Path((instance.to_owned(), thread.to_owned()))).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    let (status, _) = send(
        &case.state,
        "GET",
        &format!("/instance/{INSTANCE}/thread/{GROUP_REF}"),
        &[],
        "",
    )
    .await;
    assert_eq!(status, 303, "the route is mounted");

    let path = |reference: &str| format!("/api/v2/v1-links/{reference}?instance={INSTANCE}");
    // Without the V1 client nothing resolves.
    let (status, _) = send(&case.state, "GET", &path(GROUP_REF), &[&auth], "").await;
    assert_eq!(status, 404);
    import(&case, "synthetic-migrated").await;
    case.state.desktop_broker = Some(desktop_broker::Broker::saved(registry()));
    let (status, found) = send(&case.state, "GET", &path(MIGRATED_REF), &[&auth], "").await;
    assert_eq!(status, 200, "{found}");
    assert_eq!(
        found,
        json!({"kind": "conversation", "conversation_id": case.conversation})
    );
    for missing in [GROUP_REF, UNKNOWN_REF, "thr_bad"] {
        let (status, _) = send(&case.state, "GET", &path(missing), &[&auth], "").await;
        assert_eq!(status, 404, "{missing}");
    }
    let (status, _) = send(&case.state, "GET", &path(GROUP_REF), &[], "").await;
    assert_eq!(status, 401);
    case.finish().await;
}

/// With the older runtime off, its saved registry keeps names, icons and links without a connection.
#[tokio::test]
async fn a_saved_registry_answers_without_the_older_runtime() {
    use std::os::unix::fs::PermissionsExt;
    let mut case = case().await;
    let auth = case.auth();
    let folder = std::env::temp_dir().join(format!("saved-registry-{}", Uuid::new_v4()));
    std::fs::create_dir(&folder).unwrap();
    let put = |name: &str, body: Value| {
        let file = folder.join(name);
        std::fs::write(&file, body.to_string()).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        file
    };
    let v1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", v1.local_addr().unwrap());
    let config = put(
        "desktop_broker.json",
        json!({"v1_url": url, "bearer_token": "synthetic-token-0123456789"}),
    );
    let asks_v1 = |broker: desktop_broker::Broker| {
        let v1 = &v1;
        async move {
            tokio::select! {
                _ = v1.accept() => true,
                _ = broker.read("/api/threads/summary", 1024) => false,
            }
        }
    };
    let load = || desktop_broker::Broker::load(&config).unwrap_or_else(|e| panic!("{e}"));
    // Without a saved list Core reads V1 as before.
    assert!(asks_v1(load()).await);
    // With one it never does, whatever state the file is in, and it always starts.
    let saved = put("v1-registry.json", json!({"saved_registry": {}}));
    assert!(!asks_v1(load()).await);
    std::fs::write(&saved, "{damaged").unwrap();
    assert!(!asks_v1(load()).await);
    put("v1-registry.json", json!({"saved_registry": registry()}));
    std::fs::set_permissions(&saved, std::fs::Permissions::from_mode(0o644)).unwrap();
    let (_, empty) = load().read("/api/threads/summary", 1024).await.unwrap();
    assert_eq!(empty, json!({"threads": []}));
    std::fs::set_permissions(&saved, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::remove_file(&config).unwrap();
    assert!(!asks_v1(load()).await);
    let broker = load();
    std::fs::remove_dir_all(&folder).unwrap();
    // Everything but the registry itself is gone.
    assert!(broker.read("/api/threads/x/messages", 1024).await.is_err());
    import(&case, "synthetic-migrated").await;
    case.state.desktop_broker = Some(Arc::new(broker));

    let link = format!("/api/v2/v1-links/{MIGRATED_REF}?instance={INSTANCE}");
    let (status, found) = send(&case.state, "GET", &link, &[&auth], "").await;
    assert_eq!(status, 200, "{found}");
    assert_eq!(found["kind"], "conversation");
    let (status, page) = send(&case.state, "GET", "/api/v2/sidebar", &[&auth], "").await;
    assert_eq!(status, 200, "{page}");
    assert_eq!(page["entries"][0]["whatsapp"], "Synthetic group");
    case.finish().await;
}
