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
async fn other_files_come_through_a_link() {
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
    // One that breaks off can be repeated, five downloads in all.
    drop(fetch().await);
    for _ in 0..3 {
        assert_eq!(fetch().await.status(), 200);
    }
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

#[tokio::test]
async fn a_whatsapp_file_is_found_once_its_message_is_in() {
    let mut chat = chat().await;
    sent(&chat, "early.txt", b"synthetic").await;
    let id = id_of(&chat, "early.txt").await;
    // Its intake has stored the file, and not yet admitted the message.
    for sql in [
        "PRAGMA foreign_keys=OFF",
        "INSERT INTO whatsapp_ingress_media(binding_id,event_id,attachment_id,content_ref,filename,media_type,media_kind,size_bytes,sha256,reference_id,state) SELECT 'b','e','a','c','early.txt','text/plain','document',9,printf('%064d',0),reference_id,'staged' FROM attachment_objects",
    ] {
        sqlx::query(sql).execute(&mut chat.db).await.unwrap();
    }
    let store = chat.state.store.clone();
    let index = store.file_index_path().unwrap();
    let seen = store.write_file_index(None).await.unwrap();
    assert!(!std::fs::read_to_string(&index)
        .unwrap()
        .contains("early.txt"));
    assert!(listed(&chat).await.is_empty());
    let (refused, _) = chat.tool(GET, json!({"file_id":id})).await;
    assert_eq!(refused["error"], "file_not_found");

    let linked = "UPDATE whatsapp_ingress_media SET state='linked'";
    sqlx::query(linked).execute(&mut chat.db).await.unwrap();
    assert_eq!(id_of(&chat, "early.txt").await, id);
    store.write_file_index(seen).await.unwrap();
    assert!(std::fs::read_to_string(&index)
        .unwrap()
        .contains("early.txt"));
}

#[tokio::test]
async fn a_long_list_comes_in_parts() {
    let mut chat = chat().await;
    sent(&chat, "a.txt", b"synthetic").await;
    // More files on record with the same content share its copy.
    let more = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<204),
         one AS (SELECT m.*,o.reference_id AS reference FROM attachment_manifests m JOIN attachment_objects o ON o.manifest_id=m.id)";
    let id = "printf('00000000-0000-4000-8000-%012d',i)";
    for sql in [
        format!("{more} INSERT INTO attachment_manifests SELECT {id},owner_id,conversation_id,replace(manifest_json,reference,{id}) FROM one,n"),
        "INSERT INTO attachment_objects(reference_id,manifest_id) SELECT id,id FROM attachment_manifests WHERE id LIKE '00000000-%'".into(),
    ] {
        sqlx::query(&sql).execute(&mut chat.db).await.unwrap();
    }
    let (first, _) = chat.tool(LIST, json!({})).await;
    assert_eq!(
        (&first["total"], &first["next_offset"]),
        (&json!(205), &json!(200))
    );
    let (rest, _) = chat.tool(LIST, json!({"offset":200})).await;
    assert!(rest.get("next_offset").is_none());
    let files = [&first, &rest].map(|part| part["files"].as_array().unwrap().clone());
    let ids: std::collections::HashSet<_> = files
        .iter()
        .flatten()
        .map(|f| f["id"].to_string())
        .collect();
    assert_eq!((files[0].len(), files[1].len(), ids.len()), (200, 5, 205));
    let (beyond, _) = chat.tool(LIST, json!({"offset":999})).await;
    assert_eq!(beyond["files"], json!([]));
    let last = json!({"file_id":files[1][4]["id"]});
    assert_eq!(chat.tool(GET, last).await.0["text"], "synthetic");
}
