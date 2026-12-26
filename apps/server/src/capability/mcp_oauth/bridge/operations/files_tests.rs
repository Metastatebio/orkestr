use super::super::send_file::tests::{chat, Chat};
use super::*;
use axum::http::Request;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use orkestr_v2_store_sqlite::mcp_oauth::{FilePermission, Grant};

const LIST: &str = "list_thread_files";
const GET: &str = "get_thread_file";

async fn sent(chat: &Chat, name: &str, bytes: &[u8]) {
    let input = json!({"content_base64":STANDARD.encode(bytes),"file_name":name});
    let (sent, error) = chat.call(input).await;
    assert!(!error, "{sent}");
}

async fn listed(chat: &Chat) -> Vec<Value> {
    let (answer, error) = chat.tool(LIST, json!({})).await;
    assert!(!error, "{answer}");
    let files = answer["files"].as_array().unwrap().clone();
    assert_eq!(answer["total"], files.len());
    files
}

async fn id_of(chat: &Chat, name: &str) -> Value {
    let files = listed(chat).await;
    let file = files.iter().find(|file| file["name"] == name).unwrap();
    file["id"].clone()
}

fn save(link: &str) -> Request<Body> {
    let (page, secret) = link.split_once('#').unwrap();
    assert_eq!(page, format!("http://localhost{DOWNLOADS}"));
    Request::get(DOWNLOAD)
        .header("host", "localhost")
        .header("authorization", format!("Bearer {secret}"))
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn text_comes_back_in_pages() {
    let chat = chat().await;
    assert!(listed(&chat).await.is_empty());
    let text = "aü\n".repeat(9_000);
    sent(&chat, "notes.txt", text.as_bytes()).await;
    let files = listed(&chat).await;
    assert_eq!(files[0]["name"], "notes.txt");
    assert_eq!(files[0]["from"], "chat");
    assert_eq!(files[0]["inline"], true);
    assert_eq!(files[0]["sha256"].as_str().unwrap().len(), 64);
    assert!(files[0].get("path").is_none());
    let (mut whole, mut offset) = (String::new(), json!(0));
    for _ in 0..2 {
        let input = json!({"file_id":files[0]["id"],"offset":offset,"confirm_pii":true});
        let (part, error) = chat.tool(GET, input).await;
        assert!(!error, "{part}");
        assert_eq!(part["delivery"], "read");
        assert_eq!(part["total_chars"], 27_000);
        whole += part["text"].as_str().unwrap();
        offset = part["next_offset"].clone();
    }
    assert!(offset.is_null());
    assert_eq!(whole, text);
}

#[tokio::test]
async fn other_files_come_through_a_link_that_works_once() {
    let mut chat = chat().await;
    let bytes: Vec<u8> = (0..60_000u32).map(|n| (n % 251) as u8).collect();
    sent(&chat, "Q3 plän.zip", &bytes).await;
    // Text by its name, not by its bytes.
    sent(&chat, "odd.txt", &[0xff, 0, 1]).await;
    let odd = id_of(&chat, "odd.txt").await;
    let (answer, _) = chat.tool(GET, json!({"file_id":odd})).await;
    assert_eq!(answer["delivery"], "link");
    let id = id_of(&chat, "Q3 plän.zip").await;
    let (answer, error) = chat.tool(GET, json!({"file_id":id})).await;
    assert!(!error, "{answer}");
    let link = answer["url"].as_str().unwrap().to_owned();

    let page = Request::get(DOWNLOADS).header("host", "localhost");
    let (status, page) = chat.send(page.body(Body::empty()).unwrap()).await;
    assert_eq!(status, 200);
    assert!(page.contains("Save file") && !page.contains("{nonce}"));

    let app = crate::router(chat.state.clone());
    let fetch = async || {
        use tower::ServiceExt as _;
        app.clone().oneshot(save(&link)).await.unwrap()
    };
    // One that breaks off leaves the link.
    drop(fetch().await);
    let whole = fetch().await;
    assert_eq!(whole.status(), 200);
    let name = whole.headers()[header::CONTENT_DISPOSITION].to_str();
    assert!(name.unwrap().ends_with("UTF-8''Q3%20pl%C3%A4n.zip"));
    let body = axum::body::to_bytes(whole.into_body(), 1 << 20).await;
    assert_eq!(body.unwrap(), bytes);
    assert_eq!(fetch().await.status(), 410);

    // A new one ends with the chat's or the assistant's rights.
    let (answer, _) = chat.tool(GET, json!({"file_id":id})).await;
    let link = answer["url"].as_str().unwrap().to_owned();
    let without = Grant {
        files: FilePermission::None,
        ..chat.grant.clone()
    };
    let store = chat.state.store.clone();
    store.mcp_upsert_grant(&without).await.unwrap();
    let (status, refused) = chat.send(save(&link)).await;
    assert_eq!(status, 409);
    assert!(refused.contains("bridge_files_not_granted"));
    store.mcp_upsert_grant(&chat.grant).await.unwrap();
    let restrict = "INSERT INTO restricted_threads(conversation_id,owner_id,enabled,revision,policy_json,session_id,updated_at_ms) SELECT conversation_id,owner_id,1,1,'{}','synthetic',1 FROM attachment_manifests LIMIT 1";
    sqlx::query(restrict).execute(&mut chat.db).await.unwrap();
    for (tool, input) in [(LIST, json!({})), (GET, json!({"file_id":id}))] {
        let (refused, error) = chat.tool(tool, input).await;
        assert!(error);
        assert_eq!(refused["error"], "bridge_thread_not_found");
    }
    let (status, refused) = chat.send(save(&link)).await;
    assert_eq!(status, 409);
    assert!(refused.contains("bridge_thread_not_found"));
}

#[tokio::test]
async fn an_upload_link_fetches_nothing_and_an_unknown_file_is_refused() {
    let chat = chat().await;
    sent(&chat, "a.txt", b"synthetic").await;
    let (answer, _) = chat.call(json!({})).await;
    let link = answer["uploadUrl"].as_str().unwrap();
    let as_download = link.replace("/mcp/files/", DOWNLOADS);
    assert_eq!(chat.send(save(&as_download)).await.0, 410);
    let (refused, error) = chat.tool(GET, json!({"file_id":"unknown"})).await;
    assert!(error);
    assert_eq!(refused["error"], "file_not_found");
}
