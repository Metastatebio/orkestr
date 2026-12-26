//! Archiving a chat through the app's route on a running Core, and a Core
//! start with an archived chat.
use super::*;
use crate::conversation::sidebar_http::{archive, archive_state};
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use orkestr_v2_contracts::{ConversationArchive, ConversationId};

struct App {
    state: crate::AppState,
    headers: HeaderMap,
    chat: String,
}

impl App {
    async fn new(h: &Harness, leaf: LeafHandle, chat: &ConversationId) -> Self {
        let mut state = crate::AppState::new(
            h.store.clone(),
            "synthetic-bootstrap-token-at-least-32-bytes".into(),
            "http://localhost".into(),
        )
        .unwrap();
        state.whatsapp_leaf = Some(leaf);
        let (owner, _) = h
            .store
            .credentials("synthetic-owner")
            .await
            .unwrap()
            .unwrap();
        let cookie = "a".repeat(64);
        h.store
            .save_session(&format!("browser:{cookie}"), &owner)
            .await
            .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("host", "localhost".parse().unwrap());
        headers.insert(
            "cookie",
            format!("orkestr_v2_session={cookie}").parse().unwrap(),
        );
        Self {
            state,
            headers,
            chat: chat.to_string(),
        }
    }

    async fn archive(&self) -> Result<ConversationArchive, crate::Error> {
        archive(
            State(self.state.clone()),
            self.headers.clone(),
            Path(self.chat.clone()),
        )
        .await
        .map(|value| value.0)
    }

    async fn state(&self) -> ConversationArchive {
        archive_state(
            State(self.state.clone()),
            self.headers.clone(),
            Path(self.chat.clone()),
        )
        .await
        .unwrap_or_else(|error| panic!("{}", error.1))
        .0
    }
}

#[tokio::test]
async fn an_archived_chat_loses_its_route_and_a_start_keeps_the_others() {
    let h = Harness::new().await;
    let leaf = LeafHandle::default();
    let route = h.start_with(leaf.clone()).await;
    let authority = wait_authority(&route).await;
    let chat = route.egress().unwrap().shared().bindings()[BINDING].clone();
    let app = App::new(&h, leaf, &chat).await;
    let before = app.state().await;
    assert_eq!((before.archived, before.whatsapp_link), (false, Some(true)));
    h.grant(&route, &authority).await;
    h.queue_planned(&authority, 1, "before the archive").await;

    let after = app.archive().await.unwrap_or_else(|e| panic!("{}", e.1));
    assert_eq!((after.archived, after.whatsapp_link), (true, Some(false)));
    assert!(authority.producer(BINDING).is_none());
    assert!(route.egress().unwrap().shared().bindings().is_empty());
    assert_eq!(h.sends().await.get("refused").copied(), Some(1));
    route.shutdown().await;

    let route = h.start().await;
    let authority = wait_authority(&route).await;
    assert!(authority.producer(BINDING).is_none());
    let (wire, _) = h.connect().await;
    drop(wire);
    route.shutdown().await;
}

/// An archived chat of the manifest that never got a link: the others start,
/// also on a restart and with the reversal's handback.
#[tokio::test]
async fn a_start_skips_an_archived_chat_without_a_link() {
    let h = Harness::new().await;
    let (owner, _) = h
        .store
        .credentials("synthetic-owner")
        .await
        .unwrap()
        .unwrap();
    let archived = uuid::Uuid::new_v4().to_string();
    let mut db = h.db().await;
    sqlx::query("INSERT INTO conversations(id,owner_id,standalone) VALUES(?,?,1)")
        .bind(&archived)
        .bind(owner.to_string())
        .execute(&mut db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO whatsapp_chat_provisions(owner_id,request_key,conversation_id,name,
             v1_thread_id,remote_thread_id,stage,archived,created_at_ms,updated_at_ms)
         VALUES(?,?,?,'Fixture','fixture-archived',?,6,1,1,1)",
    )
    .bind(owner.to_string())
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(&archived)
    .bind(uuid::Uuid::new_v4().to_string())
    .execute(&mut db)
    .await
    .unwrap();
    let edit = |file: &str, change: &dyn Fn(&mut serde_json::Value)| {
        let path = h.pki.path(file);
        let mut value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        change(&mut value);
        std::fs::write(&path, value.to_string()).unwrap();
    };
    edit("manifest.json", &|manifest| {
        let mut binding = manifest["bindings"][0].clone();
        binding["binding_id"] = "archived-binding".into();
        binding["chat_id"] = "fixture-archived@g.us".into();
        binding["conversation_id"] = archived.as_str().into();
        manifest["bindings"]
            .as_array_mut()
            .unwrap()
            .insert(0, binding);
    });
    edit("route.json", &|route| {
        route["handover"]["bindings"]["archived-binding"] =
            json!({"legacy_thread": "fixture-archived", "legacy_outbox": 0});
    });
    for _ in 0..2 {
        let route = h.start().await;
        let authority = wait_authority(&route).await;
        assert!(authority.producer(BINDING).is_some());
        let bound = route.egress().unwrap().shared().bindings();
        assert_eq!(bound.keys().collect::<Vec<_>>(), [BINDING]);
        let (wire, _) = h.connect().await;
        drop(wire);
        route.shutdown().await;
    }
}

/// Only the owner's own sign-in archives; a machine token and a service
/// session may only read.
#[tokio::test]
async fn only_the_owners_own_sign_in_archives() {
    let h = Harness::new().await;
    let (owner, _) = h
        .store
        .credentials("synthetic-owner")
        .await
        .unwrap()
        .unwrap();
    let chat: String = sqlx::query_scalar("SELECT id FROM conversations WHERE owner_id=?")
        .bind(owner.to_string())
        .fetch_one(&mut h.db().await)
        .await
        .unwrap();
    let chat = ConversationId(chat.parse().unwrap());
    let mut app = App::new(&h, LeafHandle::default(), &chat).await;
    let own = app.headers.clone();
    let (service, session) = ("6".repeat(64), "7".repeat(64));
    h.store
        .create_service_credential(
            &format!("browser:{}", "a".repeat(64)),
            "synthetic-hash",
            "adapter",
            &service,
        )
        .await
        .unwrap()
        .unwrap();
    h.store
        .exchange_service_session(&service, &format!("browser:{session}"))
        .await
        .unwrap()
        .unwrap();

    for (name, value) in [
        ("authorization", format!("Bearer {}", h.token)),
        ("cookie", format!("orkestr_v2_session={session}")),
    ] {
        app.headers = own.clone();
        app.headers.remove("cookie");
        app.headers.insert(name, value.parse().unwrap());
        // The credential itself is good: it reads the chat's state.
        assert!(!app.state().await.archived, "{name}");
        let refused = app.archive().await.expect_err(name);
        assert_eq!(refused.0, axum::http::StatusCode::UNAUTHORIZED, "{name}");
    }

    app.headers = own;
    assert!(!app.state().await.archived);
    assert!(
        app.archive()
            .await
            .unwrap_or_else(|e| panic!("{}", e.1))
            .archived
    );
}
