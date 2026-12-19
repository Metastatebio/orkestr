use super::*;
use axum::body::{to_bytes, Body};
use axum::http::Request;
use orkestr_v2_store_sqlite::{
    mcp_oauth::{FilePermission, Grant, Permission, GRANT_TTL_MS, SCOPES},
    Store,
};
use tower::ServiceExt;

struct TempDir(std::path::PathBuf);
impl TempDir {
    fn path(&self) -> &std::path::Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn fixture() -> (TempDir, AppState, Grant, String) {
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
    let conversation = store.global(&owner).await.unwrap();
    let credential = "ab".repeat(32);
    store.save_session(&credential, &owner).await.unwrap();
    let source_instance = "fixture-v1";
    let thread = "thread-fixture";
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
            "f03d68af-e0a8-4fcb-bf50-b94f9cb19b1c",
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
        source_kind: Some(source.into()),
        created_at: Some(time.into()),
        updated_at: None,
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
    let raw: Vec<Value> = serde_json::from_str(include_str!("operations.json")).unwrap();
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
    (dir, state, grant, pair.access_token)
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
    let (dir, state, _, token) = fixture().await;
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
    let (dir, state, grant, token) = fixture().await;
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
async fn pinned_fixture_operation_errors_and_core_writes() {
    let (dir, state, grant, token) = fixture().await;
    let app = crate::router(state.clone().with_mcp_oauth(dir.path()));
    let cases: Vec<Value> = serde_json::from_str(include_str!("operations.json")).unwrap();
    for case in cases {
        let tool = case["tool"].as_str().unwrap();
        let input = case["input"].clone();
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
        if case["isError"] == true {
            let got = serde_json::from_str::<Value>(
                result["result"]["content"][0]["text"].as_str().unwrap(),
            )
            .unwrap();
            assert_eq!(got, case["expected"], "{tool}");
        } else if tool == "read_thread" {
            assert_eq!(result["result"]["structuredContent"], case["expected"]);
        } else {
            assert_ne!(result["result"]["isError"], true, "{tool}: {result}");
        }
    }
    let input = json!({"thread_id":"thread-fixture","text":"Synthetic delegated input","request_id":"send-fixture","deliver_to_whatsapp":false});
    let (_, response) = request(
        &app,
        &token,
        &modern("tools/call", "send_message"),
        &modern_body("tools/call", "send_message", input.clone()),
    )
    .await;
    let first =
        serde_json::from_str::<Value>(&response).unwrap()["result"]["structuredContent"].clone();
    assert_eq!(first["duplicate"], false, "{response}");
    let (_, response) = request(
        &app,
        &token,
        &modern("tools/call", "send_message"),
        &modern_body("tools/call", "send_message", input),
    )
    .await;
    let replay =
        serde_json::from_str::<Value>(&response).unwrap()["result"]["structuredContent"].clone();
    assert_eq!(replay["duplicate"], true, "{response}");
    assert_eq!(first["messageId"], replay["messageId"]);
    let (_,response)=request(&app,&token,&modern("tools/call","wait_for_reply"),&modern_body("tools/call","wait_for_reply",
        json!({"thread_id":"thread-fixture","message_id":first["messageId"],"timeout_seconds":1}))).await;
    assert_eq!(
        serde_json::from_str::<Value>(&response).unwrap()["result"]["structuredContent"]["status"],
        "still_working",
        "{response}"
    );
    let page = state
        .store
        .mcp_bridge_journal(&grant.owner_id, "", 100)
        .await
        .unwrap();
    assert!(page
        .events
        .iter()
        .any(|e| Some(e.message_id.as_str()) == first["messageId"].as_str()));
}
