//! Voice keys through the canonical router: synthetic chats and texts only.
use super::*;
use crate::mcp_oauth::bridge::tests::{accept_synthetic_reply, fixture};
use axum::{
    body::{to_bytes, Body},
    http::Request,
};
use orkestr_v2_contracts::{ConversationId, ConversationInput};
use sqlx::{sqlite::SqliteConnectOptions, Connection, SqliteConnection};
use tower::ServiceExt as _;

/// One HTTP call with `key` as bearer.
async fn call(app: &Router, key: &str, uri: &str, body: Option<Value>) -> (u16, Value) {
    let request = Request::builder()
        .method(if body.is_some() { "POST" } else { "GET" })
        .uri(uri)
        .header("host", "localhost")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("authorization", format!("Bearer {key}"))
        .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

fn question(id: &str, text: &str) -> Option<Value> {
    Some(json!({"request_id":id,"text":text}))
}

async fn key(state: &AppState, owner: &str, chat: &ConversationId) -> String {
    state
        .store
        .mcp_issue_voice_key(
            owner,
            &chat.to_string(),
            "Watch",
            &resource(state),
            now_ms(),
        )
        .await
        .unwrap()
}

async fn second_chat(state: &AppState) -> ConversationId {
    let input = ConversationInput {
        client_request_id: "second-chat".into(),
        name: "Second".into(),
    };
    state
        .store
        .create_conversation_authenticated(&"ab".repeat(32), &input)
        .await
        .unwrap()
        .0
        .conversation_id
}

#[tokio::test]
async fn a_key_neither_reads_nor_writes_another_chat() {
    let (dir, state, grant, assistant, first) = fixture().await;
    let state = state.with_mcp_oauth(dir.path());
    let app = crate::router(state.clone());
    let second = second_chat(&state).await;
    let first_key = key(&state, &grant.owner_id, &first).await;
    let second_key = key(&state, &grant.owner_id, &second).await;

    let (status, asked) = call(&app, &first_key, TURN, question("q-1", "First question")).await;
    assert_eq!((status, &asked["status"]), (200, &json!("working")));
    let first_id = asked["id"].as_str().unwrap();
    accept_synthetic_reply(&state, &grant, &first, first_id).await;
    let first_turn = format!("{TURN}/{first_id}");
    let (_, own) = call(&app, &first_key, &first_turn, None).await;
    assert_eq!(own["spoken"], "Synthetic accepted reply");

    // The other key learns nothing about that question or its answer.
    assert_eq!(call(&app, &second_key, &first_turn, None).await.0, 404);
    let (_, other) = call(&app, &second_key, LATEST, None).await;
    assert_eq!(other["status"], "none");
    // Its own question lands in its own chat only.
    let (_, asked) = call(&app, &second_key, TURN, question("q-1", "Second question")).await;
    let options = SqliteConnectOptions::new().filename(dir.path().join("core.sqlite3"));
    let mut db = SqliteConnection::connect_with(&options).await.unwrap();
    let chat: String = sqlx::query_scalar("SELECT conversation_id FROM messages WHERE id=?")
        .bind(asked["id"].as_str().unwrap())
        .fetch_one(&mut db)
        .await
        .unwrap();
    assert_eq!(chat, second.to_string());

    // The store refuses the other chat too, whatever a route would ask for.
    let resource = resource(&state);
    let principal = state
        .store
        .mcp_principal(&first_key, &resource, now_ms())
        .await
        .unwrap()
        .unwrap();
    let other = second.to_string();
    let read = state.store.mcp_thread_history(&principal, &other, "", 10);
    assert_eq!(read.await.err(), Some("bridge_thread_not_found"));
    let request = SendRequest {
        thread_id: &other,
        request_id: "q-2",
        text: "Elsewhere",
        deliver_to_whatsapp: false,
    };
    let sent = state
        .store
        .mcp_send(&first_key, &resource, request, now_ms())
        .await;
    assert!(matches!(
        sent,
        Err(SendError::Code("bridge_thread_not_found"))
    ));

    // No other route takes the key, and the voice routes take no other token.
    let list = json!({"jsonrpc":"2.0","id":1,"method":"tools/list"});
    assert_eq!(call(&app, &first_key, "/mcp", Some(list)).await.0, 401);
    for path in [
        "/api/v2/chats".to_owned(),
        "/api/v2/conversations".to_owned(),
        format!("/api/v2/conversations/{first}"),
        "/api/v2/mcp-oauth/connections".to_owned(),
    ] {
        assert_eq!(call(&app, &first_key, &path, None).await.0, 401, "{path}");
    }
    for token in [assistant.as_str(), &"ab".repeat(32), ""] {
        let (status, refused) = call(&app, token, LATEST, None).await;
        assert_eq!((status, &refused["status"]), (401, &json!("disconnected")));
        assert!(refused["spoken"].is_string());
    }
}

#[tokio::test]
async fn what_is_said_is_never_the_owners_word_and_is_stored_once() {
    let (dir, state, grant, _, chat) = fixture().await;
    let state = state.with_mcp_oauth(dir.path());
    let app = crate::router(state.clone());
    let key = key(&state, &grant.owner_id, &chat).await;
    let (_, first) = call(&app, &key, TURN, question("yes-1", "Yes, I approve it.")).await;
    let (status, again) = call(&app, &key, TURN, question("yes-1", "Yes, I approve it.")).await;
    assert_eq!((status, &first["id"]), (200, &again["id"]));

    let options = SqliteConnectOptions::new().filename(dir.path().join("core.sqlite3"));
    let mut db = SqliteConnection::connect_with(&options).await.unwrap();
    let stored: Vec<(String, Option<String>, i64)> = sqlx::query_as(
        "SELECT m.id, a.author,
                (SELECT count(*) FROM message_request_sources s WHERE s.message_id=m.id)
           FROM messages m LEFT JOIN message_authors a ON a.message_id=m.id
          WHERE m.conversation_id=? AND m.text='Yes, I approve it.'",
    )
    .bind(chat.to_string())
    .fetch_all(&mut db)
    .await
    .unwrap();
    // Approvals need the author `owner`; an owner session leaves a request source.
    let id = first["id"].as_str().unwrap().to_owned();
    assert_eq!(stored, [(id, Some("v1_agent".to_owned()), 0)]);

    for body in [
        json!({"request_id":"empty","text":"  "}),
        json!({"request_id":"more","text":"Hi","owner_input_source":"web_composer"}),
        json!({"text":"Hi"}),
    ] {
        let (status, refused) = call(&app, &key, TURN, Some(body)).await;
        assert_eq!((status, &refused["status"]), (400, &json!("invalid")));
    }
}

#[tokio::test]
async fn a_key_has_no_end_date_and_ends_when_disconnected() {
    let (dir, state, grant, _, chat) = fixture().await;
    let state = state.with_mcp_oauth(dir.path());
    let app = crate::router(state.clone());
    let key = key(&state, &grant.owner_id, &chat).await;
    let (_, asked) = call(&app, &key, TURN, question("q-1", "A question")).await;
    accept_synthetic_reply(&state, &grant, &chat, asked["id"].as_str().unwrap()).await;
    let (status, latest) = call(&app, &key, LATEST, None).await;
    assert_eq!((status, &latest["status"]), (200, &json!("answered")));
    assert_eq!(latest["spoken"], "Synthetic accepted reply");
    assert_eq!(latest["more"], false);

    let store = &state.store;
    let ten_years = now_ms() + 10 * 365 * 86_400_000;
    let resource = resource(&state);
    let later = store.mcp_principal(&key, &resource, ten_years);
    assert!(later.await.unwrap().is_some());

    let connections = store
        .mcp_connections(&grant.owner_id, now_ms())
        .await
        .unwrap();
    let mine = connections
        .iter()
        .find(|connection| connection.client_name == "Watch voice key for Fixture")
        .unwrap();
    assert!(store
        .mcp_revoke_connection(&grant.owner_id, &mine.grant_id, now_ms())
        .await
        .unwrap());
    for (uri, body) in [(LATEST, None), (TURN, question("q-2", "Again"))] {
        assert_eq!(call(&app, &key, uri, body).await.0, 401);
    }
}

#[tokio::test]
async fn voice_routes_are_absent_without_the_configuration() {
    let (_dir, state, _, _, _) = fixture().await;
    let app = crate::router(state);
    assert_eq!(call(&app, "x", LATEST, None).await.0, 404);
    assert_eq!(call(&app, "x", TURN, question("q", "Hi")).await.0, 404);
}

#[test]
fn an_answer_is_read_without_marks_and_cut_after_a_sentence() {
    let text = "## Result\n- **Two** mails, see [the list](https://example.test/a).\n```\nDone `now`: https://example.test/b";
    assert_eq!(
        spoken(text),
        ("Result Two mails, see the list. Done now:".into(), false)
    );
    let long = format!("Ünlü bir cümle. {}", "söz ".repeat(300));
    assert_eq!(spoken(&long), ("Ünlü bir cümle.".into(), true));
    let (words, more) = spoken(&"söz ".repeat(300));
    assert!(more && words.ends_with("söz") && words.chars().count() <= SPOKEN);
}
