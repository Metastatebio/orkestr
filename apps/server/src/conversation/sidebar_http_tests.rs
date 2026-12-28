use super::*;
use crate::conversation_resources_http::tests::{case, send};
use serde_json::{json, Value};

fn row(name: &str, at: Option<&str>) -> SidebarConversation {
    SidebarConversation {
        conversation_id: ConversationId(Uuid::new_v4()),
        name: name.into(),
        sequence: 4,
        last_event_at: at.map(str::to_owned),
        last_archived_at: None,
        unread: 2,
        preview: Some((
            SidebarAuthor::Assistant,
            "[WhatsApp: x]\n\nSynthetic   reply".into(),
        )),
        source_thread_id: None,
        lineage: None,
        whatsapp: false,
    }
}
fn native(row: SidebarConversation) -> Native {
    Native {
        row,
        activity: SidebarActivity::default(),
    }
}
fn by_key<'a>(page: &'a SidebarPage, key: &str) -> &'a SidebarEntry {
    page.entries.iter().find(|e| e.key == key).unwrap()
}

fn lineage(thread: &str, parent: Option<&str>) -> Option<ConversationLineage> {
    Some(ConversationLineage {
        source_instance: "synthetic-v1".into(),
        source_thread_id: thread.into(),
        source_parent_thread_id: parent.map(str::to_owned),
    })
}

#[test]
fn composes_conversations_in_activity_order_and_never_a_v1_thread() {
    let plain = row("Synthetic native", Some("2026-01-02T12:00:00.000Z"));
    let mut imported = row("Synthetic imported group", None);
    imported.source_thread_id = Some("group-imported".into());
    imported.last_archived_at = Some("2026-01-05T00:00:00.000Z".into());
    // Its parent thread has no conversation, so it stays at the top level.
    let mut sub = row(
        "Synthetic imported worker",
        Some("2026-01-06T00:00:00.000Z"),
    );
    sub.lineage = lineage("imported-worker", Some("group-quiet"));
    let expected = [
        format!("v2:{}", sub.conversation_id),
        format!("v2:{}", imported.conversation_id),
        format!("v2:{}", plain.conversation_id),
    ];
    let page = compose(vec![native(plain), native(imported), native(sub)], false, 1);
    assert!(page.is_valid());
    let keys: Vec<&str> = page.entries.iter().map(|e| e.key.as_str()).collect();
    assert_eq!(keys, expected);
    assert_eq!(by_key(&page, &expected[0]).parent_key, None);
    let plain = by_key(&page, &expected[2]);
    assert_eq!(plain.preview.as_ref().unwrap().text, "Synthetic reply");
    assert_eq!(plain.unread, 2);
}

#[test]
fn a_whatsapp_chat_carries_its_own_name_and_a_sub_chat_its_parent() {
    let mut group = row("Synthetic group", Some("2026-01-01T00:00:00Z"));
    group.source_thread_id = Some("group".into());
    group.whatsapp = true;
    let mut child = row("Synthetic worker", Some("2026-01-02T00:00:00Z"));
    child.lineage = lineage("worker", Some("group"));
    let group_key = format!("v2:{}", group.conversation_id);
    let child_key = format!("v2:{}", child.conversation_id);
    let page = compose(vec![native(group), native(child)], false, 1);
    assert!(page.is_valid());
    let group = by_key(&page, &group_key);
    assert_eq!(group.whatsapp.as_deref(), Some("Synthetic group"));
    assert_eq!(group.v1_thread_id.as_deref(), Some("group"));
    let child = by_key(&page, &child_key);
    assert_eq!(child.whatsapp, None);
    assert_eq!(child.parent_key.as_deref(), Some(group_key.as_str()));
}

#[test]
fn activity_comes_from_window_and_run_states() {
    let role = |phase| LiveRole {
        run_id: None,
        phase,
        observed_at_ms: 1,
    };
    let worker = |state| LiveWorker {
        run_id: RunId(Uuid::new_v4()),
        session_id: SessionId(Uuid::new_v4()),
        parent_run_id: RunId(Uuid::new_v4()),
        state,
        recovery: WorkerRecoveryDisposition::CurrentIncarnation,
    };
    let window = |state| LiveWindow {
        window_id: Uuid::new_v4(),
        generation: 1,
        state,
        opened_at_ms: 1,
        work_deadline_ms: 2,
        expires_at_ms: 3,
    };
    let mut live = LiveConversation {
        conversation_id: ConversationId(Uuid::new_v4()),
        name: "Synthetic".into(),
        window: Some(window(ExecutionWindowState::Active)),
        fast: Some(role(ExecutionPhase::Running)),
        deep: Some(role(ExecutionPhase::Completed)),
        workers: vec![
            worker(RunState::Running),
            worker(RunState::Succeeded),
            worker(RunState::Starting),
        ],
        partial: false,
    };
    assert_eq!(
        activity(&live),
        SidebarActivity {
            fast: true,
            deep: false,
            workers: 2
        }
    );
    live.fast = Some(role(ExecutionPhase::AwaitingAcceptance));
    live.workers.clear();
    assert!(!activity(&live).active());
    live.window = Some(window(ExecutionWindowState::Opening));
    assert!(activity(&live).deep);
}

#[test]
fn previews_are_one_bounded_line_without_connector_headers() {
    assert_eq!(
        sidebar_v1::preview_text("[WhatsApp: group]\n\n  First   line \nsecond"),
        "First line"
    );
    let long = "x".repeat(400);
    let text = sidebar_v1::preview_text(&long);
    assert_eq!(text.chars().count(), SIDEBAR_PREVIEW_MAX);
    assert!(text.ends_with('…'));
    assert!(sidebar_v1::preview(SidebarAuthor::Owner, "\n \n").is_none());
}

thread_local! {
    /// Per-conversation live reads made by this thread's sidebar requests.
    pub(crate) static LIVE_ROW_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[tokio::test]
async fn sidebar_reads_live_state_only_for_open_windows() {
    let case = case().await;
    let credential = format!("browser:{}", case.cookie);
    for n in 0..3 {
        case.state
            .store
            .create_conversation_authenticated(
                &credential,
                &orkestr_v2_contracts::ConversationInput {
                    client_request_id: format!("sidebar-batch-{n}"),
                    name: format!("Synthetic {n}"),
                },
            )
            .await
            .unwrap();
    }
    LIVE_ROW_READS.with(|reads| reads.set(0));
    let auth = case.auth();
    let (status, page) = send(&case.state, "GET", "/api/v2/sidebar", &[&auth], "").await;
    assert_eq!(status, 200, "{page}");
    assert_eq!(page["entries"].as_array().unwrap().len(), 4);
    assert!(page["entries"]
        .as_array()
        .unwrap()
        .iter()
        .all(|entry| entry["activity"]["deep"] == json!(false)));
    // No conversation has an open window, so none needs its own live read.
    assert_eq!(LIVE_ROW_READS.with(|reads| reads.get()), 0);
    case.finish().await;
}

#[tokio::test]
async fn sidebar_reads_and_keeps_marks() {
    let case = case().await;
    let auth = case.auth();
    let (status, page) = send(&case.state, "GET", "/api/v2/sidebar", &[&auth], "").await;
    assert_eq!(status, 200);
    assert_eq!(page["entries"].as_array().unwrap().len(), 1);
    // Pages still open from before need these fields.
    assert_eq!(page["v1_status"], "ready");
    assert_eq!(page["entries"][0]["source"], "v2");
    assert_eq!(page["entries"][0]["read_only"], false);

    // Read marks name a conversation and never pass its sequence.
    for (key, marker) in [
        ("v1:group-quiet".to_owned(), 7),
        (format!("v2:{}", case.conversation), 99),
        ("v9:x".to_owned(), 1),
    ] {
        let (status, _) = send(
            &case.state,
            "PUT",
            "/api/v2/sidebar/read",
            &[&auth],
            &json!({"key": key, "marker": marker}).to_string(),
        )
        .await;
        assert_eq!(status, 400, "{key}");
    }

    // Lineage only for an imported source; unauthenticated reads fail.
    let (status, value) = send(
        &case.state,
        "PUT",
        &case.path("/lineage"),
        &[&auth],
        r#"{"source_instance":"synthetic-v1","source_thread_id":"imported-worker","source_parent_thread_id":"group-quiet"}"#,
    )
    .await;
    assert_eq!(
        (status, value["code"].as_str()),
        (409, Some("lineage_source_not_imported"))
    );
    let (status, _) = send(&case.state, "GET", "/api/v2/sidebar", &[], "").await;
    assert_eq!(status, 401);
    case.finish().await;
}

#[test]
fn visibility_hides_marked_entries_their_sub_chats_and_moved_v1_threads() {
    let plain = row("Synthetic native", Some("2026-01-02T12:00:00.000Z"));
    let mut moved = row("Synthetic quiet group", None);
    moved.source_thread_id = Some("group-quiet".into());
    let mut child = row("Synthetic imported worker", None);
    child.lineage = lineage("imported-worker", Some("group-quiet"));
    let [plain_key, moved_key, child_key] =
        [&plain, &moved, &child].map(|r| format!("v2:{}", r.conversation_id));
    let page = || {
        compose(
            [&plain, &moved, &child].map(|r| native(r.clone())).into(),
            false,
            1,
        )
    };
    let all = page();
    assert!(all.entries.iter().all(|e| !e.hidden));
    let hidden = BTreeSet::from(["v1:group-quiet".to_owned()]);
    let mut shown = page();
    apply_visibility(&mut shown, &hidden, false);
    assert_eq!(shown.entries.len(), 1);
    assert_eq!(shown.entries[0].key, plain_key);
    assert_eq!(shown.hidden_count, 2);
    assert!(shown.is_valid());
    let mut everything = page();
    apply_visibility(&mut everything, &hidden, true);
    assert_eq!(everything.entries.len(), 3);
    assert_eq!(everything.hidden_count, 2);
    assert!(by_key(&everything, &moved_key).hidden);
    assert!(by_key(&everything, &child_key).hidden);
    assert!(!by_key(&everything, &plain_key).hidden);
    assert!(everything.is_valid());
    // Nothing hidden: the page is unchanged.
    let mut same = page();
    apply_visibility(&mut same, &BTreeSet::new(), false);
    assert_eq!(same, all);
}

#[tokio::test]
async fn hidden_system_chats_leave_the_default_list_but_stay_reachable() {
    let case = case().await;
    let auth = case.auth();
    let key = format!("v2:{}", case.conversation);
    let put = |body: Value| {
        let (state, auth) = (case.state.clone(), auth.clone());
        async move {
            send(
                &state,
                "PUT",
                "/api/v2/sidebar/visibility",
                &[&auth],
                &body.to_string(),
            )
            .await
        }
    };
    let list = |query: &'static str| {
        let (state, auth) = (case.state.clone(), auth.clone());
        async move {
            let path = format!("/api/v2/sidebar{query}");
            let (status, page) = send(&state, "GET", &path, &[&auth], "").await;
            assert_eq!(status, 200, "{page}");
            let page: SidebarPage = serde_json::from_value(page).unwrap();
            assert!(page.is_valid());
            page
        }
    };
    let (status, body) =
        put(json!({"key": key, "hidden": true, "reason": "Synthetic health probe"})).await;
    assert_eq!((status, body["changed"].as_bool()), (200, Some(true)));
    // A mark on an old V1 thread stays possible.
    let (status, _) = put(json!({"key": "v1:group-quiet", "hidden": true})).await;
    assert_eq!(status, 200);
    // Invalid keys, a reason on show, unknown fields and unknown chats.
    for bad in [
        json!({"key": "v9:x", "hidden": true}),
        json!({"key": "v1:group-quiet", "hidden": false, "reason": "x"}),
        json!({"key": "v1:group-quiet", "hidden": true, "extra": 1}),
    ] {
        assert_eq!(put(bad.clone()).await.0, 400, "{bad}");
    }
    let unknown = format!("v2:{}", Uuid::new_v4());
    assert_eq!(put(json!({"key": unknown, "hidden": true})).await.0, 404);

    let page = list("").await;
    assert_eq!((page.entries.len(), page.hidden_count), (0, 1));
    let page = list("?include_hidden=true").await;
    assert_eq!(page.hidden_count, 1);
    assert!(by_key(&page, &key).hidden);
    let (status, _) = send(&case.state, "GET", "/api/v2/sidebar?other=1", &[&auth], "").await;
    assert_eq!(status, 400);
    let (status, _) = send(&case.state, "GET", &case.path(""), &[&auth], "").await;
    assert_eq!(status, 200, "still reachable");

    // Showing again restores the default list; unauthenticated writes fail.
    let (status, body) = put(json!({"key": key, "hidden": false})).await;
    assert_eq!((status, body["changed"].as_bool()), (200, Some(true)));
    let page = list("").await;
    assert_eq!((page.entries.len(), page.hidden_count), (1, 0));
    let (status, _) = send(
        &case.state,
        "PUT",
        "/api/v2/sidebar/visibility",
        &[],
        r#"{"key":"v1:group-quiet","hidden":true}"#,
    )
    .await;
    assert_eq!(status, 401);
    case.finish().await;
}
