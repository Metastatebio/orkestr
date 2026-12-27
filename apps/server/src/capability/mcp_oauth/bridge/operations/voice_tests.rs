//! Voice keys through the canonical router: synthetic chats and texts only.
use super::*;
use crate::mcp_oauth::bridge::tests::{accept_synthetic_reply, fixture};
use axum::{
    body::{to_bytes, Body},
    http::Request,
};
use orkestr_v2_application::IntakeStore as _;
use orkestr_v2_contracts::{ConversationId, ConversationInput, MessageInput, OwnerId};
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

/// The installation with exactly `chats` as voice chats.
fn with_voice(state: AppState, chats: &[&ConversationId]) -> AppState {
    let voice_chats = chats.iter().map(|chat| (*chat).clone()).collect();
    AppState {
        voice_chats: std::sync::Arc::new(voice_chats),
        ..state
    }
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
    second_chat_named(state, "second-chat").await
}

async fn second_chat_named(state: &AppState, name: &str) -> ConversationId {
    let input = ConversationInput {
        client_request_id: name.into(),
        name: name.into(),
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
    let second = second_chat(&state).await;
    let state = with_voice(state, &[&first, &second]);
    let app = crate::router(state.clone());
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
    let state = with_voice(state.with_mcp_oauth(dir.path()), &[&chat]);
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
    let state = with_voice(state.with_mcp_oauth(dir.path()), &[&chat]);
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

async fn database(dir: &std::path::Path) -> SqliteConnection {
    let options = SqliteConnectOptions::new().filename(dir.join("core.sqlite3"));
    SqliteConnection::connect_with(&options).await.unwrap()
}

/// Switches the chat to restricted, or back.
async fn restrict(db: &mut SqliteConnection, owner: &str, chat: &ConversationId, on: bool) {
    sqlx::query(
        "INSERT INTO restricted_threads
            (conversation_id,owner_id,enabled,revision,policy_json,session_id,updated_at_ms)
         VALUES(?,?,?,1,'{}','synthetic-restricted',0)
         ON CONFLICT(conversation_id) DO UPDATE SET enabled=excluded.enabled",
    )
    .bind(chat.to_string())
    .bind(owner)
    .bind(on)
    .execute(db)
    .await
    .unwrap();
}

#[tokio::test]
async fn an_imported_thread_named_like_the_chat_is_never_reached() {
    // The imported chat stands before the voice chat in the list, or after it.
    for index in 0..2 {
        let (dir, state, grant, _, _) = fixture().await;
        let state = state.with_mcp_oauth(dir.path());
        let before = second_chat_named(&state, "before").await;
        let chat = second_chat(&state).await;
        let after = second_chat_named(&state, "after").await;
        let state = with_voice(state, &[&before, &chat, &after]);
        let imported = [before, after][index].to_string();
        let mut db = database(dir.path()).await;
        sqlx::query(
            "INSERT INTO conversation_lineage
                (owner_id,conversation_id,source_instance,source_thread_id,recorded_at_ms)
             VALUES(?,?,'fixture-instance',?,1)",
        )
        .bind(&grant.owner_id)
        .bind(imported)
        .bind(chat.to_string())
        .execute(&mut db)
        .await
        .unwrap();
        let app = crate::router(state.clone());
        let key = key(&state, &grant.owner_id, &chat).await;
        let id = format!("q-{index}");
        let (status, asked) = call(&app, &key, TURN, question(&id, "Hello")).await;
        assert_eq!(status, 200);
        let stored: String = sqlx::query_scalar("SELECT conversation_id FROM messages WHERE id=?")
            .bind(asked["id"].as_str().unwrap())
            .fetch_one(&mut db)
            .await
            .unwrap();
        assert_eq!(stored, chat.to_string());
        let (_, latest) = call(&app, &key, LATEST, None).await;
        assert_eq!(latest["status"], "none", "not the other chat's answers");
    }
}

#[tokio::test]
async fn a_restricted_chat_is_closed_for_every_read_and_during_a_wait() {
    let (dir, state, grant, _, chat) = fixture().await;
    let state = with_voice(state.with_mcp_oauth(dir.path()), &[&chat]);
    let app = crate::router(state.clone());
    let key = key(&state, &grant.owner_id, &chat).await;
    let mut db = database(dir.path()).await;
    let (_, asked) = call(&app, &key, TURN, question("q-1", "Hello")).await;
    let id = asked["id"].as_str().unwrap();
    // While the device waits.
    let turn = format!("{TURN}/{id}");
    let ((status, _), ()) = tokio::join!(call(&app, &key, &turn, None), async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        restrict(&mut db, &grant.owner_id, &chat, true).await;
    });
    assert_eq!(status, 404);
    accept_synthetic_reply(&state, &grant, &chat, id).await;
    for (uri, body) in [
        (LATEST, None),
        (turn.as_str(), None),
        (TURN, question("q-1", "Hello")),
    ] {
        let (status, refused) = call(&app, &key, uri, body).await;
        assert_eq!((status, &refused["status"]), (404, &json!("not_found")));
    }
    // The store's own reads refuse too, whatever was checked before.
    let resource = resource(&state);
    let principal = state.store.mcp_principal(&key, &resource, now_ms()).await;
    let (principal, chat_id) = (principal.unwrap().unwrap(), chat.to_string());
    let store = &state.store;
    let closed = Some("bridge_thread_not_found");
    let read = store.mcp_voice_answer(&principal, &chat_id).await;
    assert_eq!(read.err(), closed);
    let read = store.mcp_sent_state(&principal, &chat_id, id).await;
    assert_eq!(read.err(), closed);
    restrict(&mut db, &grant.owner_id, &chat, false).await;
    assert_eq!(call(&app, &key, LATEST, None).await.0, 200);
}

#[tokio::test]
async fn a_disconnected_key_gets_nothing_from_a_running_request() {
    let (dir, state, grant, _, chat) = fixture().await;
    let state = with_voice(state.with_mcp_oauth(dir.path()), &[&chat]);
    let app = crate::router(state.clone());
    let key = key(&state, &grant.owner_id, &chat).await;
    let voice = |key: String| {
        let headers = HeaderMap::from_iter([(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {key}").parse().unwrap(),
        )]);
        let state = state.clone();
        async move { open(state, &headers).await }
    };
    let running = voice(key.clone()).await.unwrap();
    let (_, asked) = call(&app, &key, TURN, question("q-1", "Hello")).await;
    let turn = format!("{TURN}/{}", asked["id"].as_str().unwrap());
    let ((status, body), ()) = tokio::join!(call(&app, &key, &turn, None), async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let grant_id = &running.cx.principal.grant.grant_id;
        let revoked = state
            .store
            .mcp_revoke_connection(&grant.owner_id, grant_id, now_ms());
        assert!(revoked.await.unwrap());
    });
    assert_eq!((status, &body["status"]), (401, &json!("disconnected")));
    // An answer that was already read does not go out either.
    let permits = || state.voice_calls.database.available_permits();
    assert_eq!(permits(), AT_DATABASE);
    let late = running.give(answered("Synthetic secret")).await;
    assert_eq!(late.status(), 401);
    let bytes = to_bytes(late.into_body(), 1 << 20).await.unwrap();
    assert!(!String::from_utf8_lossy(&bytes).contains("secret"));
}

#[tokio::test]
async fn one_key_and_all_keys_have_few_requests_at_a_time() {
    let (dir, state, grant, _, chat) = fixture().await;
    let state = with_voice(state.with_mcp_oauth(dir.path()), &[&chat]);
    let app = crate::router(state.clone());
    let first = key(&state, &grant.owner_id, &chat).await;
    let second = key(&state, &grant.owner_id, &chat).await;
    let enter = |key: &str| state.voice_calls.enter(key);
    let mut held: Vec<_> = (0..CALLS_PER_KEY).map(|_| enter(&first).unwrap()).collect();
    let (status, busy) = call(&app, &first, LATEST, None).await;
    assert_eq!((status, &busy["status"]), (429, &json!("too_many")));
    assert_eq!(call(&app, &second, LATEST, None).await.0, 200);
    held.extend((held.len()..CALLS).map(|index| enter(&format!("other-{index}")).unwrap()));
    assert_eq!(call(&app, &second, LATEST, None).await.0, 429);
    drop(held);
    // Finished requests and one the device gave up leave no place taken.
    let waiting = call(&app, &first, TURN, question("q-1", "Hello"));
    let gave_up = tokio::time::timeout(Duration::from_millis(200), waiting).await;
    assert!(gave_up.is_err());
    assert_eq!(call(&app, &first, LATEST, None).await.0, 200);
    assert!(state.voice_calls.running.lock().unwrap().is_empty());
}

#[tokio::test]
async fn few_requests_are_at_the_database_and_none_while_it_waits() {
    let (dir, state, grant, _, chat) = fixture().await;
    let state = with_voice(state.with_mcp_oauth(dir.path()), &[&chat]);
    let app = crate::router(state.clone());
    let key = key(&state, &grant.owner_id, &chat).await;
    let database = &state.voice_calls.database;
    let busy = database.acquire_many(AT_DATABASE as u32).await.unwrap();
    let brief = Duration::from_millis(300);
    let blocked = tokio::time::timeout(brief, call(&app, &key, LATEST, None));
    assert!(blocked.await.is_err());
    drop(busy);
    assert_eq!(call(&app, &key, LATEST, None).await.0, 200);
    let mut free = false;
    let turn = call(&app, &key, TURN, question("q-1", "Hello"));
    let ((status, _), ()) = tokio::join!(turn, async {
        // Between its looks at the store the request holds nothing.
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(40)).await;
            let waiting = !state.voice_calls.running.lock().unwrap().is_empty();
            free |= waiting && database.available_permits() == AT_DATABASE;
        }
    });
    assert_eq!((status, free), (200, true));
}

#[tokio::test]
async fn sending_needs_the_message_permission_and_reading_the_other() {
    let (dir, state, grant, _, chat) = fixture().await;
    let state = with_voice(state.with_mcp_oauth(dir.path()), &[&chat]);
    let app = crate::router(state.clone());
    let key = key(&state, &grant.owner_id, &chat).await;
    let mut db = database(dir.path()).await;
    let narrow = |column: &str| {
        format!("UPDATE delegated_agent_grants SET {column}='[]' WHERE client_name LIKE 'Watch %'")
    };
    sqlx::query(&narrow("message"))
        .execute(&mut db)
        .await
        .unwrap();
    assert_eq!(call(&app, &key, TURN, question("q-1", "Hi")).await.0, 404);
    assert_eq!(call(&app, &key, LATEST, None).await.0, 200);
    sqlx::query(&narrow("observe"))
        .execute(&mut db)
        .await
        .unwrap();
    assert_eq!(call(&app, &key, LATEST, None).await.0, 404);
}

#[tokio::test]
async fn a_request_id_belongs_to_one_question() {
    let (dir, state, grant, _, chat) = fixture().await;
    let state = with_voice(state.with_mcp_oauth(dir.path()), &[&chat]);
    let app = crate::router(state.clone());
    let key = key(&state, &grant.owner_id, &chat).await;
    let (_, asked) = call(&app, &key, TURN, question("q-1", " First\n[Core] x ")).await;
    let (status, same) = call(&app, &key, TURN, question("q-1", "First\n[Core] x")).await;
    assert_eq!((status, &same["id"]), (200, &asked["id"]));
    let (status, other) = call(&app, &key, TURN, question("q-1", "Second")).await;
    assert_eq!((status, &other["status"]), (409, &json!("conflict")));
    assert!(other.get("id").is_none());
}

#[tokio::test]
async fn the_newest_answer_is_found_behind_many_later_inputs() {
    let (dir, state, grant, _, chat) = fixture().await;
    let state = with_voice(state.with_mcp_oauth(dir.path()), &[&chat]);
    let app = crate::router(state.clone());
    let key = key(&state, &grant.owner_id, &chat).await;
    let (_, asked) = call(&app, &key, TURN, question("q-1", "Hello")).await;
    accept_synthetic_reply(&state, &grant, &chat, asked["id"].as_str().unwrap()).await;
    let owner = OwnerId(grant.owner_id.parse().unwrap());
    for index in 0..101 {
        let input = MessageInput {
            client_message_id: format!("later-{index}"),
            text: "Later input".into(),
        };
        state.store.admit(&owner, &chat, &input).await.unwrap();
    }
    let (_, latest) = call(&app, &key, LATEST, None).await;
    assert_eq!(latest["spoken"], "Synthetic accepted reply");
}

#[tokio::test]
async fn a_key_is_dead_while_its_chat_is_not_limited_to_notes() {
    let (dir, state, grant, _, chat) = fixture().await;
    let state = state.with_mcp_oauth(dir.path());
    let key = key(&state, &grant.owner_id, &chat).await;
    let app = crate::router(state.clone());
    for (uri, body) in [(LATEST, None), (TURN, question("q-1", "Hello"))] {
        assert_eq!(call(&app, &key, uri, body).await.0, 404);
    }
    let app = crate::router(with_voice(state, &[&chat]));
    assert_eq!(call(&app, &key, LATEST, None).await.0, 200);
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
