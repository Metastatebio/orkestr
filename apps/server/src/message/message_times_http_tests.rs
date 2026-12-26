use super::*;
use crate::conversation_resources_http::tests::{case, send};
use orkestr_v2_application::IntakeStore;

#[tokio::test]
async fn times_page_lists_inputs_with_durable_times() {
    let case = case().await;
    let auth = case.auth();
    let owner = case
        .state
        .store
        .credentials("synthetic-owner")
        .await
        .unwrap()
        .unwrap()
        .0;
    case.state
        .store
        .admit(
            &owner,
            &case.conversation,
            &MessageInput {
                client_message_id: "synthetic-time".into(),
                text: "Synthetic".into(),
            },
        )
        .await
        .unwrap();
    let (status, value) = send(
        &case.state,
        "GET",
        &case.path("/message-times?after=0&limit=50"),
        &[&auth],
        "",
    )
    .await;
    assert_eq!(status, 200, "{value}");
    let page: MessageTimesPage = serde_json::from_value(value).unwrap();
    assert!(page.is_valid());
    assert_eq!(page.times.len(), 1);
    assert_eq!(page.times[0].kind, MessageTimeKind::Input);
    assert!(page.times[0].receipts.is_empty());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    assert!((now - page.times[0].at_ms).abs() < 60_000);
    let (status, _) = send(
        &case.state,
        "GET",
        &case.path("/message-times?after=-1"),
        &[&auth],
        "",
    )
    .await;
    assert_eq!(status, 400);
    let (status, _) = send(&case.state, "GET", &case.path("/message-times"), &[], "").await;
    assert_eq!(status, 401);
    case.finish().await;
}
