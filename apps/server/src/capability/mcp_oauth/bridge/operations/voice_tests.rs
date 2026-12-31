//! Voice keys through the canonical router: synthetic chats and texts, and a
//! scripted model on the other end of the socket.
use super::*;
use crate::mcp_oauth::bridge::tests::{fixture, TempDir};
use axum::{
    body::{to_bytes, Body},
    http::Request,
};
use orkestr_v2_contracts::{ConversationId, ConversationInput};
use orkestr_v2_store_sqlite::mcp_oauth::Grant;
use sqlx::{sqlite::SqliteConnectOptions, Connection, SqliteConnection};
use tower::ServiceExt as _;

/// One HTTP call with `key` as bearer.
pub(in super::super) async fn call(
    app: &Router,
    key: &str,
    uri: &str,
    body: Option<Value>,
) -> (u16, Value) {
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

/// Answers each message of a question by its round; none means silence.
type Script = dyn Fn(usize, &str) -> Option<String> + Send + Sync;

/// A model process on a socket, which keeps what it was told.
struct Scripted {
    script: Arc<Script>,
    told: Arc<Mutex<Vec<String>>>,
    running: Arc<Mutex<usize>>,
}

impl Model for Scripted {
    fn open(&self, model: &str) -> Opened {
        assert_eq!(model, "claude-haiku-5-5");
        let (ours, theirs) = UnixStream::pair().unwrap();
        let (script, told) = (self.script.clone(), self.told.clone());
        let running = self.running.clone();
        *running.lock().unwrap() += 1;
        tokio::spawn(async move {
            let mut stream = BufReader::new(theirs);
            let mut line = String::new();
            for at in 0.. {
                line.clear();
                if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
                    break;
                }
                let message: Value = serde_json::from_str(&line).unwrap();
                let content = message["message"]["content"].as_str().unwrap();
                told.lock().unwrap().push(content.to_owned());
                if let Some(text) = script(at, content) {
                    let event = json!({"type":"result","subtype":"success","result":text});
                    let lines = format!("{{\"type\":\"system\"}}\n{event}\n");
                    stream.write_all(lines.as_bytes()).await.unwrap();
                }
            }
            *running.lock().unwrap() -= 1;
        });
        Box::pin(async { Ok(ours) })
    }
}

pub(in super::super) struct Lab {
    pub(in super::super) dir: TempDir,
    pub(in super::super) state: AppState,
    pub(in super::super) app: Router,
    pub(in super::super) grant: Grant,
    assistant: String,
    /// The chat called "Fixture".
    pub(in super::super) chat: ConversationId,
    told: Arc<Mutex<Vec<String>>>,
    running: Arc<Mutex<usize>>,
}

pub(in super::super) async fn lab(
    script: impl Fn(usize, &str) -> Option<String> + Send + Sync + 'static,
) -> Lab {
    let (dir, state, grant, assistant, chat) = fixture().await;
    let mut state = state.with_mcp_oauth(dir.path());
    let (told, running) = (Arc::default(), Arc::default());
    state.voice_model = Some(Arc::new(Scripted {
        script: Arc::new(script),
        told: Arc::clone(&told),
        running: Arc::clone(&running),
    }));
    Lab {
        app: crate::router(state.clone()),
        dir,
        state,
        grant,
        assistant,
        chat,
        told,
        running,
    }
}

pub(in super::super) fn say(text: &str) -> Option<String> {
    Some(json!({"say":text}).to_string())
}

pub(in super::super) fn note(chat: &str, text: &str, lang: &str) -> Option<String> {
    Some(json!({"note":chat,"text":text,"lang":lang}).to_string())
}

/// The id the model was given for the chat `name`.
fn id(content: &str, name: &str) -> String {
    let before = content
        .split(&format!("\",\"name\":\"{name}\""))
        .next()
        .unwrap();
    before.rsplit('"').next().unwrap().to_owned()
}

fn read(content: &str, name: &str) -> Option<String> {
    Some(json!({"read":id(content, name)}).to_string())
}

impl Lab {
    pub(in super::super) async fn key(&self, device: &str) -> String {
        let resource = resource(&self.state);
        let owner = &self.grant.owner_id;
        let key = (self.state.store).mcp_issue_voice_key(owner, device, &resource, now_ms());
        key.await.unwrap()
    }

    pub(in super::super) async fn ask(&self, key: &str, id: &str, text: &str) -> (u16, Value) {
        let question = json!({"request_id":id,"text":text});
        call(&self.app, key, TURN, Some(question)).await
    }

    async fn chat(&self, name: &str) -> ConversationId {
        let input = ConversationInput {
            client_request_id: format!("chat-{}", name.len()),
            name: name.into(),
        };
        let (store, credential) = (&self.state.store, "ab".repeat(32));
        let made = store.create_conversation_authenticated(&credential, &input);
        made.await.unwrap().0.conversation_id
    }

    pub(in super::super) async fn notes(&self) -> Vec<(String, String, String)> {
        sqlx::query_as(
            "SELECT m.conversation_id,m.text,a.author FROM messages m
               JOIN message_authors a ON a.message_id=m.id
              WHERE m.request_key LIKE 'mcp:voice%' ORDER BY m.rowid",
        )
        .fetch_all(&mut database(self.dir.path()).await)
        .await
        .unwrap()
    }

    pub(in super::super) async fn disconnect(&self) {
        let (store, owner) = (&self.state.store, &self.grant.owner_id);
        for connection in store.mcp_connections(owner, now_ms()).await.unwrap() {
            if connection.client_name.ends_with(" voice key") {
                let ended = store.mcp_revoke_connection(owner, &connection.grant_id, now_ms());
                assert!(ended.await.unwrap());
            }
        }
    }

    async fn no_process(&self) {
        for _ in 0..100 {
            if *self.running.lock().unwrap() == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the model process still runs");
    }
}

pub(in super::super) async fn database(dir: &std::path::Path) -> SqliteConnection {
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
async fn a_question_is_answered_once_and_shown_in_the_voice_chat() {
    let lab = lab(|_, _| say("Two chats **wait** for you.")).await;
    let key = lab.key("Watch").await;
    let (status, answer) = lab.ask(&key, "q-1", " What waits? ").await;
    assert_eq!((status, &answer["status"]), (200, &json!("answered")));
    assert_eq!(answer["spoken"], "Two chats wait for you.");
    assert_eq!(answer["more"], false);
    lab.no_process().await;

    // The same question again asks no model; another text is refused.
    assert_eq!(lab.ask(&key, "q-1", "What waits?").await.1, answer);
    let (status, other) = lab.ask(&key, "q-1", "Something else").await;
    assert_eq!((status, &other["status"]), (409, &json!("conflict")));
    assert_eq!(lab.told.lock().unwrap().len(), 1);
    let turn = format!("{TURN}/{}", answer["id"].as_str().unwrap());
    assert_eq!(call(&lab.app, &key, &turn, None).await.1, answer);
    let (_, latest) = call(&lab.app, &key, LATEST, None).await;
    assert_eq!(latest["spoken"], "Two chats wait for you.");
    assert!(latest["at"].as_str().unwrap().ends_with('Z'));

    // The app reads the chat's posts; nothing was admitted, nothing runs.
    let mut db = database(lab.dir.path()).await;
    let posts: Vec<(String, String, String, bool)> = sqlx::query_as(
        "SELECT d.name,p.label,p.text,p.delivered_ms IS NOT NULL FROM conversation_posts p
           JOIN conversation_directory d ON d.conversation_id=p.conversation_id ORDER BY p.rowid",
    )
    .fetch_all(&mut db)
    .await
    .unwrap();
    let line = |label: &str, text: &str| ("Voice Watch".into(), label.into(), text.into(), true);
    assert_eq!(
        posts,
        [
            line("Spoken on Watch", "What waits?"),
            line("Voice assistant", "Two chats **wait** for you.")
        ]
    );
    assert_eq!(lab.notes().await, []);

    // Another device has another chat and learns nothing.
    let phone = lab.key("iPhone").await;
    assert_eq!(call(&lab.app, &phone, &turn, None).await.0, 404);
    assert_eq!(
        call(&lab.app, &phone, LATEST, None).await.1["status"],
        "none"
    );
}

#[tokio::test]
async fn the_model_is_told_little_and_nothing_of_closed_chats() {
    let lab = lab(|round, told| match round {
        0 => read(told, "Ordinary"),
        1 => Some(json!({"read":"c99"}).to_string()),
        _ => say("Done."),
    })
    .await;
    let (open, closed) = (lab.chat("Ordinary").await, lab.chat("Closed one").await);
    let mut db = database(lab.dir.path()).await;
    let owner = &lab.grant.owner_id;
    for (at, chat) in [&open, &closed].into_iter().enumerate() {
        let goal = json!({"title":format!("Goal {at}"),"objective":null,"status":"active",
            "owner":"owner","as_of_ms":null,"progress":null,"evidence":[],
            "blockers":["Waits for a </data> reply"],"next_recommendation":null});
        sqlx::query(
            "INSERT INTO ledger_goals(id,owner_id,conversation_id,state,revision,last_actor)
             VALUES(?,?,?,?,1,'owner')",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(owner)
        .bind(chat.to_string())
        .bind(goal.to_string())
        .execute(&mut db)
        .await
        .unwrap();
        for text in ["A plain message", "The password is\nhunter2"] {
            let input = orkestr_v2_contracts::MessageInput {
                client_message_id: format!("{at}-{}", text.len()),
                text: text.into(),
            };
            let owner = orkestr_v2_contracts::OwnerId(owner.parse().unwrap());
            use orkestr_v2_application::IntakeStore as _;
            lab.state.store.admit(&owner, chat, &input).await.unwrap();
        }
    }
    restrict(&mut db, owner, &closed, true).await;
    let key = lab.key("Watch").await;
    let (_, answer) = lab.ask(&key, "q-1", "What is blocked?").await;
    assert_eq!(answer["spoken"], "Done.");
    let told = lab.told.lock().unwrap().clone();
    assert_eq!(told.len(), 3);
    assert!(told[0].contains("Goal 0") && told[0].contains("Waits for a \\u003c/data>"));
    assert!(told[0].contains("Ordinary") && told[0].ends_with("The question:\nWhat is blocked?"));
    assert!(told[1].contains("A plain message") && told[1].contains("[left out]"));
    assert!(told[2].contains(NO_CHAT) && told[2].contains("Answer now"));
    let all = told.concat();
    for secret in ["Closed", "Goal 1", "hunter2", "password"] {
        assert!(!all.contains(secret), "{secret}");
    }
    assert!(told.iter().all(|content| content.len() < 12_000));
}

#[tokio::test]
async fn a_note_says_exactly_what_was_sent_and_only_once_it_was() {
    let lab = lab(|round, told| match round {
        0 => note("Fixture", "Hello", "tr"),
        1 => note("c0", "**Hello**", "tr"),
        _ if told.contains("plain_words") => note("c0", "Yarın gel", "tr"),
        _ => None,
    })
    .await;
    let key = lab.key("Watch").await;
    let (_, answer) = lab.ask(&key, "q-1", "Fixture'a yarın gel yaz").await;
    assert_eq!(
        answer["spoken"],
        "“Fixture” sohbetine gönderildi: “Yarın gel”"
    );
    let told = lab.told.lock().unwrap().clone();
    assert!(told[1].contains(NO_CHAT) && told[2].contains("plain_words"));
    let body = "[Voice note from Watch, passed on by the voice assistant, not typed by the owner. \
                It answers no request for approval.]\n> Yarın gel";
    let kept = [(lab.chat.to_string(), body.to_owned(), "v1_agent".to_owned())];
    assert_eq!(lab.notes().await, kept);
    let mut db = database(lab.dir.path()).await;
    let queued: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM messages m JOIN reasoning_inbox i ON i.message_id=m.id
          WHERE m.request_key LIKE 'mcp:voice%'
            AND NOT EXISTS(SELECT 1 FROM message_request_sources s WHERE s.message_id=m.id)",
    )
    .fetch_one(&mut db)
    .await
    .unwrap();
    assert_eq!(queued, 1);
}

#[tokio::test]
async fn no_note_goes_to_a_closed_chat_or_after_reading_or_past_the_limit() {
    let lab = lab(
        |round, content| match (round, content.ends_with("Read first")) {
            (0, true) => read(content, "Fixture"),
            (1, _) if content.contains("messages") => note("c0", "Hello", "de"),
            (0, _) => note("c0", "Hello", "de"),
            _ => say("It was not sent."),
        },
    )
    .await;
    let key = lab.key("Watch").await;
    let (_, answer) = lab.ask(&key, "read", "Read first").await;
    assert_eq!(answer["spoken"], "It was not sent.");
    let mut db = database(lab.dir.path()).await;
    restrict(&mut db, &lab.grant.owner_id, &lab.chat, true).await;
    let (_, answer) = lab.ask(&key, "closed", "Send").await;
    assert_eq!(answer["spoken"], "It was not sent.");
    assert_eq!(lab.notes().await, []);
    restrict(&mut db, &lab.grant.owner_id, &lab.chat, false).await;
    for index in 0..=10 {
        let (_, answer) = lab.ask(&key, &format!("n-{index}"), "Send").await;
        let sent = answer["spoken"] == "An „Fixture“ gesendet: „Hello“";
        assert_eq!(sent, index < 10, "{index}: {answer}");
    }
    assert_eq!(lab.notes().await.len(), 10);
    assert!(lab
        .told
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .contains("note_limit"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_answer_comes_later_and_a_silent_model_is_ended() {
    // The model holds this answer until the test has been told to wait.
    let (answer_now, held) = std::sync::mpsc::channel::<()>();
    let held = Mutex::new(held);
    let lab = lab(move |round, content| match round {
        0 if content.ends_with("Slow") => {
            tokio::task::block_in_place(|| held.lock().unwrap().recv()).ok()?;
            say("Late answer.")
        }
        0 if content.ends_with("Loop") => read(content, "Fixture"),
        0 => None,
        _ => Some(json!({"read":"c0"}).to_string()),
    });
    let lab = lab.await;
    let key = lab.key("Watch").await;
    let (_, answer) = lab.ask(&key, "loop", "Loop").await;
    assert_eq!(
        (&answer["status"], lab.told.lock().unwrap().len()),
        (&json!("failed"), 3)
    );
    lab.no_process().await;

    let (_, silent) = lab.ask(&key, "q-1", "Silent").await;
    assert_eq!(silent["status"], "working");
    // Two questions at a time; a third is not even kept.
    let work = lab.state.voice_calls.begin("other".into()).unwrap();
    let (status, busy) = lab.ask(&key, "q-2", "Third").await;
    assert_eq!((status, &busy["status"]), (429, &json!("too_many")));
    drop(work);
    // Disconnecting ends the process and the wait.
    let turn = format!("{TURN}/{}", silent["id"].as_str().unwrap());
    let ((status, body), ()) = tokio::join!(call(&lab.app, &key, &turn, None), lab.disconnect());
    assert_eq!((status, &body["status"]), (401, &json!("disconnected")));
    lab.no_process().await;
    for (uri, body) in [
        (LATEST, None),
        (TODAY, None),
        (TURN, Some(json!({"request_id":"q","text":"Hi"}))),
    ] {
        assert_eq!(call(&lab.app, &key, uri, body).await.0, 401);
    }

    let key = lab.key("Watch").await;
    assert_eq!(lab.ask(&key, "slow", "Slow").await.1["status"], "working");
    answer_now.send(()).unwrap();
    let mut latest = Value::Null;
    for _ in 0..100 {
        latest = call(&lab.app, &key, LATEST, None).await.1;
        if latest["spoken"] == "Late answer." {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(latest["spoken"], "Late answer.");
}

#[tokio::test]
async fn a_key_opens_only_the_voice_routes_and_only_an_open_voice_chat() {
    let lab = lab(|_, _| say("Hi.")).await;
    let key = lab.key("Watch").await;
    let list = json!({"jsonrpc":"2.0","id":1,"method":"tools/list"});
    assert_eq!(call(&lab.app, &key, "/mcp", Some(list)).await.0, 401);
    for path in [
        "/api/v2/chats",
        "/api/v2/conversations",
        "/api/v2/mcp-oauth/connections",
    ] {
        assert_eq!(call(&lab.app, &key, path, None).await.0, 401, "{path}");
    }
    for token in [lab.assistant.as_str(), &"ab".repeat(32), ""] {
        let (status, refused) = call(&lab.app, token, LATEST, None).await;
        assert_eq!((status, &refused["status"]), (401, &json!("disconnected")));
        assert!(refused["spoken"].is_string());
    }
    for body in [
        json!({"request_id":"empty","text":"  "}),
        json!({"request_id":"more","text":"Hi","owner_input_source":"web_composer"}),
        json!({"text":"Hi"}),
    ] {
        let (status, refused) = call(&lab.app, &key, TURN, Some(body)).await;
        assert_eq!((status, &refused["status"]), (400, &json!("invalid")));
        assert_eq!(refused.get("code"), None);
    }
    let (status, today) = call(&lab.app, &key, TODAY, None).await;
    assert_eq!((status, &today["inbox"]["rows"]), (200, &json!([])));
    // No end date.
    let ten_years = now_ms() + 10 * 365 * 86_400_000;
    let resource = resource(&lab.state);
    let voice = lab.state.store.mcp_voice(&key, &resource, ten_years);
    let own = ConversationId(voice.await.unwrap().conversation.parse().unwrap());
    let mut db = database(lab.dir.path()).await;
    restrict(&mut db, &lab.grant.owner_id, &own, true).await;
    assert_eq!(lab.ask(&key, "q-1", "Hi").await.0, 404);
    for path in [LATEST, TODAY] {
        assert_eq!(call(&lab.app, &key, path, None).await.0, 404);
    }
}

#[tokio::test]
async fn keys_requests_and_questions_have_limits() {
    let lab = lab(|_, _| say("Hi.")).await;
    let key = lab.key("Watch").await;
    let enter = |key: &str| lab.state.voice_calls.enter(key);
    let mut held: Vec<_> = (0..CALLS_PER_KEY).map(|_| enter(&key).unwrap()).collect();
    assert_eq!(call(&lab.app, &key, LATEST, None).await.0, 429);
    held.extend((held.len()..CALLS).map(|index| enter(&format!("other-{index}")).unwrap()));
    assert!(enter("one more").is_none());
    drop(held);
    for index in 0..=60 {
        let (status, body) = lab.ask(&key, &format!("q-{index}"), "Hi").await;
        let expected = if index < 60 { 200 } else { 429 };
        assert_eq!(status, expected, "{index}: {body}");
        lab.no_process().await;
        while !lab.state.voice_calls.asked.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    }
    let resource = resource(&lab.state);
    for _ in 1..16 {
        lab.key("Watch").await;
    }
    let (store, owner) = (&lab.state.store, &lab.grant.owner_id);
    let more = store.mcp_issue_voice_key(owner, "Watch", &resource, now_ms());
    assert!(more.await.is_err());
}

#[tokio::test]
async fn voice_routes_are_absent_without_the_configuration() {
    let (_dir, state, _, _, _) = fixture().await;
    let app = crate::router(state);
    assert_eq!(call(&app, "x", LATEST, None).await.0, 404);
    assert_eq!(
        call(&app, "x", TURN, Some(json!({"request_id":"q","text":"Hi"})))
            .await
            .0,
        404
    );
}

#[tokio::test]
async fn a_note_goes_only_to_the_very_chat_the_model_was_told_of() {
    let lab = lab(|round, told| match round {
        0 => note(&id(told, "Finance"), "Hello", "en"),
        _ => say("Not sent."),
    })
    .await;
    lab.chat("Finance").await;
    lab.chat("FINANCE ").await;
    let key = lab.key("Watch").await;
    lab.key("iPhone").await;
    let (_, answer) = lab.ask(&key, "two", "Send").await;
    assert_eq!(answer["spoken"], "Not sent.");
    let told = lab.told.lock().unwrap().concat();
    assert!(told.contains("several_chats_have_this_name"));
    assert!(!told.contains("Voice iPhone"));

    // It gets another name while the model works.
    let (store, resource) = (&lab.state.store, resource(&lab.state));
    let known = store.mcp_voice_context(&key, &resource, "q", now_ms());
    let chats = known.await.unwrap().1;
    let chat = chats.iter().find(|chat| chat.name == "Finance").unwrap();
    sqlx::query("UPDATE conversation_directory SET name='Old' WHERE name='Finance'")
        .execute(&mut database(lab.dir.path()).await)
        .await
        .unwrap();
    let say = |name: &str| name.to_owned();
    let sent = store.mcp_voice_note(&key, &resource, "q", MODEL, (chat, "Hi"), say, now_ms());
    assert_eq!(sent.await, Err("this_chat_changed"));
    assert_eq!(lab.notes().await, []);
}

#[tokio::test]
async fn a_question_too_long_and_one_with_a_secret_have_their_own_codes() {
    let lab = lab(|_, _| say("Hi.")).await;
    let key = lab.key("Watch").await;
    // The limit counts bytes.
    assert_eq!(lab.ask(&key, "fits", &"ü".repeat(2000)).await.0, 200);
    let long = "ü".repeat(2000) + "x";
    let secret = "My password is hunter2";
    for (id, text, expected, code) in [
        ("long", long.clone(), 413, "too_long"),
        ("secret", secret.into(), 400, "secret"),
        ("both", format!("{long}\n{secret}"), 400, "secret"),
    ] {
        let (status, refused) = lab.ask(&key, id, &text).await;
        assert_eq!((status, &refused["code"]), (expected, &json!(code)), "{id}");
        assert_eq!(refused["status"], "invalid", "{id}");
        assert!(refused["spoken"].is_string(), "{id}");
    }
    assert_eq!(lab.told.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn passwords_are_neither_taken_nor_kept_nor_sent() {
    let lab = lab(|round, told| match round {
        0 if told.ends_with("Tell me") => say("The password is hunter2"),
        0 => note("c0", "The password is hunter2", "en"),
        _ => say("Not sent."),
    })
    .await;
    let key = lab.key("Watch").await;
    let (status, refused) = lab.ask(&key, "q-1", "My password is hunter2").await;
    assert_eq!((status, &refused["status"]), (400, &json!("invalid")));
    assert_eq!(lab.told.lock().unwrap().len(), 0);
    let (_, answer) = lab.ask(&key, "q-2", "Tell me").await;
    assert!(answer["spoken"]
        .as_str()
        .unwrap()
        .contains("may hold a password"));
    assert_eq!(lab.ask(&key, "q-3", "Send").await.1["spoken"], "Not sent.");
    assert_eq!(lab.notes().await, []);
    let mut db = database(lab.dir.path()).await;
    let kept: i64 =
        sqlx::query_scalar("SELECT count(*) FROM conversation_posts WHERE text LIKE '%hunter2%'")
            .fetch_one(&mut db)
            .await
            .unwrap();
    assert_eq!(kept, 0);
}

#[tokio::test]
async fn repeats_and_refusals_do_not_need_the_writer() {
    let lab = lab(|_, _| say("Hi.")).await;
    let key = lab.key("Watch").await;
    let (_, first) = lab.ask(&key, "q-1", "Hi").await;
    lab.no_process().await;
    let mut db = database(lab.dir.path()).await;
    let writer = db.begin_with("BEGIN IMMEDIATE").await.unwrap();
    assert_eq!(lab.ask(&key, "q-1", "Hi").await.1, first);
    assert_eq!(lab.ask(&key, "q-1", "Other").await.0, 409);
    let calls = &lab.state.voice_calls;
    let _busy = [calls.begin("a".into()), calls.begin("b".into())].map(Option::unwrap);
    assert_eq!(lab.ask(&key, "q-2", "Hi").await.0, 429);
    drop(writer);
}

#[test]
fn only_one_closed_object_is_an_action() {
    assert!(matches!(reply(" Just words "), Some(Reply::Say { say }) if say == "Just words"));
    assert!(matches!(reply("{\"read\":\"c1\"}\n"), Some(Reply::Read { read }) if read == "c1"));
    let note = "{\"note\":\"c1\",\"text\":\"Hi\",\"lang\":\"en\"}";
    assert!(matches!(reply(note), Some(Reply::Note { .. })));
    for text in [
        format!("For example {note}"),
        format!("```json\n{note}\n```"),
        format!("{note}{note}"),
        note.replace("}", ",\"say\":\"Hi\"}"),
        "{\"note\":\"c1\"}".into(),
        "{\"say\":\"a\",\"say\":\"b\"}".into(),
    ] {
        assert!(reply(&text).is_none(), "{text}");
    }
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
