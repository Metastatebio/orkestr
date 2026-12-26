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
    case.state.v1_threads = sidebar_v1::saved(registry());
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

/// The saved registry keeps old links. An unusable one never stops Core.
#[tokio::test]
async fn the_saved_registry_is_a_private_file_and_never_stops_the_start() {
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
    let config = folder.join("desktop_broker.json");
    let count = || sidebar_v1::load(&config).len();
    assert_eq!(count(), 0, "missing");
    let saved = put("v1-registry.json", json!({"saved_registry": {}}));
    assert_eq!(count(), 0, "no list");
    std::fs::write(&saved, "{damaged").unwrap();
    assert_eq!(count(), 0, "damaged");
    put("v1-registry.json", json!({"saved_registry": registry()}));
    std::fs::set_permissions(&saved, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(count(), 0, "readable by others");
    std::fs::set_permissions(&saved, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(count() > 0);
    case.state = case.state.clone().with_saved_v1_threads(&config);
    std::fs::remove_dir_all(&folder).unwrap();
    import(&case, "synthetic-migrated").await;

    let link = format!("/api/v2/v1-links/{MIGRATED_REF}?instance={INSTANCE}");
    let (status, found) = send(&case.state, "GET", &link, &[&auth], "").await;
    assert_eq!(status, 200, "{found}");
    assert_eq!(found["kind"], "conversation");
    let (status, page) = send(&case.state, "GET", "/api/v2/sidebar", &[&auth], "").await;
    assert_eq!(status, 200, "{page}");
    // The sidebar takes the mark and the name from Core alone.
    assert_eq!(page["entries"][0].get("whatsapp"), None);
    case.finish().await;
}
