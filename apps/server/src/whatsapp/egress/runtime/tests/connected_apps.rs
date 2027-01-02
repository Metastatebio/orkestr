//! 2026-12-29: an assistant asked a chat through the owner's connected app,
//! and the chat's WhatsApp group showed neither the question nor the answer.
use super::host_results::{count, deep, Deep};
use super::*;
use crate::whatsapp::egress::runtime::connected_apps::FULL_TEXT;
use orkestr_v2_store_sqlite::mcp_oauth::{
    grant_id_for_agent, FilePermission, Grant, Permission, SendRequest,
};
use std::sync::Mutex;

const RESOURCE: &str = "https://core.example.test/mcp";
const MEMBERS: [&str; 2] = ["owner@c.us", "sender@c.us"];

/// The app's access token, for a connection with this label.
async fn sign_in(h: &Harness, deep: &Deep<'_>, client: &str, label: &str) -> String {
    let now = crate::deploy_drain::now_ms();
    let grant = Grant {
        grant_id: grant_id_for_agent(client),
        owner_id: deep.owner.to_string(),
        agent_id: client.into(),
        client_id: client.into(),
        client_name: label.into(),
        observe: Permission::All,
        reply: Permission::All,
        message: Permission::All,
        files: FilePermission::None,
        whatsapp_read: vec![],
        created_at_ms: now,
    };
    h.store.mcp_upsert_grant(&grant).await.unwrap();
    let scopes = ["threads:read".to_owned(), "threads:message".to_owned()];
    h.store
        .mcp_issue_tokens(client, &grant.grant_id, RESOURCE, &scopes, now)
        .await
        .unwrap()
        .access_token
}

struct App<'a> {
    h: &'a Harness,
    token: String,
    thread: String,
}

impl App<'_> {
    async fn write(&self, request_id: &str, text: &str) {
        self.send(request_id, text, false).await;
    }

    async fn send(&self, request_id: &str, text: &str, deliver_to_whatsapp: bool) {
        let request = SendRequest {
            thread_id: &self.thread,
            request_id,
            text,
            deliver_to_whatsapp,
        };
        let now = crate::deploy_drain::now_ms();
        self.h
            .store
            .mcp_send(&self.token, RESOURCE, request, now)
            .await
            .unwrap();
    }
}

/// A WhatsApp session that answers each member read with `members`; without
/// any the read fails.
async fn serve(h: &Harness, members: &Arc<Mutex<Vec<&'static str>>>) -> JoinHandle<()> {
    let (mut leaf, _) = h.connect().await;
    let members = members.clone();
    tokio::spawn(async move {
        while let Ok(frame) = read_frame(&mut leaf).await {
            if frame["kind"] != "group_command" {
                continue;
            }
            assert_eq!(frame["command"]["type"], "group_metadata");
            assert_eq!(frame["command"]["chat_id"], CHAT);
            let members = members.lock().unwrap().clone();
            let result = if members.is_empty() {
                json!({"state":"failed","code":"transport_unavailable","dispatch":"not_attempted"})
            } else {
                let members: Vec<Value> = members
                    .iter()
                    .map(|id| json!({"participant_id":id,"admin":false}))
                    .collect();
                json!({"state":"metadata","chat_id":CHAT,"creator_id":"sender@c.us","members":members})
            };
            report(
                &mut leaf,
                json!({"schema_version":1,"kind":"group_result","account_id":ACCOUNT,
                       "session_epoch":frame["session_epoch"],"command_id":frame["command_id"],
                       "observed_at_ms":"2","result":result}),
            )
            .await;
        }
    })
}

/// The chat before Core's route starts; the sending account is one of the
/// owner's.
async fn chat() -> Harness {
    let h = Harness::with_manifest_policy(true).await;
    let path = h.pki.path("manifest.json");
    let mut manifest: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    manifest["bindings"][0]["aliases"].as_array_mut().unwrap().push(
        json!({"sender_id":"sender@c.us","participant_id":"owner","role":"owner","label":"Owner"}),
    );
    std::fs::write(&path, manifest.to_string()).unwrap();
    h.enroll().await;
    h
}

fn all(texts: &[String], expected: &[(&str, usize)]) {
    for (text, times) in expected {
        assert_eq!(count(texts, text), *times, "{text}: {texts:?}");
    }
}

/// The owner's own group: each message once, whole, then its answer. A
/// message from before the first start with this stays out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owners_group_sees_an_apps_message_and_its_answer_once() {
    let h = chat().await;
    let deep = deep(&h).await;
    let token = sign_in(&h, &deep, "fixture-app", "Fixture *App*").await;
    let app = App {
        h: &h,
        token,
        thread: deep.conversation.to_string(),
    };
    app.write("old", "Question before the start.").await;
    deep.answer("Answer before the start.").await;
    let members = Arc::new(Mutex::new(MEMBERS.to_vec()));
    let route = h.start().await;
    wait_authority(&route).await;
    // Without a session nobody can say who is in the chat: it waits.
    app.write("first", "What do the numbers say?").await;
    deep.answer("The numbers say seven.").await;
    let texts = deep.settled("before-the-session").await;
    all(&texts, &[("What do the numbers", 0), ("say seven", 0)]);
    let leaf = serve(&h, &members).await;
    let (effect, text) = wait_send_text(&h, "What do the numbers say?").await;
    assert!(
        effect.starts_with("whatsapp-egress:web_mirror:"),
        "{effect}"
    );
    assert!(
        text.contains("From Fixture App: What do the numbers say?"),
        "{text}"
    );
    let (effect, _) = wait_send_text(&h, "The numbers say seven.").await;
    assert!(
        effect.starts_with("whatsapp-egress:web_answer:"),
        "{effect}"
    );
    // The app repeats a request whose answer it did not get.
    app.write("first", "What do the numbers say?").await;

    let long: Vec<String> = (1..=900).map(|n| format!("Line number {n}.")).collect();
    app.write("long", &long.join("\n")).await;
    deep.answer("NO_REPLY").await;
    // The app asks for the delivery itself: still one answer.
    app.send("delivered", "Tell the group.", true).await;
    deep.answer("The group is told.").await;
    // The voice app tells its answers itself.
    let voice = App {
        token: sign_in(&h, &deep, "fixture-voice", "Fixture voice key").await,
        thread: app.thread.clone(),
        h: &h,
    };
    voice.write("note", "A spoken note.").await;
    deep.answer("Answer to the spoken note.").await;
    wait_send_text(&h, "Tell the group.").await;
    wait_send_text(&h, "The group is told.").await;
    route.shutdown().await;
    leaf.abort();

    app.write("away", "Question during the restart.").await;
    let route = h.start().await;
    wait_authority(&route).await;
    let leaf = serve(&h, &members).await;
    wait_send_text(&h, "Question during the restart.").await;
    deep.answer("Answer after the restart.").await;
    wait_send_text(&h, "Answer after the restart.").await;
    let texts = deep.settled("after-the-restart").await;
    all(
        &texts,
        &[
            ("before the start.", 0),
            ("What do the numbers say?", 1),
            ("The numbers say seven.", 1),
            ("Line number 1.\n", 1),
            ("Line number 900.", 1),
            ("Full text in the app", 0),
            ("NO_REPLY", 0),
            ("Tell the group.", 1),
            ("The group is told.", 1),
            ("spoken note", 0),
            ("Question during the restart.", 1),
            ("Answer after the restart.", 1),
        ],
    );
    route.shutdown().await;
    leaf.abort();
}

/// A group with someone else gets one line and no answer, now and later. The
/// owner can name the group for the full text while Core runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_group_with_other_people_gets_one_line_unless_the_owner_names_it() {
    let h = chat().await;
    let deep = deep(&h).await;
    let app = App {
        token: sign_in(&h, &deep, "fixture-app", "Fixture App").await,
        thread: deep.conversation.to_string(),
        h: &h,
    };
    let members = Arc::new(Mutex::new(vec!["owner@c.us", "sender@c.us", "guest@c.us"]));
    let route = h.start().await;
    wait_authority(&route).await;
    let leaf = serve(&h, &members).await;
    app.write("one", "Private question one.").await;
    let line = "From Fixture App: new message, text in the app";
    let (effect, _) = wait_send_text(&h, line).await;
    assert!(
        effect.starts_with("whatsapp-egress:connected_app_notice:"),
        "{effect}"
    );
    deep.answer("Private answer one.").await;
    // A list that cannot be read is no proof that the owner is alone.
    members.lock().unwrap().clear();
    app.write("two", "Private question two.").await;
    deep.answer("Private answer two.").await;
    deep.settled("two-lines").await;
    // The app's own request for the delivery changes nothing.
    app.send("delivered", "Private question for the group.", true)
        .await;
    deep.answer("Private answer for the group.").await;
    deep.settled("three-lines").await;

    let list = h.pki.path(FULL_TEXT);
    std::fs::write(&list, format!("{} Synthetic chat\n", app.thread)).unwrap();
    app.write("three", "Shared question three.").await;
    wait_send_text(&h, "From Fixture App: Shared question three.").await;
    deep.answer("Shared answer three.").await;
    wait_send_text(&h, "Shared answer three.").await;
    // Named no more, and someone joined between the question and its answer.
    std::fs::remove_file(&list).unwrap();
    *members.lock().unwrap() = MEMBERS.to_vec();
    app.write("four", "Shown question four.").await;
    wait_send_text(&h, "Shown question four.").await;
    members.lock().unwrap().push("guest@c.us");
    deep.answer("Private answer four.").await;
    let instead = "Answer to Fixture App: text in the app";
    wait_send_text(&h, instead).await;
    route.shutdown().await;
    leaf.abort();

    // Alone again: what the group did not get then does not come now.
    std::fs::write(&list, &app.thread).unwrap();
    let route = h.start().await;
    wait_authority(&route).await;
    let leaf = serve(&h, &members).await;
    let texts = deep.settled("named-again").await;
    all(
        &texts,
        &[
            (line, 3),
            ("Private question", 0),
            ("Private answer for", 0),
            ("Private answer one.", 0),
            ("Private answer two.", 0),
            ("Shared question three.", 1),
            ("Shared answer three.", 1),
            ("Shown question four.", 1),
            ("Private answer four.", 0),
            (instead, 1),
        ],
    );
    route.shutdown().await;
    leaf.abort();
}

/// In a chat that names only the owner's number, the sending account counts as
/// his once Orkestr is known to have created the group.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_creator_counts_only_in_a_group_orkestr_created() {
    let h = Harness::with_manifest_policy(true).await;
    h.enroll().await;
    let deep = deep(&h).await;
    let app = App {
        token: sign_in(&h, &deep, "fixture-app", "Fixture App").await,
        thread: deep.conversation.to_string(),
        h: &h,
    };
    let members = Arc::new(Mutex::new(MEMBERS.to_vec()));
    let route = h.start().await;
    wait_authority(&route).await;
    let leaf = serve(&h, &members).await;
    app.write("one", "Question one.").await;
    let line = "From Fixture App: new message, text in the app";
    wait_send_text(&h, line).await;
    sqlx::query(
        "INSERT INTO whatsapp_chat_provisions(owner_id,request_key,conversation_id,name,
           v1_thread_id,remote_thread_id,chat_id,stage,created_at_ms,updated_at_ms)
         VALUES(?,?,?,'Synthetic','whatsapp-core:fixture',?,?,6,1,1)",
    )
    .bind(deep.owner.to_string())
    .bind(Uuid::new_v4().to_string())
    .bind(deep.conversation.to_string())
    .bind(Uuid::new_v4().to_string())
    .bind(CHAT)
    .execute(&mut h.db().await)
    .await
    .unwrap();
    app.write("two", "Question two.").await;
    wait_send_text(&h, "Question two.").await;
    let texts = deep.settled("creator").await;
    all(&texts, &[(line, 1), ("Question one.", 0)]);
    route.shutdown().await;
    leaf.abort();
}

/// A session that never answers holds a pass up once, not once per message.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_silent_session_holds_up_a_pass_only_once() {
    let h = chat().await;
    let deep = deep(&h).await;
    let app = App {
        token: sign_in(&h, &deep, "fixture-app", "Fixture App").await,
        thread: deep.conversation.to_string(),
        h: &h,
    };
    let route = h.start().await;
    wait_authority(&route).await;
    for request in ["one", "two", "three", "four"] {
        app.write(request, "Private question.").await;
    }
    deep.settled("before-the-session").await;
    let (_silent, _) = h.connect().await;
    // Four reads would take longer than this waits.
    wait_send_text(&h, "From Fixture App: new message").await;
    let texts = deep.settled("after-one-wait").await;
    all(
        &texts,
        &[("From Fixture App: new message", 4), ("Private", 0)],
    );
    route.shutdown().await;
}

/// Someone who runs another chat has the owner role there. He is still a guest
/// in the owner's group.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owner_of_another_chat_is_no_proof() {
    let h = chat().await;
    let deep = deep(&h).await;
    let app = App {
        token: sign_in(&h, &deep, "fixture-app", "Fixture App").await,
        thread: deep.conversation.to_string(),
        h: &h,
    };
    let route = h.start().await;
    wait_authority(&route).await;
    // Taking the account wants an egress binding for each chat; these have none.
    let mut db = h.db().await;
    for (chat, owners) in [
        ("own-1", &MEMBERS[..]),
        ("own-2", &MEMBERS[..]),
        ("other", &["guest@c.us", "sender@c.us"][..]),
    ] {
        sqlx::query(
            "INSERT INTO whatsapp_ingress_bindings(binding_id,account_id,chat_id,chat_kind,owner_id,
                conversation_id,state,pending_limit)
             SELECT ?1,account_id,?1||'@g.us',chat_kind,owner_id,conversation_id,'enabled',8
             FROM whatsapp_ingress_bindings WHERE binding_id=?2",
        )
        .bind(chat)
        .bind(BINDING)
        .execute(&mut db)
        .await
        .unwrap();
        for owner in owners {
            sqlx::query(
                "INSERT INTO whatsapp_ingress_aliases(binding_id,sender_id,participant_id,role,label,active)
                 VALUES(?,?,'owner','owner','Owner',1)",
            )
            .bind(chat)
            .bind(owner)
            .execute(&mut db)
            .await
            .unwrap();
        }
    }
    let members = Arc::new(Mutex::new(vec!["owner@c.us", "sender@c.us", "guest@c.us"]));
    let leaf = serve(&h, &members).await;
    app.write("one", "Private question.").await;
    let line = "From Fixture App: new message, text in the app";
    wait_send_text(&h, line).await;
    *members.lock().unwrap() = MEMBERS.to_vec();
    app.write("two", "Question to the owner's own group.").await;
    wait_send_text(&h, "Question to the owner's own group.").await;
    let texts = deep.settled("guest").await;
    all(&texts, &[(line, 1), ("Private question.", 0)]);
    route.shutdown().await;
    leaf.abort();
}
