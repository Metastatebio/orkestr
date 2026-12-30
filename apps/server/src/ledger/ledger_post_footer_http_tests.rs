//! The open-questions footer a post can ask for.
use super::*;

#[tokio::test]
async fn post_footer_with_open_questions_is_explicit_adapter_delivery_metadata() {
    let case = fixture::running().await;
    enroll(&case).await;
    let grant = grant_header(&case).await;
    for index in 1..=5 {
        let question = format!("Which place for project {index}?");
        let mut input = json!({"command_id":format!("open-{index}"), "command":{
            "kind":"request.open", "request_kind":"information",
            "request_key":format!("project-{index}"), "question":question,
            "after_answer":"Continue with the answer.",
        }});
        if index == 2 {
            input["command"]["request_kind"] = json!("choice");
            input["command"]["options"] =
                json!([{"key":"a","label":"Short"},{"key":"b","label":"Detailed"}]);
        }
        let (status, receipt) = send(
            &case.state,
            "POST",
            &case.path("/ledger/commands"),
            &[&grant],
            &input.to_string(),
        )
        .await;
        assert_eq!(status, 201, "{receipt}");
    }
    let path = case.path("/posts");
    let with_footer = json!({"request_key":"with","author":"coordinator","text":"I already asked about R-1.",
                             "include_needs_you_footer":true});
    for (body, status) in [
        (with_footer.clone(), 201),
        (
            json!({"request_key":"without","author":"coordinator","text":"No flag"}),
            201,
        ),
        (
            json!({"request_key":"alert","author":"operator","text":"Alert"}),
            201,
        ),
        (
            json!({"request_key":"bad","author":"operator","text":"Alert","include_needs_you_footer":true}),
            400,
        ),
        (
            json!({"request_key":"with","author":"coordinator","text":"I already asked about R-1."}),
            409,
        ),
    ] {
        let (actual, value) = owner_post(&case, &path, &body.to_string()).await;
        assert_eq!(actual, status, "{value}");
    }
    let (_, history) = send(&case.state, "GET", &path, &[&case.auth()], "").await;
    assert!(history["posts"]
        .as_array()
        .unwrap()
        .iter()
        .all(|post| post.get("needs_you_footer").is_none()));

    let adapter_token = "2".repeat(64);
    case.state
        .store
        .create_service_credential(
            &format!("browser:{}", case.cookie),
            "synthetic-hash",
            "synthetic adapter",
            &adapter_token,
        )
        .await
        .unwrap()
        .unwrap();
    let adapter_cookie = "3".repeat(64);
    assert!(case
        .state
        .store
        .exchange_service_session(&adapter_token, &format!("browser:{adapter_cookie}"))
        .await
        .unwrap()
        .is_some());
    let (status, pending) = send(
        &case.state,
        "GET",
        &case.path("/posts?pending=true"),
        &[&format!("Cookie: orkestr_v2_session={adapter_cookie}")],
        "",
    )
    .await;
    assert_eq!(status, 200, "{pending}");
    let posts = pending["posts"].as_array().unwrap();
    assert_eq!(posts.len(), 3);
    let opted_in = posts
        .iter()
        .find(|post| post["request_key"] == "with")
        .unwrap();
    let footer = &opted_in["needs_you_footer"];
    assert_eq!(
        footer["items"],
        json!([{"number":2,"revision":1},{"number":3,"revision":1},{"number":4,"revision":1}])
    );
    let text = footer["text"].as_str().unwrap();
    assert!(text.contains("Reply R-2 a (Short) / R-2 b (Detailed)"));
    assert!(text.contains("All open:"));
    assert!(posts
        .iter()
        .filter(|post| post["request_key"] != "with")
        .all(|post| post.get("needs_you_footer").is_none()));
    case.finish().await;
}
