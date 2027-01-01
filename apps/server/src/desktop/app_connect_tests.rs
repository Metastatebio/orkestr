use super::*;
use crate::browser_devices::tests::{case, cookie, login as sign_in, origin, send, Case, Reply};

const VERIFIER: &str = "synthetic-verifier-of-the-app-0123456789-abcdef";
const STATE: &str = "synthetic-state-0001";

fn ask() -> String {
    format!("challenge={}&state={STATE}", pkce_s256(VERIFIER))
}
async fn approve_as(case: &Case, session: &str, csrf: &str) -> Reply {
    let body = format!("{}&csrf_token={csrf}", ask());
    send(
        &case.state,
        "POST",
        START,
        &[origin(), cookie(session)],
        &body,
    )
    .await
}
fn header_of(reply: &Reply, name: &str) -> String {
    let mut lines = reply.head.lines().filter_map(|line| line.split_once(':'));
    lines
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.trim().to_owned())
        .unwrap_or_default()
}
fn code_in(reply: &Reply) -> String {
    assert_eq!(reply.status, 303, "{}", reply.body);
    let back = header_of(reply, "location");
    let rest = back.strip_prefix("com.orkestr.hush:/connected?code=");
    let (code, state) = rest.unwrap().split_once("&state=").unwrap();
    assert_eq!(state, STATE);
    code.to_owned()
}
async fn redeem(case: &Case, code: &str, verifier: &str) -> Reply {
    let body = serde_json::json!({"code": code, "verifier": verifier}).to_string();
    send(&case.state, "POST", EXCHANGE, &[], &body).await
}
fn token_in(reply: &Reply) -> String {
    let set = reply.cookie().unwrap();
    set.split([';', '=']).nth(1).unwrap().to_owned()
}
/// The session of a connected iPhone and its CSRF token.
async fn connected(case: &Case) -> (String, String) {
    let (browser, csrf, _) = sign_in(case, None).await;
    let code = code_in(&approve_as(case, &browser, &csrf).await);
    let reply = redeem(case, &code, VERIFIER).await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    let csrf = reply.json()["csrf_token"].as_str().unwrap().to_owned();
    (token_in(&reply), csrf)
}
async fn passes(case: &Case, session: &str, method: &str, uri: &str) -> Reply {
    let headers = [
        cookie(session),
        format!("X-Forwarded-Method: {method}"),
        format!("X-Forwarded-Uri: {uri}"),
    ];
    send(&case.state, "GET", GATE, &headers, "").await
}

#[tokio::test]
async fn a_tap_on_the_page_connects_the_app_once() {
    let case = case().await;
    let first = send(&case.state, "GET", &format!("{START}?{}", ask()), &[], "").await;
    assert_eq!(first.status, 200);
    let next = header_of(&first, "refresh");
    let next = next.strip_prefix("0; url=").unwrap();
    assert!(next.starts_with(CONFIRM));

    let (browser, csrf, _) = sign_in(&case, None).await;
    let page = send(&case.state, "GET", next, &[cookie(&browser)], "").await;
    assert_eq!(page.status, 200);
    assert!(page.body.contains("<strong>synthetic-owner</strong>"));
    assert!(page.body.contains("Connect this iPhone</button>"));
    assert!(page.body.contains(&csrf));
    assert_eq!(header_of(&page, "cache-control"), "no-store");
    assert_eq!(header_of(&page, "x-frame-options"), "DENY");

    let code = code_in(&approve_as(&case, &browser, &csrf).await);
    let reply = redeem(&case, &code, VERIFIER).await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    let set = reply.cookie().unwrap();
    assert!(set.contains("Max-Age=7776000"), "{set}");
    assert!(reply.json()["csrf_token"].is_string());
    assert_eq!(redeem(&case, &code, VERIFIER).await.status, 401, "once");

    // A device the owner sees and can end.
    let devices = "/api/v2/browser/devices";
    let list = send(&case.state, "GET", devices, &[cookie(&browser)], "").await;
    let list = list.json()["devices"].as_array().unwrap().clone();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["label"], AppDevice::Phone.label());
    let app = token_in(&reply);
    let uri = "/api/v2/sidebar";
    assert_eq!(passes(&case, &app, "GET", uri).await.status, 204);
    let one = format!("{devices}/{}", list[0]["id"].as_str().unwrap());
    let headers = [
        origin(),
        cookie(&browser),
        format!("x-orkestr-csrf: {csrf}"),
    ];
    let ended = send(&case.state, "DELETE", &one, &headers, "").await;
    assert_eq!(ended.status, 204);
    let gone = passes(&case, &app, "GET", uri).await;
    assert_eq!(gone.status, 401);
    assert_eq!(gone.json()["code"], "app_session_ended");
    std::fs::remove_dir_all(&case.root).unwrap();
}

#[tokio::test]
async fn nothing_connects_without_the_owners_tap() {
    let case = case().await;
    let (browser, csrf, _) = sign_in(&case, None).await;
    // No session, a wrong form token, another site.
    let body = format!("{}&csrf_token={csrf}", ask());
    let nobody = send(&case.state, "POST", START, &[origin()], &body).await;
    assert_eq!(nobody.status, 401);
    assert_eq!(approve_as(&case, &browser, "wrong").await.status, 403);
    for headers in [
        vec![cookie(&browser)],
        vec![cookie(&browser), "Origin: https://other.example".to_owned()],
        vec![cookie(&browser), "Origin: null".to_owned()],
    ] {
        let reply = send(&case.state, "POST", START, &headers, &body).await;
        assert_eq!(reply.status, 403, "{headers:?}");
    }
    // Opening the page alone makes no code, and a bad request no page.
    for bad in [
        "",
        "challenge=short&state=synthetic-state-0001",
        "state=synthetic-state-0001",
    ] {
        for page in [START, CONFIRM] {
            let reply = send(&case.state, "GET", &format!("{page}?{bad}"), &[], "").await;
            assert_eq!(reply.status, 400);
        }
    }
    assert!(case.state.app_codes.0.lock().unwrap().is_empty());
    std::fs::remove_dir_all(&case.root).unwrap();
}

#[tokio::test]
async fn every_wrong_code_gets_the_same_answer() {
    let case = case().await;
    let (browser, csrf, _) = sign_in(&case, None).await;
    let mut answers = Vec::new();
    answers.push(redeem(&case, "oac_unknown", VERIFIER).await);
    // A wrong verifier uses the code up.
    let code = code_in(&approve_as(&case, &browser, &csrf).await);
    answers.push(redeem(&case, &code, &VERIFIER.replace('0', "1")).await);
    answers.push(redeem(&case, &code, VERIFIER).await);
    // Too old.
    let code = code_in(&approve_as(&case, &browser, &csrf).await);
    for pending in case.state.app_codes.0.lock().unwrap().values_mut() {
        pending.made -= LIFE;
    }
    answers.push(redeem(&case, &code, VERIFIER).await);
    // With another sign-in beside it.
    let code = code_in(&approve_as(&case, &browser, &csrf).await);
    let body = serde_json::json!({"code": code, "verifier": VERIFIER}).to_string();
    answers.push(send(&case.state, "POST", EXCHANGE, &[cookie(&browser)], &body).await);
    // Not even the right fields.
    answers.push(send(&case.state, "POST", EXCHANGE, &[], "{}").await);
    // The session that approved it ended first.
    let code = code_in(&approve_as(&case, &browser, &csrf).await);
    let headers = [
        origin(),
        cookie(&browser),
        format!("x-orkestr-csrf: {csrf}"),
    ];
    let out = send(
        &case.state,
        "DELETE",
        "/api/v2/browser/session",
        &headers,
        "",
    )
    .await;
    assert_eq!(out.status, 204);
    answers.push(redeem(&case, &code, VERIFIER).await);
    // All but the number of the request.
    let said = |answer: &Reply| {
        let mut said = answer.json();
        said.as_object_mut().unwrap().remove("request_id");
        said
    };
    for answer in &answers {
        assert_eq!(answer.status, 401);
        assert_eq!(said(answer), said(&answers[0]));
        assert_eq!(answer.cookie(), None);
    }
    std::fs::remove_dir_all(&case.root).unwrap();
}

#[tokio::test]
async fn codes_and_tries_are_limited() {
    let case = case().await;
    let (browser, csrf, _) = sign_in(&case, None).await;
    for _ in 0..WAITING {
        code_in(&approve_as(&case, &browser, &csrf).await);
    }
    assert_eq!(approve_as(&case, &browser, &csrf).await.status, 503);
    case.state.app_codes.0.lock().unwrap().clear();
    let code = code_in(&approve_as(&case, &browser, &csrf).await);
    let mut last = 0;
    for _ in 0..31 {
        last = redeem(&case, "oac_unknown", VERIFIER).await.status;
    }
    assert_eq!(last, 429);
    // The right one still passes, here and at the gate.
    let app = token_in(&redeem(&case, &code, VERIFIER).await);
    for _ in 0..31 {
        last = passes(&case, &"0".repeat(64), "GET", "/").await.status;
    }
    assert_eq!(last, 429);
    let open = passes(&case, &app, "GET", "/api/v2/sidebar").await;
    assert_eq!(open.status, 204);
    std::fs::remove_dir_all(&case.root).unwrap();
}

/// The form for a browser that is not signed in yet.
#[tokio::test]
async fn the_page_signs_the_browser_in_first() {
    let case = case().await;
    let page = send(&case.state, "GET", &format!("{CONFIRM}?{}", ask()), &[], "").await;
    assert_eq!(page.status, 200);
    assert!(page.body.contains("type=\"password\""));
    assert!(!page.body.contains("Connect this iPhone</button>"));
    let fields = |password: &str| format!("{}&username=synthetic-owner&password={password}", ask());
    let wrong = fields("synthetic-wrong-password");
    let wrong = send(&case.state, "POST", LOGIN, &[origin()], &wrong).await;
    assert_eq!(wrong.status, 401);
    assert!(wrong.body.contains("The name or the password is wrong."));
    assert_eq!(wrong.cookie(), None);
    let right = fields("synthetic-password-0000");
    let foreign = send(&case.state, "POST", LOGIN, &[], &right).await;
    assert_eq!(foreign.status, 403, "only from this page");
    let reply = send(&case.state, "POST", LOGIN, &[origin()], &right).await;
    assert_eq!(reply.status, 303);
    assert!(header_of(&reply, "location").starts_with(CONFIRM));
    assert!(reply.cookie().unwrap().contains("Max-Age=43200"));
    // That is a session of the browser, which the app's way does not take.
    let browser = token_in(&reply);
    let refused = passes(&case, &browser, "GET", "/api/v2/sidebar").await;
    assert_eq!(refused.status, 403);
    assert_eq!(refused.json()["code"], "app_session_required");
    // An old cookie does not stand in the way of a new sign-in.
    let old = [origin(), cookie(&"0".repeat(64))];
    let again = send(&case.state, "POST", LOGIN, &old, &right).await;
    assert_eq!(again.status, 303);
    // The app itself no longer signs in with the password.
    let old = serde_json::json!({
        "username": "synthetic-owner", "password": "synthetic-password-0000", "app": true});
    let path = "/api/v2/browser/session";
    let old = send(&case.state, "POST", path, &[origin()], &old.to_string()).await;
    assert_eq!(old.status, 400);
    std::fs::remove_dir_all(&case.root).unwrap();
}

#[tokio::test]
async fn the_iphone_connects_its_watch_and_the_watch_nobody() {
    let case = case().await;
    let (phone, csrf) = connected(&case).await;
    let body = serde_json::json!({"challenge": pkce_s256(VERIFIER)}).to_string();
    let ask_as = |session: &str, csrf: &str| {
        let headers = [origin(), cookie(session), format!("x-orkestr-csrf: {csrf}")];
        let (state, body) = (case.state.clone(), body.clone());
        async move { send(&state, "POST", CODES, &headers, &body).await }
    };
    assert_eq!(ask_as(&phone, "wrong").await.status, 403);
    let reply = ask_as(&phone, &csrf).await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    let code = reply.json()["code"].as_str().unwrap().to_owned();
    let watch = redeem(&case, &code, VERIFIER).await;
    assert_eq!(watch.status, 200);
    let (session, token) = (token_in(&watch), watch.json()["csrf_token"].clone());
    let credential = browser::stored(&session);
    let label = case.state.store.app_device(&credential);
    assert_eq!(
        label.await.unwrap().as_deref(),
        Some(AppDevice::Watch.label())
    );
    let refused = ask_as(&session, token.as_str().unwrap()).await;
    assert_eq!(refused.status, 403);
    let (browser, csrf, _) = sign_in(&case, None).await;
    assert_eq!(ask_as(&browser, &csrf).await.status, 403, "no browser");
    std::fs::remove_dir_all(&case.root).unwrap();
}

#[tokio::test]
async fn the_gate_wants_a_live_session_and_a_route_of_the_app() {
    let case = case().await;
    let (app, _) = connected(&case).await;
    let closed = passes(&case, &app, "POST", "/api/v2/browser/session").await;
    assert_eq!(closed.status, 403);
    assert_eq!(closed.json()["code"], "app_route_closed");
    let open = passes(&case, &app, "GET", "/api/v2/chats/a-1/messages?after=b").await;
    assert_eq!(open.status, 204);
    let bare = send(&case.state, "GET", GATE, &[cookie(&app)], "").await;
    assert_eq!(bare.status, 403, "without the proxy's headers");
    assert_eq!(send(&case.state, "GET", GATE, &[], "").await.status, 403);
    let headers = [
        cookie(&app),
        "X-Forwarded-Method: GET".to_owned(),
        "X-Forwarded-Uri: /api/v2/sidebar".to_owned(),
        "Upgrade: websocket".to_owned(),
    ];
    let upgrade = send(&case.state, "GET", GATE, &headers, "").await;
    assert_eq!(upgrade.status, 403);
    let unknown = "0".repeat(64);
    let unknown = passes(&case, &unknown, "GET", "/api/v2/sidebar").await;
    assert_eq!(unknown.status, 401);
    std::fs::remove_dir_all(&case.root).unwrap();
}

#[test]
fn only_the_routes_of_the_app_are_open() {
    for (method, uri) in [
        ("GET", "/api/v2/browser/session"),
        ("DELETE", "/api/v2/browser/session"),
        ("GET", "/api/v2/sidebar"),
        ("PUT", "/api/v2/sidebar/read"),
        ("GET", "/api/v2/ledger/needs-you"),
        ("POST", "/api/v2/ledger/commands"),
        ("GET", "/api/v2/task-center/today"),
        ("GET", "/api/v2/chats/a-1/messages?limit=50&before=a%20b"),
        ("POST", "/api/v2/conversations"),
        ("POST", "/api/v2/conversations/a-1/messages"),
        ("POST", "/api/v2/conversations/a-1/message-attachments"),
        ("POST", "/api/v2/conversations/a-1/inputs/b-2/start"),
        ("GET", "/api/v2/conversations/a-1/attachments/b-2/c-3"),
        ("GET", "/api/v2/conversations/a-1/encrypted-uploads/b-2"),
        (
            "GET",
            "/api/v2/conversations/a-1/encrypted-uploads/b-2/chunks/0",
        ),
        ("GET", "/api/v2/conversations/a-1/workspace?path=a%2Fb"),
        ("GET", "/api/v2/conversations/a-1/workspace/file?path=a"),
        ("GET", "/api/v2/attachment-keys"),
        ("POST", "/api/v2/attachment-keys"),
        ("POST", "/api/v2/attachment-keys/a-1/verify"),
        ("POST", "/api/v2/attachment-keys/a-1/revoke"),
        ("PUT", "/api/v2/app/push"),
        ("DELETE", "/api/v2/app/push"),
        ("POST", "/api/v2/app/codes"),
    ] {
        assert!(allowed(method, uri), "{method} {uri}");
    }
    for (method, uri) in [
        ("POST", "/api/v2/browser/session"),
        ("POST", "/api/v2/session"),
        ("POST", "/api/v2/browser/password"),
        ("GET", "/api/v2/browser/devices"),
        ("POST", "/api/v2/attachment-keys/policy"),
        ("GET", "/api/v2/app/gate"),
        ("GET", "/api/v2/app/connect"),
        ("POST", "/api/v2/app/connect"),
        ("DELETE", "/api/v2/conversations/a-1"),
        ("GET", "/api/v2/conversations/a-1/attachments/b-2"),
        ("GET", "/api/v2/sidebar/"),
        ("GET", "/api/v2//sidebar"),
        ("GET", "/api/v2/sidebar%2f"),
        ("GET", "/api/v2/chats/../messages"),
        ("GET", "/api/v2/chats/%2e%2e/messages"),
        ("get", "/api/v2/sidebar"),
        ("HEAD", "/api/v2/sidebar"),
        ("GET", "/API/v2/sidebar"),
        ("GET", "https://other.example/api/v2/sidebar"),
        ("GET", ""),
    ] {
        assert!(!allowed(method, uri), "{method} {uri}");
    }
}
