use super::*;
use axum::body::{to_bytes, Body};
use axum::http::Request;
use orkestr_v2_contracts::{ConversationId, ConversationInput};
use orkestr_v2_store_sqlite::{
    mcp_oauth::{FilePermission, Grant, Permission, GRANT_TTL_MS, SCOPES},
    Store,
};
use tower::ServiceExt;

pub(super) struct TempDir(std::path::PathBuf);
impl TempDir {
    pub(super) fn path(&self) -> &std::path::Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(super) async fn fixture() -> (TempDir, AppState, Grant, String, ConversationId) {
    linked_fixture(false).await
}

/// One conversation of the V1 thread `thread-fixture`: linked by lineage or,
/// like a WhatsApp chat created on V1, by its provision only.
async fn linked_fixture(provisioned: bool) -> (TempDir, AppState, Grant, String, ConversationId) {
    let dir =
        TempDir(std::env::temp_dir().join(format!("mcp-bridge-fixture-{}", uuid::Uuid::new_v4())));
    std::fs::create_dir(dir.path()).unwrap();
    let store = Store::open(&dir.path().join("core.sqlite3")).await.unwrap();
    store.setup("synthetic-owner", "hash").await.unwrap();
    let owner = store
        .credentials("synthetic-owner")
        .await
        .unwrap()
        .unwrap()
        .0;
    let credential = "ab".repeat(32);
    store.save_session(&credential, &owner).await.unwrap();
    let conversation = store
        .create_conversation_authenticated(
            &credential,
            &ConversationInput {
                client_request_id: "fixture-thread".into(),
                name: "Fixture".into(),
            },
        )
        .await
        .unwrap()
        .0
        .conversation_id;
    let source_instance = "fixture-v1";
    let thread = "thread-fixture";
    let raw: Vec<Value> = serde_json::from_str(include_str!("operations.json")).unwrap();
    let updated = raw[0]["expected"]["threads"][0]["updatedAt"]
        .as_str()
        .unwrap();
    let final_message = raw[1]["expected"]["messages"][0]["id"].as_str().unwrap();
    use orkestr_v2_contracts::{ArchivedImportRequest, ArchivedMessage, ConversationLineage};
    let messages = [
        (
            "owner-message",
            "user",
            "webui",
            "Synthetic owner input",
            "2026-01-01T00:00:00.000Z",
        ),
        (
            final_message,
            "assistant",
            "codex",
            "Synthetic result",
            "2026-01-01T00:01:00.000Z",
        ),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (id, role, source, text, time))| ArchivedMessage {
        source_message_id: id.into(),
        source_position: index as i64 + 1,
        source_cursor: index as i64 + 1,
        role: role.into(),
        phase: None,
        state: Some("completed".into()),
        source_kind: Some(format!("v1:0:{source}")),
        created_at: Some(time.into()),
        updated_at: Some(updated.into()),
        text: text.into(),
        attachments: Vec::new(),
    })
    .collect();
    store
        .import_archived_history(
            &credential,
            &owner,
            &conversation,
            &ArchivedImportRequest {
                source_instance: source_instance.into(),
                source_thread_id: thread.into(),
                snapshot_id: "fixture-snapshot".into(),
                messages,
            },
        )
        .await
        .unwrap();
    let mut db = <sqlx::SqliteConnection as sqlx::Connection>::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new().filename(dir.path().join("core.sqlite3")),
    )
    .await
    .unwrap();
    // The pinned answers know one thread: hide the conversation every owner starts with.
    sqlx::query(
        "INSERT INTO sidebar_hidden_entries(owner_id,entry_key,hidden_at_ms)
         SELECT owner_id,'v2:'||id,1 FROM conversations WHERE standalone=0",
    )
    .execute(&mut db)
    .await
    .unwrap();
    if provisioned {
        sqlx::query(
            "INSERT INTO whatsapp_chat_provisions(owner_id,request_key,conversation_id,name,v1_thread_id,
                remote_thread_id,stage,created_at_ms,updated_at_ms) VALUES(?,?,?,'Fixture',?,?,6,1,1)",
        )
        .bind(owner.to_string())
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(conversation.to_string())
        .bind(thread)
        .bind(uuid::Uuid::new_v4().to_string())
        .execute(&mut db)
        .await
        .unwrap();
    } else {
        store
            .record_conversation_lineage(
                &credential,
                &owner,
                &conversation,
                &ConversationLineage {
                    source_instance: source_instance.into(),
                    source_thread_id: thread.into(),
                    source_parent_thread_id: None,
                },
            )
            .await
            .unwrap();
    }
    let cursor = raw[0]["expected"]["changesCursor"].as_str().unwrap();
    let (epoch, _) = cursor.split_once(':').unwrap();
    store
        .mcp_import_v1(
            &orkestr_v2_store_sqlite::mcp_oauth::V1OAuthState {
                journal: Some(orkestr_v2_store_sqlite::mcp_oauth::V1Journal {
                    epoch: epoch.into(),
                    after: 2,
                    current: 2,
                    changes: Vec::new(),
                }),
                ..Default::default()
            },
            &[],
            &owner.to_string(),
            "fixture-owner",
            "http://localhost/mcp",
            now_ms(),
        )
        .await
        .unwrap();
    let now = now_ms();
    let grant = Grant {
        grant_id: "grant_mcp_fixture".into(),
        owner_id: owner.to_string(),
        agent_id: "mcp_fixture".into(),
        client_id: "mcp_fixture".into(),
        client_name: "Fixture assistant".into(),
        observe: Permission::All,
        reply: Permission::All,
        message: Permission::All,
        files: FilePermission::All,
        whatsapp_read: Vec::new(),
        created_at_ms: now,
        expires_at_ms: now + GRANT_TTL_MS,
    };
    store.mcp_upsert_grant(&grant).await.unwrap();
    let pair = store
        .mcp_issue_tokens(
            &grant.client_id,
            &grant.grant_id,
            "http://localhost/mcp",
            &SCOPES.map(str::to_owned),
            now,
        )
        .await
        .unwrap();
    std::fs::write(dir.path().join("mcp-oauth.json"), "{}").unwrap();
    let state = AppState::new(store, "ef".repeat(32), "http://localhost".into()).unwrap();
    (dir, state, grant, pair.access_token, conversation)
}

async fn request(app: &Router, token: &str, headers: &Value, body: &Value) -> (u16, String) {
    let mut request = Request::post(PATH)
        .header("host", "localhost")
        .header("content-type", "application/json");
    if !token.is_empty() {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    if let Some(headers) = headers.as_object() {
        for (name, value) in headers {
            request = request.header(name, value.as_str().unwrap());
        }
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status().as_u16();
    let body = String::from_utf8(
        to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    (status, body)
}

fn modern(method: &str, name: &str) -> Value {
    let mut headers = json!({"mcp-protocol-version":MODERN,"mcp-method":method});
    if !name.is_empty() {
        headers["mcp-name"] = name.into();
    }
    headers
}

fn modern_body(method: &str, name: &str, args: Value) -> Value {
    let mut params = json!({"_meta":{META_VERSION:MODERN}});
    if !name.is_empty() {
        params["name"] = name.into();
        params["arguments"] = args;
    }
    json!({"jsonrpc":"2.0","id":9,"method":method,"params":params})
}

fn stream_messages(body: &str) -> Vec<Value> {
    body.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|wire| serde_json::from_str(wire).unwrap())
        .collect()
}

#[tokio::test]
async fn pinned_sdk_and_stateless_transport_responses_and_schema_bytes() {
    let (dir, state, _, token, _) = fixture().await;
    let app = crate::router(state.with_mcp_oauth(dir.path()));
    let (status, modern_response) = request(
        &app,
        &token,
        &modern("tools/list", ""),
        &modern_body("tools/list", "", Value::Null),
    )
    .await;
    assert_eq!(status, 200);
    assert!(
        modern_response.contains(include_str!("modern-tools.json").trim_end()),
        "{modern_response}"
    );
    let (status, sdk_response) = request(
        &app,
        &token,
        &json!({"accept":"application/json, text/event-stream"}),
        &json!({"jsonrpc":"2.0","id":9,"method":"tools/list"}),
    )
    .await;
    assert_eq!(status, 200);
    assert!(
        sdk_response.contains(include_str!("sdk-tools.json").trim_end()),
        "{sdk_response}"
    );
    let cases: Vec<Value> = serde_json::from_str(include_str!("legacy-http.json")).unwrap();
    for case in cases {
        let (status, body) = request(&app, &token, &case["headers"], &case["body"]).await;
        assert_eq!(status, case["status"], "{}", case["name"]);
        let parsed = if case["transport"] == "sse" {
            json!(stream_messages(&body))
        } else if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&body).unwrap()
        };
        assert_eq!(parsed, case["output"], "{}", case["name"]);
    }
    let cases: Vec<Value> = serde_json::from_str(include_str!("modern-protocol.json")).unwrap();
    for case in cases {
        let (status, body) = request(&app, &token, &case["headers"], &case["body"]).await;
        assert_eq!(status, case["answer"]["status"], "{}", case["body"]);
        let parsed = if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&body).unwrap()
        };
        assert_eq!(parsed, case["answer"]["body"], "{}", case["body"]);
    }
}

#[tokio::test]
async fn absent_grant_revoked_expired_and_disabled_cannot_list_or_call() {
    let (dir, state, grant, token, _) = fixture().await;
    let off = crate::router(state.clone());
    let app = crate::router(state.clone().with_mcp_oauth(dir.path()));
    let request_headers = modern("tools/list", "");
    let body = modern_body("tools/list", "", Value::Null);
    let expired = state
        .store
        .mcp_issue_tokens(
            &grant.client_id,
            &grant.grant_id,
            "http://localhost/mcp",
            &SCOPES.map(str::to_owned),
            now_ms() - 3_600_001,
        )
        .await
        .unwrap()
        .access_token;
    assert_eq!(
        request(
            &off,
            &token,
            &json!({"origin":"https://other.example.test"}),
            &body
        )
        .await
        .0,
        404
    );
    use crate::mcp_oauth::counters::{refused_count, Refusal};
    let (no_bearer, invalid) = (
        refused_count(Refusal::NoBearer),
        refused_count(Refusal::InvalidBearer),
    );
    for bearer in ["", "fixture-ungranted", &expired] {
        assert_eq!(request(&app, bearer, &request_headers, &body).await.0, 401);
        assert_eq!(
            request(
                &app,
                bearer,
                &modern("tools/call", "list_threads"),
                &modern_body("tools/call", "list_threads", json!({}))
            )
            .await
            .0,
            401
        );
    }
    // Counters are process-wide and other tests run in parallel: at least ours.
    assert!(refused_count(Refusal::NoBearer) >= no_bearer + 2);
    assert!(refused_count(Refusal::InvalidBearer) >= invalid + 4);
    state
        .store
        .mcp_revoke_connection(&grant.owner_id, &grant.grant_id, now_ms())
        .await
        .unwrap();
    assert_eq!(request(&app, &token, &request_headers, &body).await.0, 401);
    assert_eq!(
        request(
            &app,
            &token,
            &modern("tools/call", "list_threads"),
            &modern_body("tools/call", "list_threads", json!({}))
        )
        .await
        .0,
        401
    );
}

#[tokio::test]
async fn both_protocol_eras_guide_clients_toward_incremental_polling() {
    let (dir, state, _, token, _) = fixture().await;
    let app = crate::router(state.with_mcp_oauth(dir.path()));
    let sdk = json!({"accept":"application/json, text/event-stream"});
    let mut texts = Vec::new();
    for version in LEGACY.iter().copied().chain(["fixture-unknown"]) {
        let body = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":version,"capabilities":{},"clientInfo":{"name":"fixture","version":"1.0"}}});
        let (status, response) = request(&app, &token, &sdk, &body).await;
        assert_eq!(status, 200, "{version}");
        let messages = stream_messages(&response);
        assert_eq!(messages.len(), 1, "{version}");
        let result = &messages[0]["result"];
        assert_eq!(result["serverInfo"]["name"], "orkestr-threads", "{version}");
        assert!(result["capabilities"].get("events").is_none(), "{version}");
        texts.push(
            result["instructions"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        );
    }
    for bearer in ["", token.as_str()] {
        let (status, response) = request(
            &app,
            bearer,
            &json!({}),
            &json!({"jsonrpc":"2.0","id":1,"method":"server/discover"}),
        )
        .await;
        assert_eq!(status, 200);
        let response: Value = serde_json::from_str(&response).unwrap();
        // Core refuses events/subscribe, so it must not advertise events.
        assert!(response["result"]["capabilities"].get("events").is_none());
        assert_eq!(response["result"]["capabilities"]["tools"], json!({}));
        texts.push(
            response["result"]["instructions"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        );
    }
    let (status, response) = request(
        &app,
        &token,
        &modern("server/discover", ""),
        &modern_body("server/discover", "", Value::Null),
    )
    .await;
    assert_eq!(status, 200);
    let response: Value = serde_json::from_str(&response).unwrap();
    assert!(response["result"]["capabilities"].get("events").is_none());
    texts.push(
        response["result"]["instructions"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
    );
    assert_eq!(texts.len(), LEGACY.len() + 4);
    assert!(texts.iter().all(|text| text == INSTRUCTIONS), "{texts:?}");

    // The guidance names only tools Core serves, and the cursor flow in order.
    for tool in [
        "list_threads",
        "read_changes",
        "read_thread",
        "send_message",
        "wait_for_reply",
        "comment_on_thread",
    ] {
        assert!(Operation::find(tool).is_some(), "{tool}");
        assert!(INSTRUCTIONS.contains(tool), "{tool}");
    }
    let cursor = INSTRUCTIONS.find("changesCursor").unwrap();
    assert!(INSTRUCTIONS[cursor..].contains("read_changes"));
    for advice in [
        "Advance to the returned cursor even on empty pages",
        "While hasMore is true, continue paging",
        "reuse its request_id for retries",
        "If the result is still_working, wait before retrying",
    ] {
        assert!(INSTRUCTIONS.contains(advice), "{advice}");
    }
    // Core refuses every events subscription, so the text must not ask for one.
    for retired in ["ubscribe", "thread.message.created", "events/"] {
        assert!(!INSTRUCTIONS.contains(retired), "{retired}");
    }
    let (_, subscribe) = request(
        &app,
        &token,
        &modern("events/subscribe", ""),
        &modern_body("events/subscribe", "", Value::Null),
    )
    .await;
    assert!(subscribe.contains("Events are unavailable"), "{subscribe}");
}

#[tokio::test]
async fn pinned_read_thread_visibility_and_old_archive_refresh() {
    use orkestr_v2_contracts::{ArchivedImportRequest, ArchivedMessage, OwnerId};
    let (dir, state, grant, token, conversation) = fixture().await;
    let data: Value = serde_json::from_str(include_str!("visibility.json")).unwrap();
    let owner = OwnerId(uuid::Uuid::parse_str(&grant.owner_id).unwrap());
    let credential = "ab".repeat(32);
    let messages: Vec<ArchivedMessage> = serde_json::from_value(data["archived"].clone()).unwrap();

    // Older archives retained the source but did not prove visibility.
    let mut unclassified = messages[1].clone();
    unclassified.source_position = 3;
    unclassified.source_kind = Some("webui".into());
    let import = |source: &str, messages| ArchivedImportRequest {
        source_instance: source.into(),
        source_thread_id: "thread-fixture".into(),
        snapshot_id: "fixture-visibility-snapshot".into(),
        messages,
    };
    let mut ambiguous = messages[0].clone();
    ambiguous.source_kind = Some("v1:0:thread_bridge_message:".into());
    assert!(matches!(
        state
            .store
            .import_archived_history(
                &credential,
                &owner,
                &conversation,
                &import(
                    "mcp-visibility-v1:staged/fixture-visibility-snapshot",
                    vec![ambiguous]
                ),
            )
            .await,
        Err(orkestr_v2_store_sqlite::history_import::HistoryError::Invalid)
    ));
    state
        .store
        .import_archived_history(
            &credential,
            &owner,
            &conversation,
            &import("fixture-v1", vec![unclassified]),
        )
        .await
        .unwrap();
    let app = crate::router(state.clone().with_mcp_oauth(dir.path()));
    let tool = "read_thread";
    let (_, wire) = request(
        &app,
        &token,
        &modern("tools/call", tool),
        &modern_body("tools/call", tool, json!({"thread_id":"thread-fixture"})),
    )
    .await;
    assert!(!wire.contains("Internal user"));

    state
        .store
        .import_archived_history(
            &credential,
            &owner,
            &conversation,
            &import("mcp-visibility-v1:fixture-snapshot", messages.clone()),
        )
        .await
        .unwrap();
    let owner_page = state
        .store
        .archived_history_page(&credential, &owner, &conversation, 0, 100)
        .await
        .unwrap();
    assert_eq!(owner_page.entries.len(), 3);
    for case in data["cases"].as_array().unwrap() {
        let (_, wire) = request(
            &app,
            &token,
            &modern("tools/call", tool),
            &modern_body("tools/call", tool, case["input"].clone()),
        )
        .await;
        let result = &serde_json::from_str::<Value>(&wire).unwrap()["result"];
        assert_eq!(result["isError"] == true, case["isError"] == true);
        let actual: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(actual, case["expected"], "{}", case["input"]);
    }
    // Insert the hidden snapshot first. The legacy archive digest is
    // identical, so an import receipt alone cannot establish MCP visibility.
    let rows = |name| serde_json::from_value(data["refresh_rows"][name].clone()).unwrap();
    for (name, rows) in [
        ("hidden", rows("hidden")),
        ("visible", messages),
        ("attributed", rows("attributed")),
        ("reattributed", rows("reattributed")),
        ("actors", rows("actors")),
        ("delegated", rows("delegated")),
        ("sources", rows("sources")),
    ] {
        state
            .store
            .import_archived_history(
                &credential,
                &owner,
                &conversation,
                &ArchivedImportRequest {
                    source_instance: format!("mcp-visibility-v1:staged/{name}"),
                    source_thread_id: "thread-fixture".into(),
                    snapshot_id: name.into(),
                    messages: rows,
                },
            )
            .await
            .unwrap();
    }
    let publish = |name: &str, checks: &Value| {
        let mut body = checks.clone();
        body["source_thread_id"] = "thread-fixture".into();
        body["snapshot_id"] = name.into();
        app.clone().oneshot(
            Request::put(format!(
                "/api/v2/conversations/{conversation}/archived-history/mcp-visibility"
            ))
            .header("host", "localhost")
            .header(header::AUTHORIZATION, format!("Bearer {credential}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap(),
        )
    };
    for case in data["refreshes"].as_array().unwrap() {
        let name = case["snapshot"].as_str().unwrap();
        let expected = &data["refresh_checks"][name];
        if name == "visible" {
            assert_eq!(
                publish("hidden", expected).await.unwrap().status(),
                StatusCode::CONFLICT,
            );
        }
        let same_content = match name {
            "reattributed" => Some("attributed"),
            "delegated" => Some("actors"),
            _ => None,
        };
        if let Some(original) = same_content {
            let original = &data["refresh_checks"][original];
            assert_eq!(original["checksum"], expected["checksum"]);
            assert_ne!(original["visible_checksum"], expected["visible_checksum"]);
            assert_eq!(
                publish(name, original).await.unwrap().status(),
                StatusCode::CONFLICT,
            );
        }
        let response = publish(name, expected).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let receipt: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 16_384).await.unwrap()).unwrap();
        assert_eq!(receipt["source"]["last_snapshot_id"], name);
        assert_eq!(receipt["visible_count"], expected["visible_count"]);
        assert_eq!(receipt["visible_checksum"], expected["visible_checksum"]);
        for expected in case["cases"].as_array().unwrap() {
            let (_, wire) = request(
                &app,
                &token,
                &modern("tools/call", tool),
                &modern_body("tools/call", tool, expected["input"].clone()),
            )
            .await;
            let result = &serde_json::from_str::<Value>(&wire).unwrap()["result"];
            let actual: Value =
                serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
            assert_eq!(
                actual, expected["expected"],
                "{name}, {}",
                expected["input"]
            );
            assert_eq!(result["isError"] == true, expected["isError"] == true);
        }
    }
}

#[tokio::test]
async fn file_admission_recovers_before_and_after_publication() {
    use orkestr_v2_store_sqlite::mcp_oauth::{SendError, SendRequest};
    use sqlx::{sqlite::SqliteConnectOptions, Connection, SqliteConnection};
    let (dir, state, grant, token, _) = fixture().await;
    let resource = "http://localhost/mcp";
    let thread = "thread-fixture";
    let id = "f.synthetic-file";
    let request = |text| SendRequest {
        thread_id: thread,
        request_id: id,
        text,
        deliver_to_whatsapp: true,
    };
    let denied = state
        .store
        .mcp_send_file(&token, resource, request(" "), now_ms(), |_| async {
            panic!("failed admission must leave the file staged")
        })
        .await;
    assert!(matches!(
        denied,
        Err(SendError::Code("bridge_message_invalid"))
    ));
    let principal = state
        .store
        .mcp_principal(&token, resource, now_ms())
        .await
        .unwrap()
        .unwrap();
    assert!(!state
        .store
        .mcp_has_file_admission(&principal, thread, id)
        .await
        .unwrap());
    let mut db = SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(dir.path().join("core.sqlite3"))
            .read_only(true),
    )
    .await
    .unwrap();
    let chat_file = dir.path().join("chat-file.txt");
    for after_publish in [false, true] {
        let (interrupted, interruption) = tokio::sync::oneshot::channel();
        let upload = state.store.mcp_send_file(
            &token,
            resource,
            request("Synthetic file notice"),
            now_ms(),
            |_| async {
                // This independent connection cannot see an uncommitted admission.
                assert_eq!(file_delivery_state(&mut db).await, (1, 0));
                if after_publish {
                    std::fs::write(&chat_file, "fixture file").unwrap();
                }
                interrupted.send(()).unwrap();
                std::future::pending::<Result<(), &'static str>>().await
            },
        );
        tokio::select! {
            outcome = upload => panic!("upload completed before interruption: {outcome:?}"),
            result = interruption => result.unwrap(),
        }
        assert_eq!(chat_file.exists(), after_publish);
        assert_eq!(file_delivery_state(&mut db).await, (1, 0));
        state
            .store
            .mcp_upsert_grant(&Grant {
                files: FilePermission::None,
                ..grant.clone()
            })
            .await
            .unwrap();
        assert!(matches!(
            state
                .store
                .mcp_send_file(&token, resource, request(""), now_ms(), |_| async {
                    panic!("a denied replay cannot publish or change the file");
                })
                .await,
            Err(SendError::Code("bridge_files_not_granted"))
        ));
        assert_eq!(chat_file.exists(), after_publish);
        assert_eq!(file_delivery_state(&mut db).await, (1, 0));
        state.store.mcp_upsert_grant(&grant).await.unwrap();
    }
    let completed = state
        .store
        .mcp_send_file(&token, resource, request(""), now_ms(), |_| async {
            assert_eq!(std::fs::read_to_string(&chat_file).unwrap(), "fixture file");
            Ok(())
        })
        .await
        .unwrap();
    let retry = state
        .store
        .mcp_send_file(&token, resource, request(""), now_ms(), |_| async {
            panic!("a replay must use the original file")
        })
        .await
        .unwrap();
    assert!(completed.duplicate);
    assert!(retry.duplicate);
    assert_eq!(retry.message_id, completed.message_id);
    assert_eq!(file_delivery_state(&mut db).await, (1, 1));
}

async fn file_delivery_state(db: &mut sqlx::SqliteConnection) -> (i64, i64) {
    sqlx::query_as(
        "SELECT count(m.id),count(i.message_id) FROM messages m
         LEFT JOIN reasoning_inbox i ON i.message_id=m.id WHERE m.text='Synthetic file notice'",
    )
    .fetch_one(db)
    .await
    .unwrap()
}

#[tokio::test]
async fn wait_deadline_runs_while_the_request_body_is_arriving() {
    let (dir, state, _, token, _) = fixture().await;
    let app = crate::router(state.with_mcp_oauth(dir.path()));
    tokio::time::pause();
    let received_at = Instant::now();
    let body = Body::from_stream(async_stream::stream! {
        tokio::time::sleep(Duration::from_secs(60)).await;
        yield Ok::<_, Infallible>(modern_body("tools/call", "wait_for_reply",
            json!({"thread_id":"thread-fixture","message_id":"fixture-message","timeout_seconds":45})).to_string());
    });
    let response = app
        .oneshot(
            Request::post(PATH)
                .header("host", "localhost")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(body)
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    assert!(
        (Duration::from_millis(44_999)..=Duration::from_secs(45)).contains(&received_at.elapsed())
    );
}

#[tokio::test]
async fn pinned_fixture_operation_errors_and_core_writes() {
    pinned_operations(fixture().await, false).await;
}

#[tokio::test]
async fn a_provisioned_chat_without_lineage_has_every_pinned_operation() {
    pinned_operations(linked_fixture(true).await, false).await;
}

#[tokio::test]
async fn a_conversation_id_names_a_linked_chat_in_every_pinned_operation() {
    pinned_operations(fixture().await, true).await;
}

#[tokio::test]
async fn a_chat_created_on_core_is_listed_written_to_and_followed_by_its_own_id() {
    let (dir, state, _grant, token, _) = fixture().await;
    let input = ConversationInput {
        client_request_id: "fixture-core-chat".into(),
        name: "Core chat".into(),
    };
    let chat = state
        .store
        .create_conversation_authenticated(&"ab".repeat(32), &input)
        .await
        .unwrap()
        .0
        .conversation_id
        .to_string();
    let app = crate::router(state.with_mcp_oauth(dir.path()));
    let call = async |tool: &str, input: Value| {
        let body = modern_body("tools/call", tool, input);
        let (status, answer) = request(&app, &token, &modern("tools/call", tool), &body).await;
        assert_eq!(status, 200, "{tool}: {answer}");
        let answer: Value = serde_json::from_str(&answer).unwrap();
        assert_ne!(answer["result"]["isError"], true, "{tool}: {answer}");
        answer["result"]["structuredContent"].clone()
    };
    let listed = call("list_threads", json!({})).await;
    let threads = listed["threads"].as_array().unwrap();
    assert!(threads
        .iter()
        .any(|t| t["id"] == chat && t["name"] == "Core chat"));
    let cursor = &listed["changesCursor"];
    let message = json!({"thread_id":chat,"text":"Synthetic","deliver_to_whatsapp":false,"request_id":"core-chat-1"});
    let sent = call("send_message", message).await;
    assert_eq!(sent["threadId"], chat);
    let comment = json!({"thread_id":chat,"text":"Synthetic note","request_id":"core-chat-2"});
    call("comment_on_thread", comment).await;
    let history = call("read_thread", json!({"thread_id":chat})).await;
    assert_eq!(history["messages"].as_array().unwrap().len(), 2);
    let status = call("get_thread_status", json!({"thread_id":chat})).await;
    assert_eq!(status["threadId"], chat);
    let changes = call("read_changes", json!({"cursor":cursor})).await;
    assert!(changes["threadIds"]
        .as_array()
        .unwrap()
        .contains(&json!(chat)));
}

async fn pinned_operations(
    (dir, state, grant, token, conversation): (TempDir, AppState, Grant, String, ConversationId),
    by_conversation: bool,
) {
    let cases: Vec<Value> = serde_json::from_str(include_str!("operations.json")).unwrap();
    // Neither file exists: the answer for "no reading".
    let sources = json!({"owner_id":grant.owner_id,"writer_uid":1,"codex":null,"claude":null});
    let state = state
        .with_provider_quota_sources(&sources.to_string())
        .unwrap();
    let app = crate::router(state.clone().with_mcp_oauth(dir.path()));
    let mut ids = std::collections::HashMap::<String, String>::new();
    let mut sent = None;
    for case in cases {
        let tool = case["tool"].as_str().unwrap();
        let mut input = case["input"].clone();
        if let Some(actual) = input["message_id"].as_str().and_then(|id| ids.get(id)) {
            input["message_id"] = actual.clone().into();
        }
        if by_conversation && input["thread_id"] == "thread-fixture" {
            input["thread_id"] = conversation.to_string().into();
        }
        let deny_files = case["expected"]["error"] == "bridge_files_not_granted";
        if deny_files {
            state
                .store
                .mcp_upsert_grant(&Grant {
                    files: FilePermission::None,
                    ..grant.clone()
                })
                .await
                .unwrap();
        }
        let (status, result) = request(
            &app,
            &token,
            &modern("tools/call", tool),
            &modern_body("tools/call", tool, input),
        )
        .await;
        if deny_files {
            state.store.mcp_upsert_grant(&grant).await.unwrap();
        }
        assert_eq!(status, 200, "{tool}: {result}");
        let result = serde_json::from_str::<Value>(&result).unwrap();
        let result = &result["result"];
        let output =
            serde_json::from_str::<Value>(result["content"][0]["text"].as_str().unwrap()).unwrap();
        let mut expected = case["expected"].clone();
        if case["isError"] == true {
            assert_eq!(result["isError"], true, "{tool}");
        } else {
            assert_ne!(result["isError"], true, "{tool}: {result}");
            assert_eq!(result["structuredContent"], output, "{tool}");
            if matches!(tool, "comment_on_thread" | "send_message") {
                let expected_id = expected["messageId"].as_str().unwrap();
                let actual = output["messageId"].as_str().unwrap();
                uuid::Uuid::parse_str(actual).unwrap();
                let mapped = ids
                    .entry(expected_id.into())
                    .or_insert_with(|| actual.into());
                assert_eq!(mapped.as_str(), actual, "{tool} retry");
                expected["messageId"] = mapped.clone().into();
                if tool == "send_message" {
                    sent = Some(actual.to_owned());
                }
            }
            if tool == "get_thread_status" {
                // V1 spreads its native fields over the local ones for a thread
                // whose work runs in Core; nothing runs or waits here yet.
                let observed = output["observedAtMs"].as_i64().unwrap();
                assert!((now_ms() - observed).abs() < 5_000);
                let mut native = remote_status("no_run");
                native["observedAtMs"] = observed.into();
                for (key, value) in native.as_object().unwrap() {
                    expected[key] = value.clone();
                }
            }
            if tool == "get_provider_quotas" {
                let generated = output["generatedAt"]
                    .as_str()
                    .unwrap()
                    .parse::<jiff::Timestamp>()
                    .unwrap()
                    .as_millisecond();
                assert!((now_ms() - generated).abs() < 5_000);
                expected["generatedAt"] = output["generatedAt"].clone();
                expected["snapshotGeneratedAt"] = output["snapshotGeneratedAt"].clone();
            }
        }
        assert_eq!(output, expected, "{tool}");
    }
    let page = state
        .store
        .mcp_bridge_journal(&grant.owner_id, "", 100)
        .await
        .unwrap();
    assert!(page
        .events
        .iter()
        .any(|e| Some(e.message_id.as_str()) == sent.as_deref()));
    let message = sent.unwrap();
    let status = |app: Router| {
        let token = token.clone();
        async move {
            let (_, body) = request(
                &app,
                &token,
                &modern("tools/call", "get_thread_status"),
                &modern_body(
                    "tools/call",
                    "get_thread_status",
                    json!({"thread_id":"thread-fixture"}),
                ),
            )
            .await;
            serde_json::from_str::<Value>(&body).unwrap()["result"]["structuredContent"].clone()
        }
    };
    let queued = status(app.clone()).await;
    assert_eq!(queued["state"], "queued", "{queued}");
    assert_eq!(queued["queuedMessages"], Value::Null);
    assert_eq!(queued["execution"]["pendingInput"]["pending"], true);
    assert_eq!(queued["execution"]["roles"]["deep"]["phase"], "queued");
    assert_eq!(queued["runtime"], "rust-v2");
    let completed = accept_synthetic_reply(&state, &grant, &conversation, &message).await;
    let idle = status(app.clone()).await;
    assert_eq!(idle["state"], "idle", "{idle}");
    assert_eq!(idle["lastError"], Value::Null);
    assert_eq!(idle["provider"], "codex");
    assert_eq!(idle["queuedMessages"], 0);
    assert_eq!(idle["lastAnswer"]["messageId"], completed);
    assert_eq!(idle["execution"]["activeRole"], Value::Null);
    let (_, reply) = request(
        &app,
        &token,
        &modern("tools/call", "wait_for_reply"),
        &modern_body(
            "tools/call",
            "wait_for_reply",
            json!({"thread_id":"thread-fixture","message_id":message,"timeout_seconds":1}),
        ),
    )
    .await;
    let answer = &serde_json::from_str::<Value>(&reply).unwrap()["result"]["structuredContent"];
    assert_eq!(answer["status"], "answered", "{reply}");
    assert_eq!(answer["reply"]["messageId"], completed);
    assert_eq!(answer["reply"]["text"], "Synthetic accepted reply");
    let payload = state
        .store
        .accepted_results_authenticated(&"ab".repeat(32), &conversation, 0, 1)
        .await
        .unwrap()
        .results[0]
        .payload_id
        .clone()
        .unwrap();
    let cursor = state
        .store
        .mcp_bridge_journal(&grant.owner_id, "", 1)
        .await
        .unwrap()
        .current_cursor;
    let owner = orkestr_v2_contracts::OwnerId(grant.owner_id.parse().unwrap());
    for _ in 0..2 {
        state
            .store
            .remove_provider_payload(&owner, &conversation, &payload)
            .await
            .unwrap();
    }
    let (_, reply) = request(
        &app,
        &token,
        &modern("tools/call", "read_changes"),
        &modern_body("tools/call", "read_changes", json!({"cursor":cursor})),
    )
    .await;
    let response: Value = serde_json::from_str(&reply).unwrap();
    let changes = response["result"]["structuredContent"]["events"]
        .as_array()
        .unwrap();
    assert_eq!(changes.len(), 1, "{reply}");
    assert_eq!(changes[0]["type"], "message.deleted");
    assert_eq!(changes[0]["messageId"], completed);
}

#[tokio::test]
async fn failed_native_turn_reports_its_class_like_v1() {
    use orkestr_v2_application::runtime::ProviderEvent;
    use orkestr_v2_contracts::ExecutionFailureClass;
    let (dir, state, grant, token, conversation) = fixture().await;
    let app = crate::router(state.clone().with_mcp_oauth(dir.path()));
    let call = |tool: &'static str, args: Value| {
        let (app, token) = (app.clone(), token.clone());
        async move {
            let (_, body) = request(
                &app,
                &token,
                &modern("tools/call", tool),
                &modern_body("tools/call", tool, args),
            )
            .await;
            serde_json::from_str::<Value>(&body).unwrap()["result"]["structuredContent"].clone()
        }
    };
    let sent = call(
        "send_message",
        json!({"thread_id":"thread-fixture","text":"Synthetic input","request_id":"fail-1","deliver_to_whatsapp":false}),
    )
    .await;
    let message = sent["messageId"].as_str().unwrap().to_owned();
    synthetic_run(
        &state,
        &grant,
        &conversation,
        &message,
        vec![
            ProviderEvent::Started,
            ProviderEvent::FailedWith(ExecutionFailureClass::Quota),
        ],
    )
    .await;
    let status = call("get_thread_status", json!({"thread_id":"thread-fixture"})).await;
    let mut expected = remote_status("failed_quota");
    for key in ["observedAtMs", "model"] {
        expected[key] = status[key].clone();
    }
    for (key, value) in expected.as_object().unwrap() {
        if key != "execution" {
            assert_eq!(&status[key], value, "{key}: {status}");
        }
    }
    assert_eq!(status["execution"]["phase"], "failed");
    assert_eq!(status["execution"]["roles"]["deep"]["failure"], "quota");
    assert_eq!(status["execution"]["roles"]["fast"], Value::Null);
    let wait = call(
        "wait_for_reply",
        json!({"thread_id":"thread-fixture","message_id":message,"timeout_seconds":1}),
    )
    .await;
    assert_eq!(
        wait,
        json!({"status":"failed","inputState":"failed","error":"quota"})
    );
}

/// V1's native-execution status fields for one oracle case (remote-status.json).
fn remote_status(name: &str) -> Value {
    let cases: Vec<Value> = serde_json::from_str(include_str!("remote-status.json")).unwrap();
    cases.into_iter().find(|case| case["name"] == name).unwrap()["expected"].clone()
}

async fn accept_synthetic_reply(
    state: &AppState,
    grant: &Grant,
    conversation: &ConversationId,
    message: &str,
) -> String {
    use orkestr_v2_application::runtime::ProviderEvent;
    synthetic_run(
        state,
        grant,
        conversation,
        message,
        vec![
            ProviderEvent::Started,
            ProviderEvent::Progress("Synthetic accepted reply".into()),
            ProviderEvent::CompletedProposal { synthetic: false },
        ],
    )
    .await
}

/// Runs `message` through a synthetic Deep provider with `events`; a final
/// CompletedProposal is accepted. Returns the last provider event id.
async fn synthetic_run(
    state: &AppState,
    grant: &Grant,
    conversation: &ConversationId,
    message: &str,
    events: Vec<orkestr_v2_application::runtime::ProviderEvent>,
) -> String {
    use orkestr_v2_application::runtime::{
        DispatchClaimResult, NativeSessionConfirmation, ProductionSupervisorConfig,
        ProductionTakeover, ProviderEvent, ProviderEventInput, ProviderKind, RuntimeStore,
    };
    use orkestr_v2_contracts::{ExecutionAcceptanceRequest, OwnerId};
    use orkestr_v2_store_sqlite::ExecutionConsumption;
    let owner = OwnerId(grant.owner_id.parse().unwrap());
    let worker = state
        .store
        .authorize_supervisor(
            &"ab".repeat(32),
            ProductionSupervisorConfig {
                provider: ProviderKind::Codex,
                namespace: "fixture-subscription".into(),
                supervisor_key: "fixture-supervisor".into(),
                takeover: ProductionTakeover::First,
            },
        )
        .await
        .unwrap();
    let binding = worker
        .ensure_role_bindings(&owner, conversation)
        .await
        .unwrap()
        .deep;
    let binding = worker
        .confirm_native_session(NativeSessionConfirmation {
            session_id: binding.session_id,
            expected_generation: binding.generation,
            native_session_id: "fixture-native".into(),
            protocol_version: "codex-rpc-1".into(),
            source_event_key: "fixture-ready".into(),
        })
        .await
        .unwrap();
    let claim = worker
        .claim_next(
            &owner,
            conversation,
            &binding.session_id,
            Duration::from_secs(60),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.message_id.to_string(), message);
    let run = worker
        .admit_run(
            &claim,
            &binding.session_id,
            binding.generation,
            "fixture-run",
        )
        .await
        .unwrap();
    let DispatchClaimResult::Reserved(reservation) = worker
        .claim_provider_dispatch(&run, "fixture-reserve")
        .await
        .unwrap()
    else {
        panic!("expected a dispatch reservation")
    };
    assert!(matches!(
        worker.consume_execution(&reservation).await.unwrap(),
        ExecutionConsumption::Dispatch(_)
    ));
    let accept = matches!(events.last(), Some(ProviderEvent::CompletedProposal { .. }));
    let mut completion = None;
    for (index, event) in events.into_iter().enumerate() {
        let admission = &run.provider;
        completion = Some(
            worker
                .append_provider_event(
                    &owner,
                    admission,
                    &ProviderEventInput {
                        run_id: admission.run.run_id.clone(),
                        session_id: admission.run.session_id.clone(),
                        lease_generation: admission.run.lease_generation,
                        dispatch_fence: admission.run.dispatch_fence,
                        sequence: index as u64 + 1,
                        event,
                    },
                )
                .await
                .unwrap()
                .event_id,
        );
    }
    let completion = completion.unwrap();
    if !accept {
        return completion.to_string();
    }
    let status = state
        .store
        .execution_status(&owner, conversation)
        .await
        .unwrap()
        .unwrap();
    state
        .store
        .accept_execution(
            &owner,
            conversation,
            &ExecutionAcceptanceRequest {
                run_id: run.provider.run.run_id,
                completion_event_id: completion.clone(),
                expected_revision: status.revision,
                request_key: "fixture-accept".into(),
            },
        )
        .await
        .unwrap();
    completion.to_string()
}

#[tokio::test]
async fn tool_calls_are_counted_by_era_operation_and_outcome() {
    use crate::mcp_oauth::counters::{tool_count, Era, ToolOutcome};
    let index = |name: &str| OPERATION_NAMES.iter().position(|n| *n == name);
    let (dir, state, _, token, _) = fixture().await;
    let app = crate::router(state.with_mcp_oauth(dir.path()));
    let sdk = json!({"accept":"application/json, text/event-stream"});
    let call = |name: &str, args: Value| json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":name,"arguments":args}});
    let series = [
        (Era::Sdk, index("list_threads"), ToolOutcome::Ok),
        (Era::Sdk, index("read_thread"), ToolOutcome::ToolError),
        (Era::Sdk, None, ToolOutcome::UnknownTool),
        (Era::Stateless, index("list_threads"), ToolOutcome::Ok),
        (Era::Stateless, index("read_thread"), ToolOutcome::ToolError),
        (Era::Stateless, None, ToolOutcome::UnknownTool),
    ];
    let before: Vec<u64> = series.iter().map(|s| tool_count(s.0, s.1, s.2)).collect();

    let (_, body) = request(&app, &token, &sdk, &call("list_threads", json!({}))).await;
    assert!(body.contains("changesCursor"), "{body}");
    let (_, body) = request(
        &app,
        &token,
        &sdk,
        &call("read_thread", json!({"thread_id":"thread-missing"})),
    )
    .await;
    assert!(body.contains("bridge_thread_not_found"), "{body}");
    let (_, body) = request(&app, &token, &sdk, &call("no_such_tool", json!({}))).await;
    assert!(body.contains("not found"), "{body}");
    for (name, args) in [
        ("list_threads", json!({})),
        ("read_thread", json!({"thread_id":"thread-missing"})),
        ("no_such_tool", json!({})),
    ] {
        let (status, _) = request(
            &app,
            &token,
            &modern("tools/call", name),
            &modern_body("tools/call", name, args),
        )
        .await;
        assert_eq!(status, 200, "{name}");
    }
    // Counters are process-wide and other tests run in parallel: at least ours.
    for (series, before) in series.iter().zip(before) {
        assert!(
            tool_count(series.0, series.1, series.2) > before,
            "series {} moved",
            series.0 as usize
        );
    }
    let mut out = String::new();
    prometheus(&mut out);
    assert!(out.contains("# TYPE orkestr_mcp_tool_calls_total counter\n"));
    assert!(out.contains(
        "orkestr_mcp_tool_calls_total{era=\"stateless\",operation=\"read_thread\",outcome=\"tool_error\"} "
    ));
}

/// Core's record of the account starts at its newest cut. A reading from before
/// it is never complete, with or without messages, and without a cut the
/// coverage is unknown. A message from an earlier, rolled back cut stays
/// listed and does not move the start.
#[tokio::test]
async fn whatsapp_coverage_starts_at_the_newest_cut() {
    use sqlx::{sqlite::SqliteConnectOptions, Connection, SqliteConnection};
    let (dir, state, mut grant, token, conversation) = linked_fixture(true).await;
    grant.whatsapp_read = vec!["orkestr".into()];
    state.store.mcp_upsert_grant(&grant).await.unwrap();
    std::fs::write(
        dir.path().join("mcp-oauth.json"),
        json!({"whatsapp_account_id":"sender","whatsapp_ref_key":"ab".repeat(32)}).to_string(),
    )
    .unwrap();
    let app = crate::router(state.with_mcp_oauth(dir.path()));
    let mut db = SqliteConnection::connect_with(
        &SqliteConnectOptions::new().filename(dir.path().join("core.sqlite3")),
    )
    .await
    .unwrap();
    let stamp = |ms: i64| {
        let time = jiff::Timestamp::from_millisecond(ms).unwrap();
        format!("{time:.3}")
    };
    let now = now_ms();
    let hour = 3_600_000;
    let (rolled_back, early, cut) = (now - 9 * hour, now - 8 * hour, now - 2 * hour);
    let read = async |since: i64| -> Value {
        let (status, body) = request(
            &app,
            &token,
            &modern("tools/call", "list_incoming_whatsapp_messages"),
            &modern_body(
                "tools/call",
                "list_incoming_whatsapp_messages",
                json!({"account":"orkestr","since":stamp(since)}),
            ),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let answer: Value = serde_json::from_str(&body).unwrap();
        let text = answer["result"]["content"][0]["text"].as_str().unwrap();
        serde_json::from_str(text).unwrap_or_else(|_| panic!("{body}"))
    };
    let assert_coverage = |answer: &Value, complete: bool, after: Value, start: Value| {
        assert_eq!(answer["available"], true, "{answer}");
        assert_eq!(answer["coverage"]["complete"], complete, "{answer}");
        assert_eq!(answer["coverage"]["completeAfter"], after, "{answer}");
        assert_eq!(answer["coverage"]["known"], !start.is_null(), "{answer}");
        assert_eq!(answer["accounts"][0]["recordsSince"], start, "{answer}");
    };

    sqlx::raw_sql(
        "INSERT INTO whatsapp_transport_accounts(account_id,peer_id,enabled,session_active) VALUES('sender','fixture-peer',1,1);
         INSERT INTO whatsapp_sender_accounts(account_id,epoch,owner_kind,state) VALUES('sender',0,'core','inactive');
         INSERT INTO whatsapp_transport_accounts(account_id,peer_id,enabled,session_active) VALUES('other','fixture-peer',1,1);
         INSERT INTO whatsapp_sender_accounts(account_id,epoch,owner_kind,state) VALUES('other',0,'core','inactive');",
    )
    .execute(&mut db)
    .await
    .unwrap();
    let insert_cut = "INSERT INTO whatsapp_export_cuts VALUES(?,?,?,'[]')";
    // Another account's cut proves nothing for this one.
    sqlx::query(insert_cut)
        .bind("other")
        .bind(cut)
        .bind("0".repeat(64))
        .execute(&mut db)
        .await
        .unwrap();
    let answer = read(now - hour).await;
    assert_coverage(&answer, false, Value::Null, Value::Null);

    for generation in [rolled_back, cut] {
        sqlx::query(insert_cut)
            .bind("sender")
            .bind(generation)
            .bind("0".repeat(64))
            .execute(&mut db)
            .await
            .unwrap();
    }
    let start = json!(stamp(cut));
    let before = read(now - 24 * hour).await;
    assert_eq!(before["messages"], json!([]));
    assert_coverage(&before, false, start.clone(), start.clone());
    assert!(before["limits"][2]
        .as_str()
        .unwrap()
        .contains("before recordsSince does not mean that none were sent"));
    assert_coverage(&read(cut - 1).await, false, start.clone(), start.clone());
    assert_coverage(&read(cut).await, true, start.clone(), start.clone());

    // After a rollback the cut stays, but new messages go to Legacy.
    let set_owner = async |db: &mut SqliteConnection, owner: &str, enabled: bool, active: bool| {
        sqlx::query("UPDATE whatsapp_sender_accounts SET owner_kind=? WHERE account_id='sender'")
            .bind(owner)
            .execute(&mut *db)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE whatsapp_transport_accounts SET enabled=?,session_active=? WHERE account_id='sender'",
        )
        .bind(enabled)
        .bind(active)
        .execute(&mut *db)
        .await
        .unwrap();
    };
    for (owner, enabled, active) in [
        ("legacy", false, false),
        ("legacy", true, true),
        ("core", true, false),
    ] {
        set_owner(&mut db, owner, enabled, active).await;
        let answer = read(now - hour).await;
        assert_eq!(answer["messages"], json!([]));
        assert_coverage(&answer, false, Value::Null, Value::Null);
    }
    set_owner(&mut db, "core", true, true).await;

    let owner = &grant.owner_id;
    let conversation = conversation.to_string();
    sqlx::query(
        "INSERT INTO whatsapp_ingress_bindings(binding_id,account_id,chat_id,chat_kind,owner_id,conversation_id,state,pending_limit)
         VALUES('binding','sender','120363000000000001@g.us','group',?,?,'enabled',8)",
    )
    .bind(owner)
    .bind(&conversation)
    .execute(&mut db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO whatsapp_ingress_aliases(binding_id,sender_id,participant_id,role,label)
         VALUES('binding','member@lid','member@lid','member','Synthetic member')",
    )
    .execute(&mut db)
    .await
    .unwrap();
    for (index, observed) in [(1_i64, early), (2, now - hour)] {
        let (message, event) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        sqlx::query(
            "INSERT INTO messages(id,owner_id,conversation_id,request_key,payload_digest,text,actor_kind,sequence)
             VALUES(?,?,?,?,'digest','Synthetic member\n\nSynthetic input','owner',?)",
        )
        .bind(message.to_string())
        .bind(owner)
        .bind(&conversation)
        .bind(format!("whatsapp-{index}"))
        .bind(100 + index)
        .execute(&mut db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO events(id,owner_id,conversation_id,message_id,sequence) VALUES(?,?,?,?,?)",
        )
        .bind(event.to_string())
        .bind(owner)
        .bind(&conversation)
        .bind(message.to_string())
        .bind(100 + index)
        .execute(&mut db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO whatsapp_ingress_events(binding_id,event_id,provider_message_id,sequence,kind,sender_id,participant_id,
                author_role,author_label,from_me,expects_media,accepted_epoch,grant_generation,observed_at_ms,state,
                metadata_sha256,content_sha256,receipt_json,message_id,accepted_event_id)
             VALUES('binding',?,?,?,'message','member@lid','member@lid','member','Synthetic member',0,0,?,1,?,'admitted',?,?,'{}',?,?)",
        )
        .bind(format!("event-{index}"))
        .bind(format!("false_120363000000000001@g.us_SYNTHETIC{index}_member@lid"))
        .bind(format!("{index:019}"))
        .bind(format!("{:019}", 1))
        .bind(format!("{observed:019}"))
        .bind("0".repeat(64))
        .bind("0".repeat(64))
        .bind(message.to_string())
        .bind(event.to_string())
        .execute(&mut db)
        .await
        .unwrap();
    }
    db.close().await.unwrap();
    let before = read(now - 24 * hour).await;
    assert_eq!(before["messages"].as_array().unwrap().len(), 2, "{before}");
    assert_coverage(&before, false, start.clone(), start.clone());
    let after = read(now - 90 * 60_000).await;
    assert_eq!(after["messages"].as_array().unwrap().len(), 1, "{after}");
    assert_coverage(&after, true, json!(stamp(now - 90 * 60_000)), start);
}
