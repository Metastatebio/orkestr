//! Pushes of new questions against a fake Apple: synthetic addresses and keys.
use super::*;
use crate::{
    conversation_resources_http::tests::{send as call, Case},
    push::apple::fixture::{apple, key_file, Lock},
};
use orkestr_v2_store_sqlite::browser_devices::DevicePolicy;
use sha2::{Digest as _, Sha256};

const PATH: &str = "/api/v2/app/push";
const MINUTE: i64 = 60_000;

fn address(token: char) -> String {
    serde_json::json!({"token": token.to_string().repeat(64)}).to_string()
}

fn headers(cookie: &str) -> [String; 3] {
    let csrf = Sha256::digest(format!("orkestr-v2-browser-csrf-v1:{cookie}").as_bytes());
    [
        format!("Cookie: orkestr_v2_session={cookie}"),
        format!("x-orkestr-csrf: {csrf:x}"),
        "Origin: http://127.0.0.1:19882".into(),
    ]
}

async fn ask(case: &Case, method: &str, cookie: &str, body: &str) -> u16 {
    let headers = headers(cookie);
    let headers: Vec<&str> = headers.iter().map(String::as_str).collect();
    call(&case.state, method, PATH, &headers, body).await.0
}

/// A signed-in app; its cookie.
async fn app(case: &Case, letter: char) -> String {
    device(case, letter, "Orkestr app on iPhone").await
}

async fn device(case: &Case, letter: char, label: &str) -> String {
    let cookie = letter.to_string().repeat(64);
    let store = &case.state.store;
    let owner = store.credentials("synthetic-owner").await.unwrap().unwrap();
    let token = format!("browser:{cookie}");
    store
        .save_verified_device_session(&token, &owner.0, &owner.1, label, DevicePolicy::APP)
        .await
        .unwrap()
        .unwrap();
    cookie
}

/// A question of the fixture's chat.
async fn question(case: &Case, key: &str) {
    let grant = crate::ledger_http::tests::grant_header(case).await;
    let body = serde_json::json!({"command_id": key, "command": {
        "kind": "request.open", "request_key": key, "request_kind": "information",
        "question": format!("Which synthetic value for {key}?"),
        "after_answer": "Finish the report."}});
    let path = case.path("/ledger/commands");
    let (status, opened) = call(&case.state, "POST", &path, &[&grant], &body.to_string()).await;
    assert_eq!(status, 201, "{opened}");
}

#[test]
fn questions_that_arrive_together_are_told_together() {
    // Told up to 100; the newest may still be followed by another.
    assert_eq!(due(&[50, 100], 100, MINUTE), None);
    assert_eq!(due(&[50, 1_000, 9_000], 100, 23_999), None);
    assert_eq!(due(&[50, 1_000, 9_000], 100, 24_000), Some((2, 9_000)));
    // A steady stream does not hold the push back for ever.
    assert_eq!(due(&[1_000, 60_500], 100, 61_000), Some((2, 60_500)));
}

#[tokio::test]
async fn new_questions_make_one_push_without_their_text() {
    let case = crate::timer::running_turn_fixture::running().await;
    crate::ledger_http::tests::enroll(&case).await;
    let push = &case.state.app_push;
    push.home.set(case.root.clone()).unwrap();
    key_file(&case.root);
    question(&case, "before").await;

    let phone = app(&case, 'a').await;
    assert_eq!(ask(&case, "PUT", &phone, "{}").await, 400);
    assert_eq!(ask(&case, "PUT", &phone, r#"{"token":"no"}"#).await, 400);
    assert_eq!(ask(&case, "PUT", &"b".repeat(64), &address('1')).await, 401);
    assert_eq!(
        ask(&case, "PUT", &case.cookie, &address('1')).await,
        409,
        "a browser without a device"
    );
    let browser = device(&case, 'c', "Safari on iPhone").await;
    assert_eq!(ask(&case, "PUT", &browser, &address('1')).await, 409);
    assert_eq!(ask(&case, "PUT", &phone, &address('1')).await, 204);
    use std::os::unix::fs::PermissionsExt as _;
    let file = std::fs::metadata(case.root.join(ADDRESSES)).unwrap();
    assert_eq!(file.permissions().mode() & 0o777, 0o600);

    let key = Apple::load(&case.root).unwrap().unwrap();
    let says = Arc::new(Lock::new((503, "")));
    let (connect, asked) = apple(says.clone());
    let key = (key, connect);
    let store = &case.state.store;
    let mut waits = Waits::new();
    let now = now_ms();
    let go = async |waits: &mut Waits, later: i64| {
        round(push, store, Some(&key), waits, now + later)
            .await
            .unwrap();
        std::mem::take(&mut *asked.lock().unwrap())
    };
    assert!(go(&mut waits, MINUTE).await.is_empty(), "asked before");

    tokio::time::sleep(Duration::from_millis(5)).await;
    question(&case, "one").await;
    question(&case, "two").await;
    // Core asks the chat this one, not the owner.
    question(&case, "hop").await;
    let core = sqlx::sqlite::SqliteConnectOptions::new().filename(case.root.join("core.sqlite3"));
    let core = sqlx::SqlitePool::connect_with(core).await.unwrap();
    let own =
        "UPDATE ledger_requests SET request_key='system-hop:synthetic' WHERE request_key='hop'";
    let changed = sqlx::query(own).execute(&core).await.unwrap();
    assert_eq!(changed.rows_affected(), 1);
    core.close().await;
    assert!(go(&mut waits, 0).await.is_empty(), "more may come");
    assert_eq!(go(&mut waits, MINUTE).await.len(), 1);
    // Apple was busy: again later, not at once.
    assert!(go(&mut waits, MINUTE).await.is_empty());
    *says.lock().unwrap() = (200, "");
    waits.clear();
    let sent = go(&mut waits, MINUTE).await;
    assert_eq!(sent.len(), 1);
    let (head, body) = &sent[0];
    assert_eq!(head.uri.path(), format!("/3/device/{}", "1".repeat(64)));
    assert_eq!(head.headers["apns-collapse-id"], QUESTIONS);
    assert_eq!(body["id"], QUESTIONS);
    assert_eq!(body["aps"]["alert"]["body"], "2 questions wait for you.");
    assert!(!body.to_string().contains("synthetic"));
    // Told once, also after the app registers again.
    assert_eq!(ask(&case, "PUT", &phone, &address('2')).await, 204);
    assert!(go(&mut waits, 2 * MINUTE).await.is_empty());

    tokio::time::sleep(Duration::from_millis(5)).await;
    question(&case, "three").await;
    assert_eq!(ask(&case, "DELETE", &phone, "").await, 204);
    assert!(go(&mut waits, MINUTE).await.is_empty(), "switched off");
}

#[tokio::test]
async fn a_signed_out_or_gone_device_is_forgotten() {
    let case = crate::timer::running_turn_fixture::running().await;
    crate::ledger_http::tests::enroll(&case).await;
    let push = &case.state.app_push;
    push.home.set(case.root.clone()).unwrap();
    key_file(&case.root);
    let (one, two) = (app(&case, 'a').await, app(&case, 'b').await);
    assert_eq!(ask(&case, "PUT", &one, &address('1')).await, 204);
    assert_eq!(ask(&case, "PUT", &two, &address('1')).await, 204);
    assert_eq!(push.load().unwrap().len(), 1, "one installed app");
    assert_eq!(ask(&case, "PUT", &one, &address('2')).await, 204);

    tokio::time::sleep(Duration::from_millis(5)).await;
    question(&case, "one").await;
    let store = &case.state.store;
    store
        .revoke_session(&format!("browser:{one}"))
        .await
        .unwrap();
    let key = Apple::load(&case.root).unwrap().unwrap();
    let (connect, asked) = apple(Arc::new(Lock::new((410, ""))));
    let later = now_ms() + MINUTE;
    // Also without a key of Apple.
    assert_eq!(push.load().unwrap().len(), 2);
    round(push, store, None, &mut Waits::new(), later)
        .await
        .unwrap();
    assert_eq!(push.load().unwrap().len(), 1);
    round(push, store, Some(&(key, connect)), &mut Waits::new(), later)
        .await
        .unwrap();
    assert_eq!(
        asked.lock().unwrap().len(),
        1,
        "only the other app is asked"
    );
    assert!(push.load().unwrap().is_empty());
}
