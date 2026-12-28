use super::*;
use axum::body::to_bytes;
use sha2::{Digest, Sha256};

pub(super) async fn fixture() -> (std::path::PathBuf, AppState, HeaderMap) {
    let root = std::env::temp_dir().join(format!("whatsapp-chats-{}", Uuid::new_v4()));
    std::fs::create_dir(&root).unwrap();
    let store = Store::open(&root.join("core.sqlite3")).await.unwrap();
    store
        .setup("synthetic-owner", "synthetic-hash")
        .await
        .unwrap();
    let owner = store
        .credentials("synthetic-owner")
        .await
        .unwrap()
        .unwrap()
        .0;
    let cookie = "a".repeat(64);
    store
        .save_session(&format!("browser:{cookie}"), &owner)
        .await
        .unwrap();
    let state = AppState::new(store, "b".repeat(64), "http://127.0.0.1:19881".into()).unwrap();
    let mut headers = HeaderMap::new();
    headers.insert("host", "127.0.0.1:19881".parse().unwrap());
    headers.insert("origin", "http://127.0.0.1:19881".parse().unwrap());
    headers.insert(
        "cookie",
        format!("orkestr_v2_session={cookie}").parse().unwrap(),
    );
    headers.insert(
        "x-orkestr-csrf",
        format!(
            "{:x}",
            Sha256::digest(format!("orkestr-v2-browser-csrf-v1:{cookie}").as_bytes())
        )
        .parse()
        .unwrap(),
    );
    (root, state, headers)
}

pub(super) fn request(id: u128, name: &str) -> WhatsAppChatRequest {
    WhatsAppChatRequest {
        client_request_id: Uuid::from_u128(id).to_string(),
        name: name.into(),
        provider: ConversationProvider::Codex,
        model: Some("gpt-6.2-sol".into()),
        reasoning_effort: Some("high".into()),
        workspace: Some("/srv/synthetic-workspace".into()),
    }
}

pub(super) async fn post(
    state: &AppState,
    headers: &HeaderMap,
    body: WhatsAppChatRequest,
) -> (StatusCode, WhatsAppChatProvision) {
    let response = create(State(state.clone()), headers.clone(), Ok(Json(body)))
        .await
        .unwrap_or_else(|error| panic!("refused: {}", error.1));
    let status = response.status();
    let value =
        serde_json::from_slice(&to_bytes(response.into_body(), 65536).await.unwrap()).unwrap();
    (status, value)
}

#[tokio::test]
async fn creation_is_browser_only_and_bounded() {
    let (root, state, headers) = fixture().await;
    let mut bearer = HeaderMap::new();
    bearer.insert("host", "127.0.0.1:19881".parse().unwrap());
    bearer.insert(
        "authorization",
        format!("Bearer {}", "c".repeat(64)).parse().unwrap(),
    );
    assert!(create(
        State(state.clone()),
        bearer,
        Ok(Json(request(1, "Synthetic")))
    )
    .await
    .is_err());
    let mut bad = request(1, "Synthetic");
    bad.workspace = Some("relative".into());
    let error = create(State(state.clone()), headers.clone(), Ok(Json(bad)))
        .await
        .err()
        .unwrap();
    assert_eq!(error.1, "invalid_whatsapp_chat");
    // Without the configuration and Core's route nothing is created anywhere.
    let response = directory(State(state.clone()), headers.clone())
        .await
        .unwrap_or_else(|e| panic!("{}", e.1));
    let listing: WhatsAppChatDirectory =
        serde_json::from_slice(&to_bytes(response.into_body(), 65536).await.unwrap()).unwrap();
    assert!(!listing.available);
    let error = create(
        State(state.clone()),
        headers.clone(),
        Ok(Json(request(1, "Synthetic"))),
    )
    .await
    .err()
    .unwrap();
    assert_eq!(error.1, "whatsapp_chats_unconfigured");
    state.store.close().await;
    std::fs::remove_dir_all(root).unwrap();
}
