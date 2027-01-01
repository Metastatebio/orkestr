use super::*;
use axum::{
    body::{to_bytes, Body},
    http::Request,
};
use std::os::unix::fs::MetadataExt;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
    sync::Mutex,
};
use tower::ServiceExt;

const OWNER: &str = "example.test";
const ORIGIN: &str = "http://example.test";
const BRIDGE: &str = "fixture";
const ATTEMPT: &str = "1234567890abcdef1234567890abcdef";
const QR: &str = "<svg xmlns=\"http://www.w3.org/2000/svg\"/>";
const MACHINE: &str = "synthetic-machine-session";

struct Fixture {
    router: Router,
    cookie: String,
    csrf: String,
    directory: PathBuf,
    listener: tokio::task::JoinHandle<()>,
    calls: Arc<Mutex<Vec<Value>>>,
}

impl Fixture {
    async fn new() -> Self {
        Self::with_origin(ORIGIN).await
    }

    async fn with_origin(origin: &str) -> Self {
        let directory = std::env::temp_dir().join(format!("device-link-{}", Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let store = Store::open(&directory.join("test.sqlite")).await.unwrap();
        use argon2::{password_hash::SaltString, Argon2, PasswordHasher};
        let password = "fixture-owner-password";
        let hash = Argon2::default()
            .hash_password(
                password.as_bytes(),
                &SaltString::encode_b64(b"fixture-password-salt").unwrap(),
            )
            .unwrap()
            .to_string();
        store.setup("owner", &hash).await.unwrap();
        let (owner, _) = store.credentials("owner").await.unwrap().unwrap();
        store.save_session(MACHINE, &owner).await.unwrap();
        let state = AppState::new(
            store,
            "fixture-bootstrap-only-for-test-server".into(),
            origin.into(),
        )
        .unwrap();
        let login = browser::login(
            State(state.clone()),
            auth_limits::Peer::default(),
            HeaderMap::new(),
            Ok(Json(browser::BrowserLogin {
                username: "owner".into(),
                password: password.into(),
                remember: false,
                app: false,
            })),
        )
        .await
        .ok()
        .unwrap();
        let cookie = login.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();
        let body = to_bytes(login.into_body(), 4096).await.unwrap();
        let response: Value = serde_json::from_slice(&body).unwrap();
        let csrf = response["csrf_token"].as_str().unwrap().to_string();
        let socket = directory.join("control.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let uid = std::fs::metadata(&socket).unwrap().uid();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let listener = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                let reply = match request["op"].as_str() {
                    Some("qr") if request["bridge"] == BRIDGE => {
                        json!({"ok": true, "svg": QR, "generated_at_ms": 123})
                    }
                    Some("status") if request["bridge"].is_null() => json!({
                        "ok": true, "bridges": [{"id": BRIDGE, "label": "Fixture", "pair_code": true}]
                    }),
                    Some("status") => json!({
                        "ok": true, "phase": "linking", "attempt": ATTEMPT, "active": true, "authenticated": false,
                        "ready": false, "health_known": true, "qr_available": true,
                        "unused_secret": "fixture-value-must-not-be-returned",
                    }),
                    Some("pair-code") => json!({"ok": true, "code": "ABCD-1234"}),
                    Some("qr") => json!({"ok": false, "error": "qr_unavailable"}),
                    _ => json!({"ok": true}),
                };
                recorded.lock().await.push(request);
                stream
                    .get_mut()
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
            }
        });
        let router = routes(Host { socket, uid })
            .route(
                "/api/v2/browser/session",
                post(browser::login).get(browser::session),
            )
            .layer(middleware::from_fn_with_state(state.clone(), guard))
            .layer(middleware::from_fn(response_shaping::shape))
            .layer(middleware::from_fn(never_cache_qr))
            .with_state(state);
        Self {
            router,
            cookie,
            csrf,
            directory,
            listener,
            calls,
        }
    }

    async fn request(&self, method: &str, path: &str, headers: &[(&str, &str)]) -> Response {
        let mut request = Request::builder()
            .uri(path)
            .method(method)
            .header(header::HOST, OWNER);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        self.router
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.listener.abort();
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

#[tokio::test]
async fn page_and_host_reads_require_an_owner_browser_session() {
    let f = Fixture::new().await;
    for path in [
        PAGE.to_string(),
        format!("{PAGE}/page.js"),
        format!("{API}/bridges"),
        format!("{API}/{BRIDGE}/status"),
        format!("{API}/{BRIDGE}/qr"),
    ] {
        assert_eq!(
            f.request("GET", &path, &[]).await.status(),
            StatusCode::UNAUTHORIZED
        );
        let auth = format!("Bearer {MACHINE}");
        assert_eq!(
            f.request("GET", &path, &[("authorization", &auth)])
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let forged = format!("{}={}", f.cookie.split('=').next().unwrap(), "a".repeat(64));
        assert_eq!(
            f.request("GET", &path, &[("cookie", &forged)])
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
    }
    assert!(f.calls.lock().await.is_empty());

    let headers = [("cookie", f.cookie.as_str())];
    let page = f.request("GET", PAGE, &headers).await;
    assert_eq!(page.status(), StatusCode::OK);
    assert_eq!(page.headers()[header::CACHE_CONTROL], "no-store");
    let html = to_bytes(page.into_body(), 8192).await.unwrap();
    let html = std::str::from_utf8(&html).unwrap();
    assert!(html.contains("Settings → Linked devices → Link a device → scan"));
    assert!(html.contains(&format!(r#"<script defer src="{PAGE}/page.js"></script>"#)));
    assert!(!html.contains(&f.csrf));

    let script = f.request("GET", &format!("{PAGE}/page.js"), &headers).await;
    assert_eq!(script.status(), StatusCode::OK);
    assert_eq!(
        script.headers()[header::CONTENT_TYPE],
        "text/javascript; charset=utf-8"
    );
    assert_eq!(script.headers()[header::CACHE_CONTROL], "no-store");

    let status = f
        .request("GET", &format!("{API}/{BRIDGE}/status"), &headers)
        .await;
    let body = to_bytes(status.into_body(), 4096).await.unwrap();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["qr_available"], true);
    assert!(json.get("unused_secret").is_none());
}

#[tokio::test]
async fn every_action_requires_same_origin_and_session_csrf() {
    let f = Fixture::new().await;
    for op in ["start", "finish", "pair-code", "abort"] {
        let path = format!("{API}/{BRIDGE}/{op}");
        assert_eq!(
            f.request("POST", &path, &[]).await.status(),
            StatusCode::UNAUTHORIZED
        );
        let cookie = ("cookie", f.cookie.as_str());
        let csrf = ("x-orkestr-csrf", f.csrf.as_str());
        let same_origin = ("origin", ORIGIN);
        for headers in [
            vec![cookie, same_origin],
            vec![cookie, same_origin, ("x-orkestr-csrf", "forged")],
            vec![cookie, ("origin", "https://outside.test"), csrf],
            vec![cookie, csrf],
        ] {
            assert_eq!(
                f.request("POST", &path, &headers).await.status(),
                StatusCode::FORBIDDEN
            );
        }
    }
    assert!(f.calls.lock().await.is_empty());
    let owner = [
        ("cookie", f.cookie.as_str()),
        ("origin", ORIGIN),
        ("x-orkestr-csrf", f.csrf.as_str()),
    ];
    for op in ["start", "finish", "pair-code", "abort"] {
        let path = format!("{API}/{BRIDGE}/{op}");
        let mut headers = owner.to_vec();
        if op != "start" {
            headers.push(("x-orkestr-relink-attempt", ATTEMPT));
        }
        let response = f.request("POST", &path, &headers).await;
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(
            response.status(),
            if op == "pair-code" {
                StatusCode::OK
            } else {
                StatusCode::NO_CONTENT
            }
        );
    }
    let calls = f.calls.lock().await;
    assert_eq!(calls.len(), 4);
    assert_eq!(
        calls[0],
        json!({"version": 1, "op": "start", "bridge": BRIDGE, "attempt": null})
    );
    for call in &calls[1..] {
        assert_eq!(call["attempt"], ATTEMPT);
    }
}

#[tokio::test]
async fn abort_requires_one_valid_attempt_before_calling_host() {
    let f = Fixture::new().await;
    let path = format!("{API}/{BRIDGE}/abort");
    for values in [vec![], vec!["wrong"], vec![ATTEMPT, ATTEMPT]] {
        let mut headers = vec![
            ("cookie", f.cookie.as_str()),
            ("origin", ORIGIN),
            ("x-orkestr-csrf", f.csrf.as_str()),
        ];
        for value in values {
            headers.push(("x-orkestr-relink-attempt", value));
        }
        assert_eq!(
            f.request("POST", &path, &headers).await.status(),
            StatusCode::BAD_REQUEST
        );
    }
    assert!(f.calls.lock().await.is_empty());
}

#[tokio::test]
#[ignore = "requires Node and the pinned Puppeteer browser"]
async fn browser_login_and_settings_navigation() {
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", socket.local_addr().unwrap());
    let fixture = Fixture::with_origin(&origin).await;
    let settings = include_str!("../../../../ui/src/settings/orkestr_settings_view.rs");
    let link = settings
        .lines()
        .find(|line| line.contains(r#""WhatsApp device link""#))
        .and_then(|line| line.split('"').nth(1))
        .unwrap();
    let settings_html =
        format!(r#"<h1>Orkestr settings</h1><a href="{link}">WhatsApp device link</a>"#);
    let router = fixture
        .router
        .clone()
        .route("/", get(move || async move { Html(settings_html) }));
    let server = tokio::spawn(async move { axum::serve(socket, router).await.unwrap() });
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../ui/tests/settings/device_link.test.mjs");
    let result = tokio::process::Command::new("node")
        .args(["--test", "--test-name-pattern=real Core browser login"])
        .arg(script)
        .env("ORKESTR_DEVICE_LINK_FIXTURE_URL", &origin)
        .output()
        .await
        .unwrap();
    server.abort();
    assert!(
        result.status.success(),
        "{}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr),
    );
}

#[tokio::test]
async fn qr_bytes_are_owner_only_and_never_cacheable() {
    let f = Fixture::new().await;
    let path = format!("{API}/{BRIDGE}/qr");
    let cookie = ("cookie", f.cookie.as_str());
    let attempt = ("x-orkestr-relink-attempt", ATTEMPT);
    for headers in [
        vec![cookie, attempt],
        vec![cookie, attempt, ("if-none-match", "*")],
    ] {
        let response = f.request("GET", &path, &headers).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "image/svg+xml; charset=utf-8"
        );
        assert_eq!(
            response.headers()[header::CONTENT_SECURITY_POLICY],
            QR_POLICY
        );
        assert_eq!(response.headers()["x-qr-generated-at-ms"], "123");
        assert!(!response.headers().contains_key(header::ETAG));
        assert_eq!(to_bytes(response.into_body(), 4096).await.unwrap(), QR);
    }
    for (path, headers, expected) in [
        (path.clone(), vec![], StatusCode::UNAUTHORIZED),
        (
            path,
            vec![cookie, ("origin", "https://outside.test")],
            StatusCode::FORBIDDEN,
        ),
        (
            format!("{API}/missing/qr"),
            vec![cookie, attempt],
            StatusCode::CONFLICT,
        ),
    ] {
        let response = f.request("GET", &path, &headers).await;
        assert_eq!(response.status(), expected);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    }
}
