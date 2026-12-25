use crate::conversation_resources_http::tests::{case, send};
use serde_json::{json, Value};

#[tokio::test]
async fn an_owner_reads_his_chats_without_host_results() {
    let case = case().await;
    let auth = case.auth();
    let chat = case.conversation.to_string();
    let get = async |path: &str| send(&case.state, "GET", path, &[&auth], "").await;
    let note = "[Note from thread Fixture (11111111), not typed by Can]\n> hello";
    let with_rules = format!("[Chat rules v1: read them]\n\n{note}");
    for (index, (author, text)) in [
        ("owner", "Question"),
        (
            "v1_agent",
            "Host tool result for operation 1: [Note from thread x]",
        ),
        ("v1_agent", note),
        ("v1_agent", &with_rules),
    ]
    .into_iter()
    .enumerate()
    {
        let mut body = json!({"client_message_id": format!("m-{index}"), "text": text});
        if author != "owner" {
            body["author"] = author.into();
        }
        let path = case.path("/messages");
        let (status, answer) = send(&case.state, "POST", &path, &[&auth], &body.to_string()).await;
        assert_eq!(status, 202, "{answer}");
    }

    let (status, listed) = get("/api/v2/chats").await;
    assert_eq!(status, 200, "{listed}");
    let chats = listed["chats"].as_array().unwrap();
    assert_eq!(chats.len(), 1);
    assert_eq!(chats[0]["conversationId"], chat);
    assert_eq!(chats[0]["id"], chat);
    assert_eq!(chats[0]["name"], "Assistant");

    let path = format!("/api/v2/chats/{chat}/messages");
    let texts = |page: &Value| -> Vec<String> {
        let messages = page["messages"].as_array().unwrap();
        messages
            .iter()
            .map(|m| m["text"].as_str().unwrap().to_owned())
            .collect()
    };
    let (status, page) = get(&path).await;
    assert_eq!(status, 200, "{page}");
    assert_eq!(texts(&page), ["Question", note, &with_rules]);
    let first = page["messages"][0]["id"].as_str().unwrap();
    let (_, page) = get(&format!("{path}?after={first}&limit=1")).await;
    assert_eq!(texts(&page), [note]);
    assert_eq!(page["hasMore"], true);

    for (path, status) in [
        (format!("{path}?limit=101"), 400),
        (format!("{path}?after=unknown"), 409),
        (
            format!("/api/v2/chats/{}/messages", uuid::Uuid::new_v4()),
            404,
        ),
    ] {
        assert_eq!(get(&path).await.0, status, "{path}");
    }
    for path in ["/api/v2/chats", &path] {
        let (status, _) = send(&case.state, "GET", path, &[], "").await;
        assert_eq!(status, 401);
    }
    let hide = json!({"key": format!("v2:{chat}"), "hidden": true}).to_string();
    let (status, answer) = send(
        &case.state,
        "PUT",
        "/api/v2/sidebar/visibility",
        &[&auth],
        &hide,
    )
    .await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(get("/api/v2/chats").await.1["chats"], json!([]));
    assert_eq!(get(&path).await.0, 404, "hidden");
    case.finish().await;
}
