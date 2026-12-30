use super::*;

#[tokio::test]
async fn the_enrollment_policy_is_browser_only_and_keeps_the_chat_enrolled() {
    let case = fixture::running().await;
    enroll(&case).await;
    let path = format!(
        "/api/v2/task-center/enrollment-policy?conversation={}",
        case.conversation
    );
    let auth = case.auth();
    let (status, _) = send(&case.state, "GET", &path, &[&auth], "").await;
    assert_eq!(status, 401);
    let headers = browser(&case);
    let headers: Vec<&str> = headers.iter().map(String::as_str).collect();
    let body = json!({
        "conversation": case.conversation,
        "enrolled": false,
        "footer_mode": "off",
    })
    .to_string();
    let (status, _) = send(&case.state, "PUT", &path, &headers[..1], &body).await;
    assert_eq!(status, 403, "CSRF must be checked");
    let (status, result) = send(&case.state, "PUT", &path, &headers, &body).await;
    assert_eq!(status, 200, "{result}");
    assert_eq!(result["opted_out"], true);
    assert_eq!(result["enrolled"], false);
    assert_eq!(result["footer_mode"], "off");
    let body = json!({"conversation": case.conversation, "enrolled": true}).to_string();
    let (status, result) = send(&case.state, "PUT", &path, &headers, &body).await;
    assert_eq!(status, 200, "{result}");
    let (status, policy) = send(&case.state, "GET", &path, &headers, "").await;
    assert_eq!((status, &policy["enrolled"]), (200, &json!(true)));
    assert_eq!(policy["opted_out"], false);
    case.finish().await;
}
