//! The OAuth flow through the canonical router and guard: a synthetic Core
//! owner, a fake metadata-document fetcher and synthetic clients only.
use super::client_metadata::{public_address, BoxFuture, ClientMetadata};
use super::{Config, McpOAuth};
use crate::AppState;
use axum::{body::Body, http::Request, Router};
use orkestr_v2_store_sqlite::{mcp_oauth as oauth, Store};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tower::ServiceExt;
use uuid::Uuid;

const COOKIE: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const OTHER_COOKIE: &str = "4444444444444444444444444444444444444444444444444444444444444444";
const REDIRECT: &str = "https://chatgpt.com/connector/oauth/fixture";
const DOC: &str = "https://client.example.test/oauth/metadata.json";
const VERIFIER: &str = "synthetic-verifier-0123456789-abcdefghijklmnopqrstuvwxyz";

struct FakeDocuments(Value);
impl ClientMetadata for FakeDocuments {
    fn fetch<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Value, &'static str>> {
        let value = self.0.clone();
        Box::pin(async move {
            if url == DOC {
                Ok(value)
            } else {
                Err("client_metadata_unavailable")
            }
        })
    }
}

struct Lab {
    root: std::path::PathBuf,
    store: Store,
    app: Router,
    owner: String,
}

impl Lab {
    async fn new(enabled: bool, document: Value) -> Self {
        Self::with_public_origin(enabled, document, None).await
    }

    async fn with_public_origin(
        enabled: bool,
        document: Value,
        public_origin: Option<String>,
    ) -> Self {
        let config = Config {
            public_origin,
            redirect_hosts: vec!["chatgpt.com".into()],
            allow_loopback: false,
            file_hosts: crate::mcp_oauth::default_file_hosts(),
            connector_files_socket: None,
            whatsapp_account_id: None,
            whatsapp_ref_key: None,
            german_whatsapp: None,
        };
        Self::with_config(enabled, document, |_| config).await
    }

    async fn with_config(
        enabled: bool,
        document: Value,
        config: impl FnOnce(&str) -> Config,
    ) -> Self {
        let root = std::env::temp_dir().join(format!("mcp-oauth-http-{}", Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let store = Store::open(&root.join("core.sqlite3")).await.unwrap();
        store.setup("synthetic", "hash").await.unwrap();
        let owner = store.credentials("synthetic").await.unwrap().unwrap().0;
        for cookie in [COOKIE, OTHER_COOKIE] {
            store
                .save_session(&format!("browser:{cookie}"), &owner)
                .await
                .unwrap();
        }
        let mut state =
            AppState::new(store.clone(), "ef".repeat(32), "http://localhost".into()).unwrap();
        if enabled {
            state = state.with_mcp_oauth_runtime(McpOAuth::new(
                config(&owner.to_string()),
                Arc::new(FakeDocuments(document)),
            ));
        }
        Self {
            root,
            store,
            app: crate::router(state),
            owner: owner.to_string(),
        }
    }

    async fn call(
        &self,
        method: &str,
        uri: &str,
        cookie: Option<&str>,
        body: Option<(&str, String)>,
        auth: Option<&str>,
    ) -> (u16, axum::http::HeaderMap, String) {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost");
        if let Some(cookie) = cookie {
            request = request.header("cookie", format!("orkestr_v2_session={cookie}"));
            if method != "GET" {
                let csrf = format!(
                    "{:x}",
                    Sha256::digest(format!("orkestr-v2-browser-csrf-v1:{cookie}").as_bytes())
                );
                request = request.header("origin", "http://localhost");
                if uri != super::DECIDE {
                    request = request.header("x-orkestr-csrf", csrf);
                }
            }
        }
        if let Some(auth) = auth {
            request = request.header("authorization", auth);
        }
        let request = match body {
            Some((kind, text)) => request.header("content-type", kind).body(Body::from(text)),
            None => request.body(Body::empty()),
        }
        .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, headers, String::from_utf8(bytes.to_vec()).unwrap())
    }

    async fn register(&self, body: Value) -> (u16, Value) {
        let (status, _, text) = self
            .call(
                "POST",
                super::REGISTER,
                None,
                Some(("application/json", body.to_string())),
                None,
            )
            .await;
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    /// Runs authorize and consent; answers the redirect the owner's decision produced.
    async fn authorize(
        &self,
        client_id: &str,
        decision: &str,
        cookie_for_decision: &str,
    ) -> String {
        self.authorize_page(client_id, decision, cookie_for_decision)
            .await
            .0
    }

    /// As `authorize`, with the consent page the owner saw.
    async fn authorize_page(
        &self,
        client_id: &str,
        decision: &str,
        cookie_for_decision: &str,
    ) -> (String, String) {
        let page = self.open_consent(client_id).await;
        let (status, location, _) = self.decide(&page, decision, cookie_for_decision).await;
        if status != 303 {
            return (format!("status:{status}"), page);
        }
        (location, page)
    }

    async fn open_consent(&self, client_id: &str) -> String {
        let query = format!(
            "response_type=code&client_id={}&redirect_uri={}&state=fixture-state&code_challenge={}&code_challenge_method=S256&resource={}",
            enc(client_id),
            enc(REDIRECT),
            oauth::pkce_s256(VERIFIER),
            enc("http://localhost/mcp")
        );
        let (status, headers, continuation) = self
            .call(
                "GET",
                &format!("{}?{query}", super::AUTHORIZE),
                None,
                None,
                None,
            )
            .await;
        assert_eq!(status, 200);
        assert!(headers["content-security-policy"]
            .to_str()
            .unwrap()
            .ends_with("form-action 'none'"));
        assert_eq!(headers["referrer-policy"], "no-referrer");
        let consent_url = format!("{}?{query}", super::CONSENT);
        assert!(continuation.contains(&super::escape(&consent_url)));
        let (status, _, text) = self.call("GET", &consent_url, None, None, None).await;
        assert_eq!(status, 401, "consent needs the owner session");
        let (status, headers, page) = self
            .call("GET", &consent_url, Some(COOKIE), None, None)
            .await;
        assert_eq!(status, 200, "{page}");
        assert_eq!(headers["x-frame-options"], "DENY");
        assert_eq!(headers["content-security-policy"],
            "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'; base-uri 'none'; form-action 'self' https://chatgpt.com");
        assert_eq!(headers["referrer-policy"], "same-origin");
        assert!(page.contains("all your Orkestr conversations"));
        assert!(page.contains("Stays connected until you disconnect it."));
        assert!(!text.contains("mcc_"));
        page
    }

    /// Submits a consent page; answers the status, redirect and body.
    async fn decide(&self, page: &str, decision: &str, cookie: &str) -> (u16, String, String) {
        let consent = page
            .split("name=\"csrf_token\" value=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap()
            .to_owned();
        let form = format!("csrf_token={}&decision={decision}", enc(&consent));
        let (status, _, _) = self
            .call(
                "GET",
                &format!("{}?{form}", super::DECIDE),
                Some(COOKIE),
                None,
                None,
            )
            .await;
        assert_eq!(status, 405);
        let (status, headers, body) = self
            .call(
                "POST",
                super::DECIDE,
                Some(cookie),
                Some(("application/x-www-form-urlencoded", form)),
                None,
            )
            .await;
        let location = headers
            .get("location")
            .map_or("", |value| value.to_str().unwrap());
        (status, location.to_owned(), body)
    }

    async fn token(&self, form: &str, auth: Option<&str>) -> (u16, Value) {
        let (status, headers, text) = self
            .call(
                "POST",
                super::TOKEN,
                None,
                Some(("application/x-www-form-urlencoded", form.to_owned())),
                auth,
            )
            .await;
        if status == 200 {
            assert_eq!(headers["pragma"], "no-cache");
        }
        (status, serde_json::from_str(&text).unwrap())
    }

    async fn finish(self) {
        self.store.close().await;
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn public_origin_keeps_v1_resource_behind_the_edge() {
    let public = "https://app.example.test";
    let lab = Lab::with_public_origin(true, Value::Null, Some(public.into())).await;
    for (path, field, expected) in [
        (super::AS_METADATA, "issuer", public),
        (
            super::RESOURCE_METADATA_MCP,
            "resource",
            "https://app.example.test/mcp",
        ),
    ] {
        let (status, _, body) = lab.call("GET", path, None, None, None).await;
        assert_eq!(status, 200);
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()[field],
            expected
        );
    }
    let (status, headers, _) = lab
        .call(
            "POST",
            "/mcp",
            None,
            Some((
                "application/json",
                json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}).to_string(),
            )),
            None,
        )
        .await;
    assert_eq!(status, 401);
    assert_eq!(headers["www-authenticate"], "Bearer resource_metadata=\"https://app.example.test/.well-known/oauth-protected-resource/mcp\"");
    for malformed in [
        "http://app.example.test",
        "https://app.example.test/",
        "https://app.example.test?query",
        "https://name@app.example.test",
    ] {
        assert!(!super::valid_public_origin(malformed));
    }
}

fn enc(value: &str) -> String {
    percent_encoding::utf8_percent_encode(value, percent_encoding::NON_ALPHANUMERIC).to_string()
}

fn param(url: &str, key: &str) -> Option<String> {
    super::pairs(url.split_once('?')?.1)?.get(key).cloned()
}

fn basic(id: &str, secret: &str) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let raw = format!("{}:{}", enc(id), enc(secret));
    let mut out = String::new();
    for chunk in raw.as_bytes().chunks(3) {
        let bytes = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = u32::from(bytes[0]) << 16 | u32::from(bytes[1]) << 8 | u32::from(bytes[2]);
        for index in 0..4 {
            if index <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * index) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    format!("Basic {out}")
}

#[tokio::test]
async fn every_route_is_off_without_configuration() {
    let lab = Lab::new(false, Value::Null).await;
    for (method, uri) in [
        ("GET", super::AS_METADATA),
        ("GET", super::RESOURCE_METADATA),
        ("GET", super::RESOURCE_METADATA_MCP),
        ("POST", super::REGISTER),
        ("POST", super::TOKEN),
        ("POST", super::REVOKE),
        ("GET", super::AUTHORIZE),
        ("GET", super::CONSENT),
        ("POST", super::DECIDE),
        ("GET", super::CONNECTIONS),
        ("POST", "/api/v2/mcp-oauth/connections/fixture/revoke"),
        ("POST", super::REVOKE_FORM),
        ("POST", super::VOICE_KEY_FORM),
    ] {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("origin", "https://other.example.test")
            .header("cookie", "fixture=untrusted")
            .body(Body::from("x".repeat(65_536)))
            .unwrap();
        assert_eq!(
            lab.app.clone().oneshot(request).await.unwrap().status(),
            404,
            "{uri}"
        );
    }
    lab.finish().await;
}

async fn active(store: &Store, access: &str) -> bool {
    store
        .mcp_principal(access, "http://localhost/mcp", super::now_ms())
        .await
        .unwrap()
        .is_some()
}

/// One request with exactly the given headers (no CSRF header is added).
async fn browser(
    lab: &Lab,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    form: Option<String>,
) -> (u16, axum::http::HeaderMap, String) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let request = match form {
        Some(form) => request
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(form)),
        None => request.body(Body::empty()),
    }
    .unwrap();
    let response = lab.app.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, headers, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn owner_page_lists_and_disconnects_assistants_with_a_session_bound_form() {
    let lab = Lab::new(true, Value::Null).await;
    let now = super::now_ms();
    let grant = oauth::Grant {
        grant_id: "grant_page_fixture".into(),
        owner_id: lab.owner.clone(),
        agent_id: "page_fixture".into(),
        client_id: "page_fixture".into(),
        client_name: "<b>Fixture & \"Co\"</b>".into(),
        observe: oauth::Permission::All,
        reply: oauth::Permission::All,
        message: oauth::Permission::All,
        files: oauth::FilePermission::All,
        whatsapp_read: Vec::new(),
        created_at_ms: now,
    };
    lab.store.mcp_upsert_grant(&grant).await.unwrap();
    let access = lab
        .store
        .mcp_issue_tokens(
            &grant.client_id,
            &grant.grant_id,
            "http://localhost/mcp",
            &oauth::SCOPES.map(str::to_owned),
            now,
        )
        .await
        .unwrap()
        .access_token;
    let session = format!("orkestr_v2_session={COOKIE}");
    let session = session.as_str();
    let other_session = format!("orkestr_v2_session={OTHER_COOKIE}");
    let other_session = other_session.as_str();
    let csrf = |cookie: &str| {
        format!(
            "{:x}",
            Sha256::digest(format!("orkestr-v2-browser-csrf-v1:{cookie}").as_bytes())
        )
    };
    let html = "text/html,application/xhtml+xml;q=0.9";

    // A browser without a session sees no connection.
    let (status, headers, page) =
        browser(&lab, "GET", super::CONNECTIONS, &[("accept", html)], None).await;
    assert_eq!(status, 401, "{page}");
    assert_eq!(headers["cache-control"], "no-store");
    assert!(!page.contains("grant_page_fixture") && !page.contains("Fixture"));

    // The owner's browser gets the page; API callers keep the JSON answer.
    let (status, headers, page) = browser(
        &lab,
        "GET",
        super::CONNECTIONS,
        &[("accept", html), ("cookie", session)],
        None,
    )
    .await;
    assert_eq!(status, 200, "{page}");
    assert!(headers["content-type"]
        .to_str()
        .unwrap()
        .starts_with("text/html"));
    assert_eq!(headers["cache-control"], "no-store");
    assert_eq!(headers["x-frame-options"], "DENY");
    let policy = headers["content-security-policy"].to_str().unwrap();
    assert!(policy.contains("frame-ancestors 'none'"), "{policy}");
    assert!(policy.ends_with("form-action 'self'"), "{policy}");
    assert_eq!(
        headers["referrer-policy"], "same-origin",
        "else browsers post the forms with Origin null"
    );
    assert!(
        page.contains("&lt;b&gt;Fixture &amp; &quot;Co&quot;&lt;/b&gt;"),
        "{page}"
    );
    assert!(!page.contains("<b>Fixture"));
    assert!(page.contains(&format!(
        "<form method=\"post\" action=\"{}\">",
        super::REVOKE_FORM
    )));
    assert!(page.contains("name=\"grant_id\" value=\"grant_page_fixture\""));
    assert!(page.contains("until you disconnect it"), "{page}");
    assert!(
        !page.contains("Renew") && !page.contains("until 20"),
        "{page}"
    );
    let token = page
        .split("name=\"csrf_token\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .to_owned();
    assert_eq!(token, csrf(COOKIE), "the form carries the session's token");
    assert!(!page.contains(&access));
    assert!(!page.contains("Access revoked."));
    for accept in [None, Some("application/json")] {
        let mut headers = vec![("cookie", session)];
        headers.extend(accept.map(|accept| ("accept", accept)));
        let (status, _, text) = browser(&lab, "GET", super::CONNECTIONS, &headers, None).await;
        assert_eq!(status, 200);
        let listed: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(listed["connections"][0]["grant_id"], "grant_page_fixture");
    }

    // Refused forms change nothing.
    let form =
        |grant: &str, token: &str| format!("grant_id={}&csrf_token={}", enc(grant), enc(token));
    let origin = ("origin", "http://localhost");
    for (headers, body, status) in [
        (
            vec![origin, ("cookie", session)],
            format!("grant_id={}", grant.grant_id),
            403,
        ),
        (
            vec![origin, ("cookie", session)],
            form(&grant.grant_id, ""),
            403,
        ),
        (
            vec![origin, ("cookie", session)],
            form(&grant.grant_id, &csrf(OTHER_COOKIE)),
            403,
        ),
        (
            vec![origin, ("cookie", other_session)],
            form(&grant.grant_id, &token),
            403,
        ),
        (
            vec![
                ("origin", "https://other.example.test"),
                ("cookie", session),
            ],
            form(&grant.grant_id, &token),
            403,
        ),
        (
            vec![("cookie", session)],
            form(&grant.grant_id, &token),
            403,
        ),
        (vec![origin], form(&grant.grant_id, &token), 401),
        (
            vec![origin, ("cookie", "orkestr_v2_session=not-a-session")],
            form(&grant.grant_id, &token),
            401,
        ),
        (
            vec![origin, ("cookie", session)],
            form("grant_unknown", &token),
            404,
        ),
    ] {
        let (got, headers, text) = browser(
            &lab,
            "POST",
            super::REVOKE_FORM,
            &headers,
            Some(body.clone()),
        )
        .await;
        assert_eq!(got, status, "{body}: {text}");
        assert!(headers.get("location").is_none(), "{body}");
        assert!(active(&lab.store, &access).await, "{body}");
    }
    let (status, _, _) = browser(
        &lab,
        "GET",
        super::REVOKE_FORM,
        &[("cookie", session)],
        None,
    )
    .await;
    assert_eq!(status, 405);
    // The JSON route keeps requiring the CSRF header: the exemption is exact.
    let (status, _, _) = browser(
        &lab,
        "POST",
        &format!("{}/{}/revoke", super::CONNECTIONS, grant.grant_id),
        &[origin, ("cookie", session)],
        Some(form(&grant.grant_id, &token)),
    )
    .await;
    assert_eq!(status, 403);
    assert!(active(&lab.store, &access).await);

    // The owner's Disconnect revokes every token of the grant and returns to the page.
    let (status, headers, _) = browser(
        &lab,
        "POST",
        super::REVOKE_FORM,
        &[origin, ("cookie", session)],
        Some(form(&grant.grant_id, &token)),
    )
    .await;
    assert_eq!(status, 303);
    assert_eq!(
        headers["location"],
        format!("{}?revoked=1", super::CONNECTIONS)
    );
    assert_eq!(headers["cache-control"], "no-store");
    assert!(!active(&lab.store, &access).await);
    assert!(lab
        .store
        .mcp_connections(&lab.owner, super::now_ms())
        .await
        .unwrap()
        .is_empty());
    let (status, _, page) = browser(
        &lab,
        "GET",
        &format!("{}?revoked=1", super::CONNECTIONS),
        &[("accept", html), ("cookie", session)],
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert!(page.contains("Access revoked."), "{page}");
    assert!(page.contains("No assistant is connected."), "{page}");
    let (status, _, _) = browser(
        &lab,
        "POST",
        super::REVOKE_FORM,
        &[origin, ("cookie", session)],
        Some(form(&grant.grant_id, &token)),
    )
    .await;
    assert_eq!(status, 404, "a revoked connection is gone");
    lab.finish().await;
}

#[tokio::test]
async fn owner_page_makes_a_voice_key_for_one_device_and_shows_it_once() {
    let lab = Lab::new(true, Value::Null).await;
    let session = format!("orkestr_v2_session={COOKIE}");
    let html = [("accept", "text/html"), ("cookie", session.as_str())];
    let (status, _, page) = browser(&lab, "GET", super::CONNECTIONS, &html, None).await;
    assert_eq!(status, 200);
    let after = page.split("name=\"csrf_token\" value=\"").nth(1).unwrap();
    let token = after.split('"').next().unwrap();
    let form = |device: &str, token: &str| format!("device={}&csrf_token={token}", enc(device));
    let post = [("origin", "http://localhost"), ("cookie", session.as_str())];
    let foreign = [post[1], ("origin", "https://other.example.test")];
    for (headers, body, expected) in [
        (&post[..], form("iPhone", ""), 403),
        (&foreign[..], form("iPhone", token), 403),
        (&post[..1], form("iPhone", token), 401),
        (&post[..], form("", token), 400),
        (&post[..], form("a]\nb", token), 400),
        (
            &post[..],
            form("a device with a much too long name", token),
            400,
        ),
    ] {
        let (status, _, text) =
            browser(&lab, "POST", super::VOICE_KEY_FORM, headers, Some(body)).await;
        assert_eq!(status, expected, "{text}");
        assert!(!text.contains("ovk_"));
    }
    let body = Some(form("iPhone", token));
    let (status, headers, shown) = browser(&lab, "POST", super::VOICE_KEY_FORM, &post, body).await;
    assert_eq!(status, 200, "{shown}");
    assert_eq!(headers["cache-control"], "no-store");
    let key = shown.split("ovk_").nth(1).unwrap().split('<').next();
    let bearer = format!("Bearer ovk_{}", key.unwrap());
    let latest = "/mcp/voice/latest";
    let (status, _, _) = lab.call("GET", latest, None, None, Some(&bearer)).await;
    assert_eq!(status, 200);
    let (_, _, page) = browser(&lab, "GET", super::CONNECTIONS, &html, None).await;
    assert!(page.contains("Disconnect iPhone voice key"), "{page}");
    assert!(!page.contains("ovk_"));
    lab.finish().await;
}

#[tokio::test]
async fn the_voice_app_signs_in_and_gets_only_a_voice_key() {
    let lab = Lab::new(true, Value::Null).await;
    let query = |back: &str, resource: &str| {
        let challenge = oauth::pkce_s256(VERIFIER);
        format!("{}?response_type=code&client_id=orkestr-voice-iphone&redirect_uri={}&state=s1&code_challenge={challenge}&code_challenge_method=S256&resource={}", super::CONSENT, enc(back), enc(resource))
    };
    let (back, voice) = (super::VOICE_RETURN, "http://localhost/mcp/voice");
    for bad in [
        query("com.example.other:/signed-in", voice),
        query(REDIRECT, voice),
        query(back, "http://localhost/mcp"),
    ] {
        assert_eq!(lab.call("GET", &bad, Some(COOKIE), None, None).await.0, 400);
    }
    let query = query(back, voice);
    assert_eq!(lab.call("GET", &query, None, None, None).await.0, 401);
    let open = || lab.call("GET", &query, Some(COOKIE), None, None);
    let (status, headers, page) = open().await;
    assert_eq!(status, 200);
    let policy = headers["content-security-policy"].to_str().unwrap();
    assert!(
        policy.contains("form-action 'self' com.orkestr.hush:"),
        "{policy}"
    );
    assert!(page.contains("your <strong>iPhone</strong>"), "{page}");
    assert!(!page.contains("all your Orkestr conversations"));
    let (_, refused, _) = lab.decide(&page, "deny", COOKIE).await;
    assert!(refused.starts_with(&format!("{back}?error=")));
    assert_eq!(param(&refused, "error").unwrap(), "access_denied");

    let sign_in = || async {
        let (_, _, page) = open().await;
        let (status, location, _) = lab.decide(&page, "approve", COOKIE).await;
        assert_eq!(status, 303);
        assert!(location.starts_with(&format!("{back}?code=")), "{location}");
        param(&location, "code").unwrap()
    };
    let form = |code: &str, client: &str, verifier: &str| {
        format!("grant_type=authorization_code&client_id={client}&code={}&redirect_uri={}&code_verifier={verifier}", enc(code), enc(back))
    };
    let iphone = "orkestr-voice-iphone";
    // Another app that caught the code has no verifier, and the Watch's client
    // cannot use it either. Both leave it to the app that asked.
    let code = sign_in().await;
    for bad in [
        form(&code, iphone, &"x".repeat(43)),
        form(&code, "orkestr-voice-watch", VERIFIER),
        format!("{}&resource=other", form(&code, iphone, VERIFIER)),
    ] {
        assert_eq!(lab.token(&bad, None).await.0, 400);
    }
    let now = super::now_ms;
    let connections = || lab.store.mcp_connections(&lab.owner, now());
    assert!(connections().await.unwrap().is_empty());
    let (status, answer) = lab.token(&form(&code, iphone, VERIFIER), None).await;
    assert_eq!(status, 200);
    let key = answer["access_token"].as_str().unwrap();
    assert!(key.starts_with("ovk_") && answer["refresh_token"].is_null());
    assert!(answer["expires_in"].is_null(), "it has no end date");
    let mcp = lab.store.mcp_principal(key, "http://localhost/mcp", now());
    assert!(mcp.await.unwrap().is_none());
    let bearer = format!("Bearer {key}");
    let latest = || lab.call("GET", "/mcp/voice/latest", None, None, Some(&bearer));
    assert_eq!(latest().await.0, 200);
    assert_eq!(
        connections().await.unwrap()[0].client_name,
        "iPhone voice key"
    );
    assert_eq!(lab.token(&form(&code, iphone, VERIFIER), None).await.0, 400);

    // Signing in again keeps the device; the old key works until the exchange.
    let voice = "http://localhost/mcp/voice";
    let store = &lab.store;
    let grant = |key: String| async move {
        let found = store.mcp_principal(&key, voice, now()).await;
        found.unwrap().map(|one| one.grant)
    };
    let first = grant(key.into()).await.unwrap();
    let code = sign_in().await;
    assert!(grant(key.into()).await.is_some());
    let (_, answer) = lab.token(&form(&code, iphone, VERIFIER), None).await;
    assert!(grant(key.into()).await.is_none());
    let key = answer["access_token"].as_str().unwrap();
    let second = grant(key.into()).await.unwrap();
    assert_eq!(
        (&second.grant_id, &second.observe),
        (&first.grant_id, &first.observe)
    );
    assert_eq!(connections().await.unwrap().len(), 1);
    let bearer = format!("Bearer {key}");
    let latest = || lab.call("GET", "/mcp/voice/latest", None, None, Some(&bearer));
    let out = format!("client_id={iphone}&token={key}");
    let headers = [("content-type", "application/x-www-form-urlencoded")];
    let (status, _, _) = browser(&lab, "POST", super::REVOKE, &headers, Some(out)).await;
    assert_eq!(status, 200);
    assert_eq!(latest().await.0, 401);
    assert!(connections().await.unwrap().is_empty());

    // Only live keys count, when a key is made: the signed-out one does not.
    let code = sign_in().await;
    let mut pasted = Vec::new();
    for _ in 0..16 {
        let made = lab
            .store
            .mcp_issue_voice_key(&lab.owner, "Pad", voice, now());
        pasted.push(made.await.unwrap());
    }
    let (status, full) = lab.token(&form(&code, iphone, VERIFIER), None).await;
    assert_eq!(
        (status, &full["error_description"]),
        (400, &json!(super::TOO_MANY_KEYS))
    );
    let pad = grant(pasted.remove(0)).await.unwrap();
    let ended = lab
        .store
        .mcp_revoke_connection(&lab.owner, &pad.grant_id, now());
    assert!(ended.await.unwrap());
    assert_eq!(lab.token(&form(&code, iphone, VERIFIER), None).await.0, 200);

    // A code of a device that was disconnected in between gives no key.
    let code = sign_in().await;
    let mut db = <sqlx::SqliteConnection as sqlx::Connection>::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new().filename(lab.root.join("core.sqlite3")),
    )
    .await
    .unwrap();
    sqlx::query("UPDATE delegated_agent_grants SET revoked_at_ms=1")
        .execute(&mut db)
        .await
        .unwrap();
    assert_eq!(lab.token(&form(&code, iphone, VERIFIER), None).await.0, 400);
    lab.finish().await;
}

#[tokio::test]
async fn registered_client_completes_code_exchange_refresh_and_revocation() {
    let lab = Lab::new(true, Value::Null).await;
    let (status, _, text) = lab.call("GET", super::AS_METADATA, None, None, None).await;
    assert_eq!(status, 200);
    let metadata: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(metadata["issuer"], "http://localhost");
    assert_eq!(
        metadata["authorization_endpoint"],
        "http://localhost/mcp-oauth/authorize"
    );
    assert_eq!(
        metadata["code_challenge_methods_supported"],
        json!(["S256"])
    );
    let (_, _, text) = lab
        .call("GET", super::RESOURCE_METADATA_MCP, None, None, None)
        .await;
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap()["resource"],
        "http://localhost/mcp"
    );

    let (status, refused) = lab
        .register(json!({"redirect_uris": ["https://evil.example.test/cb"]}))
        .await;
    assert_eq!(
        (status, refused["error"].as_str()),
        (400, Some("invalid_redirect_uri"))
    );
    let (status, client) = lab
        .register(json!({"redirect_uris": [REDIRECT], "client_name": "Fixture assistant"}))
        .await;
    assert_eq!(status, 201);
    assert_eq!(client["token_endpoint_auth_method"], "client_secret_basic");
    let id = client["client_id"].as_str().unwrap().to_owned();
    let secret = client["client_secret"].as_str().unwrap().to_owned();

    let location = lab.authorize(&id, "approve", COOKIE).await;
    assert!(location.starts_with(REDIRECT), "{location}");
    assert_eq!(param(&location, "state").as_deref(), Some("fixture-state"));
    assert_eq!(param(&location, "iss").as_deref(), Some("http://localhost"));
    let code = param(&location, "code").unwrap();

    // Wrong client secret, then a wrong verifier, which also uses up the code.
    let form = format!(
        "grant_type=authorization_code&code={}&redirect_uri={}&code_verifier={}",
        enc(&code),
        enc(REDIRECT),
        VERIFIER
    );
    let (status, body) = lab.token(&form, Some(&basic(&id, "wrong"))).await;
    assert_eq!(
        (status, body["error"].as_str()),
        (401, Some("invalid_client"))
    );
    let (status, body) = lab.token(&form, Some(&basic(&id, &secret))).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["scope"],
        "threads:read threads:comment threads:message"
    );
    let access = body["access_token"].as_str().unwrap().to_owned();
    let refresh = body["refresh_token"].as_str().unwrap().to_owned();
    let (status, body) = lab.token(&form, Some(&basic(&id, &secret))).await;
    assert_eq!(
        (status, body["error"].as_str()),
        (400, Some("invalid_grant")),
        "code is single use"
    );
    assert!(lab
        .store
        .mcp_principal(&access, "http://localhost/mcp", super::now_ms())
        .await
        .unwrap()
        .is_some());

    use super::counters::{token_count, Grant, Outcome};
    let (issued, refused) = (
        token_count(Grant::RefreshToken, Outcome::Issued),
        token_count(Grant::RefreshToken, Outcome::InvalidGrant),
    );
    let refresh_form = format!("grant_type=refresh_token&refresh_token={}", enc(&refresh));
    let (status, rotated) = lab.token(&refresh_form, Some(&basic(&id, &secret))).await;
    assert_eq!(status, 200);
    let (status, _) = lab.token(&refresh_form, Some(&basic(&id, &secret))).await;
    assert_eq!(status, 200, "the first answer may have been lost");
    let unknown = "grant_type=refresh_token&refresh_token=unknown";
    let (status, _) = lab.token(unknown, Some(&basic(&id, &secret))).await;
    assert_eq!(status, 400);
    // The switch's rollback trigger: a refused refresh is visible as a count.
    assert!(token_count(Grant::RefreshToken, Outcome::Issued) > issued);
    assert!(token_count(Grant::RefreshToken, Outcome::InvalidGrant) > refused);

    let rotated_access = rotated["access_token"].as_str().unwrap();
    assert!(lab
        .store
        .mcp_principal(rotated_access, "http://localhost/mcp", super::now_ms())
        .await
        .unwrap()
        .is_some());

    let code = param(&lab.authorize(&id, "approve", COOKIE).await, "code").unwrap();
    let form = format!(
        "grant_type=authorization_code&code={}&redirect_uri={}&code_verifier={VERIFIER}",
        enc(&code),
        enc(REDIRECT)
    );
    let (_, fresh) = lab.token(&form, Some(&basic(&id, &secret))).await;
    let fresh = fresh["access_token"].as_str().unwrap();
    let (_, other) = lab.register(json!({"redirect_uris": [REDIRECT]})).await;
    let other = basic(
        other["client_id"].as_str().unwrap(),
        other["client_secret"].as_str().unwrap(),
    );
    for (auth, status, active) in [
        (None, 401, true),
        (Some(other), 200, true),
        (Some(basic(&id, &secret)), 200, false),
    ] {
        let response = lab
            .call(
                "POST",
                super::REVOKE,
                None,
                Some((
                    "application/x-www-form-urlencoded",
                    format!("token={}", enc(fresh)),
                )),
                auth.as_deref(),
            )
            .await;
        assert_eq!(response.0, status);
        assert_eq!(
            lab.store
                .mcp_principal(fresh, "http://localhost/mcp", super::now_ms())
                .await
                .unwrap()
                .is_some(),
            active
        );
    }

    // The owner sees and revokes the connection; its tokens stop at once.
    let (status, _, text) = lab
        .call("GET", super::CONNECTIONS, Some(COOKIE), None, None)
        .await;
    assert_eq!(status, 200);
    let listed: Value = serde_json::from_str(&text).unwrap();
    let grant = listed["connections"][0]["grant_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (status, _, _) = lab
        .call(
            "POST",
            &format!("{}/{}/revoke", super::CONNECTIONS, grant),
            Some(COOKIE),
            Some(("application/json", "{}".into())),
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert!(lab
        .store
        .mcp_principal(&access, "http://localhost/mcp", super::now_ms())
        .await
        .unwrap()
        .is_none());
    assert!(lab
        .store
        .mcp_connections(&lab.owner, super::now_ms())
        .await
        .unwrap()
        .is_empty());
    lab.store.close().await;
    let (status, _, _) = lab
        .call(
            "POST",
            super::REVOKE,
            None,
            Some((
                "application/x-www-form-urlencoded",
                format!("token={}", enc(fresh)),
            )),
            Some(&basic(&id, &secret)),
        )
        .await;
    assert_eq!(status, 503, "an unavailable revocation store is an error");
    lab.finish().await;
}

const WHATSAPP_LINE: &str = "incoming WhatsApp messages";
const NATIVE: &str = "<strong>Orkestr</strong>";
const GERMAN: &str = "<strong>Personal &lt;phone&gt;</strong>";

impl Lab {
    /// A Core with both WhatsApp accounts configured, one client and a
    /// connection to its database.
    async fn with_whatsapp(
        key: bool,
        german_owner: Option<&str>,
        native_owner: Option<&str>,
        binding: &str,
        enabled: bool,
    ) -> (Self, sqlx::SqliteConnection, String) {
        let lab = Self::with_config(true, Value::Null, |me| {
            serde_json::from_value(json!({
                "whatsapp_account_id": "sender",
                "whatsapp_ref_key": key.then(|| "ab".repeat(32)),
                "german_whatsapp": {
                    "owner_id": german_owner.unwrap_or(me),
                    "base_url": "http://127.0.0.1:9",
                    "token_file": "/nonexistent/fixture",
                    "owner_approved_at": "2026-01-01T00:00:00Z",
                    "label": "Personal <phone>",
                },
            }))
            .unwrap()
        })
        .await;
        let mut db = <sqlx::SqliteConnection as sqlx::Connection>::connect_with(
            &sqlx::sqlite::SqliteConnectOptions::new().filename(lab.root.join("core.sqlite3")),
        )
        .await
        .unwrap();
        // Only the account and owner columns matter here, not the conversation.
        sqlx::query("PRAGMA foreign_keys=OFF")
            .execute(&mut db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO whatsapp_transport_accounts(account_id,peer_id,enabled,session_active) VALUES('sender','fixture-peer',?,0)")
            .bind(enabled)
            .execute(&mut db)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO whatsapp_ingress_bindings(binding_id,account_id,chat_id,chat_kind,owner_id,conversation_id,state,pending_limit)
             VALUES('binding','sender','120363000000000001@g.us','group',?,?,?,8)",
        )
        .bind(native_owner.unwrap_or(&lab.owner))
        .bind(Uuid::new_v4().to_string())
        .bind(binding)
        .execute(&mut db)
        .await
        .unwrap();
        let (_, client) = lab.register(json!({"redirect_uris": [REDIRECT], "token_endpoint_auth_methods_supported": ["none"]})).await;
        let id = client["client_id"].as_str().unwrap().to_owned();
        (lab, db, id)
    }
}

async fn enable_account(db: &mut sqlx::SqliteConnection, enabled: bool) {
    sqlx::query("UPDATE whatsapp_transport_accounts SET enabled=?")
        .bind(enabled)
        .execute(db)
        .await
        .unwrap();
}

/// The WhatsApp accounts of the only grant, or `None` without a grant.
async fn granted_accounts(db: &mut sqlx::SqliteConnection) -> Option<Vec<String>> {
    sqlx::query_scalar::<_, String>("SELECT whatsapp_read FROM delegated_agent_grants")
        .fetch_optional(db)
        .await
        .unwrap()
        .map(|stored| serde_json::from_str(&stored).unwrap())
}

fn names(accounts: &[&str]) -> Option<Vec<String>> {
    Some(accounts.iter().map(|name| name.to_string()).collect())
}

#[tokio::test]
async fn consent_grants_exactly_the_whatsapp_accounts_it_lists() {
    let other = Uuid::new_v4().to_string();
    let other = Some(other.as_str());
    // (ref key set, German account's owner, native binding's owner and state, account enabled) -> granted
    for (key, german, native, binding, enabled, granted) in [
        (true, None, None, "enabled", true, vec!["orkestr", "german"]),
        (true, other, None, "enabled", true, vec!["orkestr"]),
        (true, None, other, "enabled", true, vec!["german"]),
        (true, other, None, "paused", true, vec![]),
        (true, other, None, "enabled", false, vec![]),
        (false, None, None, "enabled", true, vec![]),
    ] {
        let (lab, mut db, id) = Lab::with_whatsapp(key, german, native, binding, enabled).await;
        // Reconnecting replaces the grant and must keep what the page lists.
        for _ in 0..2 {
            let (location, page) = lab.authorize_page(&id, "approve", COOKIE).await;
            assert!(param(&location, "code").is_some());
            assert_eq!(page.matches(WHATSAPP_LINE).count(), granted.len(), "{page}");
            assert_eq!(page.contains(NATIVE), granted.contains(&"orkestr"));
            assert_eq!(page.contains(GERMAN), granted.contains(&"german"));
            assert_eq!(granted_accounts(&mut db).await, names(&granted));
        }
        drop(db);
        lab.finish().await;
    }
}

#[tokio::test]
async fn a_stale_consent_page_grants_nothing() {
    let (lab, mut db, id) = Lab::with_whatsapp(true, None, None, "enabled", true).await;
    // The account is disabled while the page is open: shown again, not granted.
    let page = lab.open_consent(&id).await;
    enable_account(&mut db, false).await;
    let (status, _, shown) = lab.decide(&page, "approve", COOKIE).await;
    assert_eq!(status, 409);
    assert!(shown.contains("Nothing was approved") && shown.contains(GERMAN));
    assert!(!shown.contains(NATIVE));
    assert_eq!(granted_accounts(&mut db).await, None);

    // A newer decision wins, also once the account is enabled again.
    for decision in ["approve", "deny"] {
        enable_account(&mut db, true).await;
        let old = lab.open_consent(&id).await;
        assert!(old.contains(NATIVE));
        enable_account(&mut db, false).await;
        let newer = if decision == "approve" {
            shown.clone()
        } else {
            lab.open_consent(&id).await
        };
        let (status, _, _) = lab.decide(&newer, decision, COOKIE).await;
        assert_eq!(status, 303);
        enable_account(&mut db, true).await;
        assert_eq!(lab.decide(&old, "approve", COOKIE).await.0, 400);
        assert_eq!(granted_accounts(&mut db).await, names(&["german"]));
    }
    drop(db);
    lab.finish().await;
}

#[tokio::test]
async fn a_failed_code_leaves_the_earlier_grant_unchanged() {
    let (lab, mut db, id) = Lab::with_whatsapp(true, None, None, "enabled", false).await;
    lab.authorize(&id, "approve", COOKIE).await;
    enable_account(&mut db, true).await;
    sqlx::query("CREATE TRIGGER no_code BEFORE INSERT ON mcp_oauth_codes BEGIN SELECT RAISE(ABORT,'fixture'); END")
        .execute(&mut db)
        .await
        .unwrap();
    assert_eq!(lab.authorize(&id, "approve", COOKIE).await, "status:503");
    assert_eq!(granted_accounts(&mut db).await, names(&["german"]));
    drop(db);
    lab.finish().await;
}

#[tokio::test]
async fn denial_other_sessions_and_bad_requests_issue_nothing() {
    let lab = Lab::new(true, Value::Null).await;
    let (_, client) = lab
        .register(
            json!({"redirect_uris": [REDIRECT], "token_endpoint_auth_methods_supported": ["none"]}),
        )
        .await;
    assert_eq!(client["token_endpoint_auth_method"], "none");
    assert!(client.get("client_secret").is_none());
    let id = client["client_id"].as_str().unwrap().to_owned();

    let denied = lab.authorize(&id, "deny", COOKIE).await;
    assert_eq!(param(&denied, "error").as_deref(), Some("access_denied"));
    assert!(param(&denied, "code").is_none());
    assert_eq!(
        lab.authorize(&id, "approve", OTHER_COOKIE).await,
        "status:400",
        "consent is bound to its session"
    );
    assert!(lab
        .store
        .mcp_connections(&lab.owner, super::now_ms())
        .await
        .unwrap()
        .is_empty());

    for (query, reason) in [
        (format!("response_type=code&client_id=mcp_unknown&redirect_uri={}&code_challenge={}&code_challenge_method=S256", enc(REDIRECT), "a".repeat(43)), "Unknown client_id"),
        (format!("response_type=code&client_id={id}&redirect_uri={}&code_challenge={}&code_challenge_method=S256", enc("https://chatgpt.com/other"), "a".repeat(43)), "not registered"),
        (format!("response_type=code&client_id={id}&redirect_uri={}&code_challenge={}&code_challenge_method=plain", enc(REDIRECT), "a".repeat(43)), "PKCE"),
        (format!("response_type=code&client_id={id}&redirect_uri={}&code_challenge={}&code_challenge_method=S256&resource={}", enc(REDIRECT), "a".repeat(43), enc("https://other.example.test/mcp")), "Unknown resource"),
    ] {
        let (status, _, text) = lab.call("GET", &format!("{}?{query}", super::CONSENT), Some(COOKIE), None, None).await;
        assert_eq!(status, 400, "{reason}");
        assert!(text.contains(reason), "{text}");
    }
    // A public client must not send a secret.
    let location = lab.authorize(&id, "approve", COOKIE).await;
    let code = param(&location, "code").unwrap();
    let form = format!("grant_type=authorization_code&client_id={id}&client_secret=x&code={}&redirect_uri={}&code_verifier={VERIFIER}", enc(&code), enc(REDIRECT));
    let (status, _) = lab.token(&form, None).await;
    assert_eq!(status, 401);
    let (status, body) = lab.token("grant_type=password&client_id=x", None).await;
    assert_eq!(
        (status, body["error"].as_str()),
        (401, Some("invalid_client"))
    );
    lab.finish().await;
}

#[tokio::test]
async fn metadata_document_clients_are_public_pkce_clients() {
    let document = json!({"client_id": DOC, "client_name": "Fixture document client",
        "redirect_uris": [REDIRECT, "https://evil.example.test/cb"],
        "token_endpoint_auth_methods_supported": ["none", "private_key_jwt"],
        "token_endpoint_auth_method": "private_key_jwt"});
    let lab = Lab::new(true, document).await;
    let location = lab.authorize(DOC, "approve", COOKIE).await;
    let code = param(&location, "code").unwrap();
    let form = format!("grant_type=authorization_code&client_id={}&code={}&redirect_uri={}&code_verifier={VERIFIER}", enc(DOC), enc(&code), enc(REDIRECT));
    let (status, body) = lab.token(&form, None).await;
    assert_eq!(status, 200, "{body}");
    let connections = lab
        .store
        .mcp_connections(&lab.owner, super::now_ms())
        .await
        .unwrap();
    assert_eq!(connections[0].agent_id, oauth::agent_id_for_client(DOC));
    assert!(connections[0].agent_id.starts_with("mcpdoc_"));
    lab.finish().await;

    let lab = Lab::new(
        true,
        json!({"client_id": DOC, "client_name": "Fixture", "redirect_uris": [REDIRECT],
        "token_endpoint_auth_methods_supported": ["private_key_jwt"]}),
    )
    .await;
    let query = format!("response_type=code&client_id={}&redirect_uri={}&code_challenge={}&code_challenge_method=S256", enc(DOC), enc(REDIRECT), "a".repeat(43));
    let (status, _, text) = lab
        .call(
            "GET",
            &format!("{}?{query}", super::CONSENT),
            Some(COOKIE),
            None,
            None,
        )
        .await;
    assert_eq!(status, 400);
    assert!(text.contains("client_metadata_auth_method"));
    lab.finish().await;
}

#[test]
fn metadata_fetches_reach_public_addresses_only() {
    for private in [
        "127.0.0.1",
        "10.1.2.3",
        "172.16.0.1",
        "192.168.1.1",
        "169.254.1.1",
        "100.64.0.1",
        "0.0.0.0",
        "::",
        "::1",
        "::ffff:93.184.216.34",
        "64:ff9b::a00:1",
        "64:ff9b:1::1",
        "100::1",
        "100:0:0:1::1",
        "2001::1",
        "2001:2::1",
        "2001:10::1",
        "2001:db8::1",
        "2002::1",
        "3fff:fff::1",
        "5f00::1",
        "fc00::1",
        "fd00::1",
        "fe80::1",
        "ff02::1",
    ] {
        assert!(!public_address(private.parse().unwrap()), "{private}");
    }
    for public in ["93.184.216.34", "2606:4700::1111"] {
        assert!(public_address(public.parse().unwrap()), "{public}");
    }
}

#[test]
fn pkce_verifier_syntax() {
    assert!(super::valid_verifier(&format!("{}-._~", "A".repeat(39))));
    assert!(super::valid_verifier(&"z".repeat(128)));
    for verifier in [
        "a".repeat(42),
        "a".repeat(129),
        format!("{} ", "a".repeat(43)),
        format!("{}=", "a".repeat(43)),
        format!("{}é", "a".repeat(43)),
    ] {
        assert!(!super::valid_verifier(&verifier));
    }
}

#[test]
fn redirect_rules_follow_v1() {
    let config = Config {
        public_origin: None,
        redirect_hosts: vec!["chatgpt.com".into()],
        allow_loopback: false,
        file_hosts: crate::mcp_oauth::default_file_hosts(),
        connector_files_socket: None,
        whatsapp_account_id: None,
        whatsapp_ref_key: None,
        german_whatsapp: None,
    };
    assert!(super::redirect_allowed("https://chatgpt.com/cb", &config));
    assert!(super::redirect_allowed(
        "https://eu.chatgpt.com/cb",
        &config
    ));
    for refused in [
        " https://chatgpt.com/cb",
        "https://chatgpt.com/cb ",
        "http://chatgpt.com/cb",
        "https://chatgpt.com.evil.test/cb",
        "https://chatgpt.com/cb#x",
        "https://u@chatgpt.com/cb",
        "http://127.0.0.1:9/cb",
    ] {
        assert!(!super::redirect_allowed(refused, &config), "{refused}");
    }
    let loopback = Config {
        allow_loopback: true,
        ..config
    };
    assert!(super::redirect_matches(
        "http://127.0.0.1/cb",
        "http://127.0.0.1:43210/cb",
        &loopback
    ));
    assert!(!super::redirect_matches(
        "http://127.0.0.1/cb",
        "http://127.0.0.1:43210/other",
        &loopback
    ));
    assert_eq!(
        super::negotiate_auth_method(
            Some(&vec![json!("none"), json!("private_key_jwt")]),
            "private_key_jwt",
            &super::SUPPORTED_AUTH
        )
        .as_deref(),
        Some("none")
    );
    assert_eq!(
        super::negotiate_auth_method(None, "", &super::SUPPORTED_AUTH).as_deref(),
        Some("none")
    );
}

/// The Host handoff contract (Metastatebio/orkestr-personal
/// host/caddy/staged/v1-public-ui-switch/): export_v1_mcp_oauth.py writes
/// these two handoffs from a synthetic V1 home, the second one being the
/// runbook's repeat (a later export with --no-journal after V1 rotated grant_a
/// and revoked grant_b), and mcp_oauth_config.py writes the config file. The
/// Host tests pin the same digests, so a change on either side fails that
/// side's CI.
const V1_HANDOFF: &str = include_str!("v1-handoff.json");
const V1_HANDOFF_SHA256: &str = "43a8e15daa0883aa50006f0527a3e663acf9300739ed0171856773528d55edee";
const V1_HANDOFF_REPEAT: &str = include_str!("v1-handoff-repeat.json");
const V1_HANDOFF_REPEAT_SHA256: &str =
    "ba8bb349ecae7ed45d579338ac37a89bf36e848854a2c6a7b4c3564d55a15dcd";
const PUBLIC_ORIGINS: &str = include_str!("public-origins.json");
const PUBLIC_ORIGINS_SHA256: &str =
    "932eefe8ed6a86397932064d1b59501416a5cf3919651f55e8b8aa1fa5274711";
const HOST_CONFIG: &str = include_str!("mcp-oauth-config.json");
const HOST_CONFIG_SHA256: &str = "42017ccebe39bb1de2e633df93449fcba06db8ea645f979ebbc9990a2d493511";

#[test]
fn host_contract_files_match_their_pinned_digests() {
    for (name, text, digest) in [
        ("v1-handoff.json", V1_HANDOFF, V1_HANDOFF_SHA256),
        (
            "v1-handoff-repeat.json",
            V1_HANDOFF_REPEAT,
            V1_HANDOFF_REPEAT_SHA256,
        ),
        ("public-origins.json", PUBLIC_ORIGINS, PUBLIC_ORIGINS_SHA256),
        ("mcp-oauth-config.json", HOST_CONFIG, HOST_CONFIG_SHA256),
    ] {
        assert_eq!(oauth::secret_hash(text), digest, "{name} drifted");
    }
}

/// A fresh Core database with one owner, for the operator import.
async fn import_database(label: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let root = std::env::temp_dir().join(format!("{label}-{}", Uuid::new_v4()));
    std::fs::create_dir(&root).unwrap();
    let database = root.join("core.sqlite3");
    let store = Store::open(&database).await.unwrap();
    store.setup("synthetic", "hash").await.unwrap();
    store.close().await;
    (root, database)
}

async fn read_only(database: &std::path::Path) -> sqlx::SqliteConnection {
    use sqlx::{sqlite::SqliteConnectOptions, Connection, SqliteConnection};
    SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(database)
            .read_only(true),
    )
    .await
    .unwrap()
}

/// Every imported token row, keyed by the first two hex digits of its hash.
async fn imported_tokens(database: &std::path::Path) -> std::collections::BTreeMap<String, Value> {
    use sqlx::Row;
    let mut db = read_only(database).await;
    let rows = sqlx::query(
        "SELECT token_hash, kind, status, origin, scopes, expires_at_ms, grant_id FROM mcp_oauth_tokens
          WHERE origin = 'v1_import'",
    )
    .fetch_all(&mut db)
    .await
    .unwrap();
    rows.iter()
        .map(|row| {
            let hash: String = row.get("token_hash");
            let scopes: String = row.get("scopes");
            (
                hash[..2].to_owned(),
                json!({
                    "kind": row.get::<String, _>("kind"),
                    "status": row.get::<String, _>("status"),
                    "origin": row.get::<String, _>("origin"),
                    "scopes": serde_json::from_str::<Value>(&scopes).unwrap(),
                    "expires_at_ms": row.get::<i64, _>("expires_at_ms"),
                    "grant_id": row.get::<String, _>("grant_id"),
                }),
            )
        })
        .collect()
}

/// Every grant row, as JSON values.
async fn imported_grants(database: &std::path::Path) -> Vec<Value> {
    use sqlx::Row;
    let mut db = read_only(database).await;
    let rows = sqlx::query(
        "SELECT grant_id, observe, reply, message, files, whatsapp_read, origin, expires_at_ms,
                revoked_at_ms IS NOT NULL AS revoked
           FROM delegated_agent_grants ORDER BY grant_id",
    )
    .fetch_all(&mut db)
    .await
    .unwrap();
    let parsed = |row: &sqlx::sqlite::SqliteRow, column: &str| {
        serde_json::from_str::<Value>(&row.get::<String, _>(column)).unwrap()
    };
    rows.iter()
        .map(|row| {
            json!({
                "grant_id": row.get::<String, _>("grant_id"),
                "observe": parsed(row, "observe"),
                "reply": parsed(row, "reply"),
                "message": parsed(row, "message"),
                "files": parsed(row, "files"),
                "whatsapp_read": parsed(row, "whatsapp_read"),
                "origin": row.get::<String, _>("origin"),
                "expires_at_ms": row.get::<i64, _>("expires_at_ms"),
                "revoked": row.get::<bool, _>("revoked"),
            })
        })
        .collect()
}

/// What a client's first renewal on Core leaves under a grant.
async fn use_on_core(database: &std::path::Path, grants: &[(&str, &str)]) {
    let store = Store::open(database).await.unwrap();
    let read = ["threads:read".to_owned()];
    for (client, grant) in grants {
        store
            .mcp_issue_tokens(
                client,
                grant,
                "https://app.example.test/mcp",
                &read,
                super::now_ms(),
            )
            .await
            .unwrap();
    }
    store.close().await;
}
const USED: [(&str, &str); 2] = [(DOC, "grant_a"), ("dcr_fixture", "grant_b")];

async fn token_statuses(database: &std::path::Path) -> Vec<(String, String)> {
    imported_tokens(database)
        .await
        .into_iter()
        .map(|(prefix, row)| (prefix, row["status"].as_str().unwrap().to_owned()))
        .collect()
}

fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items
        .iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect()
}

const REPORT_FIELDS: [&str; 13] = [
    "clients",
    "grants",
    "tokens",
    "kept_tokens",
    "withheld_tokens",
    "skipped_grants",
    "skipped_tokens",
    "updated_grants",
    "refused_grants",
    "core_grants",
    "superseded_tokens",
    "revoked_grants",
    "journal_changes",
];

/// The operator line with the given counts and every other count 0.
fn report(values: &[(&str, u32)]) -> String {
    assert!(values
        .iter()
        .all(|(field, _)| REPORT_FIELDS.contains(field)));
    REPORT_FIELDS
        .iter()
        .map(|field| {
            let value = values
                .iter()
                .find(|(name, _)| name == field)
                .map_or(0, |(_, v)| *v);
            format!("{field}={value}")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn ms(stamp: &str) -> i64 {
    stamp.parse::<jiff::Timestamp>().unwrap().as_millisecond()
}

#[tokio::test]
async fn operator_import_keeps_the_handoff_scopes_permissions_and_expiry() {
    let (root, database) = import_database("mcp-oauth-handoff").await;
    let line = super::import_v1(&database, V1_HANDOFF.as_bytes())
        .await
        .unwrap();
    assert_eq!(
        line,
        report(&[
            ("clients", 1),
            ("grants", 2),
            ("tokens", 4),
            ("skipped_grants", 2),
            ("skipped_tokens", 1),
            ("journal_changes", 3),
        ])
    );
    // The same export again changes nothing.
    let again = super::import_v1(&database, V1_HANDOFF.as_bytes())
        .await
        .unwrap();
    assert_eq!(
        again,
        report(&[
            ("kept_tokens", 4),
            ("skipped_grants", 2),
            ("skipped_tokens", 1)
        ])
    );
    let handoff: Value = serde_json::from_str(V1_HANDOFF).unwrap();
    let grant_expiry = ms("2098-01-01T00:00:00.000Z");
    assert_eq!(
        imported_grants(&database).await,
        vec![
            // V1 at 72c39041 treats a missing `files` as all files.
            json!({"grant_id": "grant_a", "observe": "all", "reply": "all", "message": "all",
                   "files": "all", "whatsapp_read": handoff["grants"][0]["whatsappRead"],
                   "origin": "v1_import", "expires_at_ms": grant_expiry, "revoked": false}),
            json!({"grant_id": "grant_b", "observe": ["thread-fixture"], "reply": "all", "message": [],
                   "files": ["thread-fixture"], "whatsapp_read": [],
                   "origin": "v1_import", "expires_at_ms": grant_expiry, "revoked": false}),
        ]
    );
    let tokens = imported_tokens(&database).await;
    let all = json!(["threads:read", "threads:comment", "threads:message"]);
    let access_expiry = ms("2097-01-01T00:00:00.000Z");
    // Refresh tokens outliving their grant are capped at its expiry; scopes are kept as handed over.
    let expected = [
        ("c1", "refresh", all.clone(), grant_expiry, "grant_a"),
        (
            "d2",
            "access",
            json!(["threads:read", "threads:comment"]),
            access_expiry,
            "grant_a",
        ),
        ("b5", "refresh", all.clone(), grant_expiry, "grant_b"),
        ("b6", "access", all, access_expiry, "grant_b"),
    ];
    assert_eq!(tokens.len(), expected.len());
    for (prefix, kind, scopes, expires, grant) in expected {
        let handed = handoff["oauth"]["tokens"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["hash"].as_str().unwrap().starts_with(prefix))
            .unwrap();
        assert_eq!(handed["scopes"], scopes, "{prefix}");
        assert_eq!(
            tokens[prefix],
            json!({"kind": kind, "status": "active", "origin": "v1_import", "scopes": scopes,
                   "expires_at_ms": expires, "grant_id": grant}),
            "{prefix}"
        );
    }
    let store = Store::open(&database).await.unwrap();
    let owner = store.mcp_single_owner().await.unwrap().unwrap();
    let page = store.mcp_bridge_journal(&owner, "", 100).await.unwrap();
    let journal = &handoff["journal"];
    assert_eq!(
        page.current_cursor,
        format!(
            "{}:{}",
            journal["epoch"].as_str().unwrap(),
            journal["current"]
        )
    );
    assert_eq!(page.events.len(), 3);
    store.close().await;
    let _ = std::fs::remove_dir_all(&root);
}

/// The runbook's repeat: after an aborted cut V1 rotated grant_a (c1 -> f4,
/// d2 -> f5) and the owner revoked grant_b; the repeat export has no journal.
/// Nothing V1 spent or revoked may stay usable on Core. Core had used both.
#[tokio::test]
async fn operator_import_repeat_without_journal_retires_what_v1_spent_or_revoked() {
    let (root, database) = import_database("mcp-oauth-repeat").await;
    super::import_v1(&database, V1_HANDOFF.as_bytes())
        .await
        .unwrap();
    use_on_core(&database, &USED).await;
    let repeat: Value = serde_json::from_str(V1_HANDOFF_REPEAT).unwrap();
    assert!(repeat["journal"].is_null());
    let line = super::import_v1(&database, V1_HANDOFF_REPEAT.as_bytes())
        .await
        .unwrap();
    assert_eq!(
        line,
        report(&[
            ("tokens", 2),
            ("skipped_grants", 2),
            ("skipped_tokens", 1),
            ("superseded_tokens", 2),
            ("revoked_grants", 1),
        ])
    );
    assert_eq!(
        token_statuses(&database).await,
        pairs(&[
            ("b5", "revoked"),
            ("b6", "revoked"),
            ("c1", "spent"),
            ("d2", "revoked"),
            ("f4", "active"),
            ("f5", "active"),
        ])
    );
    let revoked: Vec<(Value, Value)> = imported_grants(&database)
        .await
        .into_iter()
        .map(|grant| (grant["grant_id"].clone(), grant["revoked"].clone()))
        .collect();
    assert_eq!(
        revoked,
        vec![
            (json!("grant_a"), json!(false)),
            (json!("grant_b"), json!(true))
        ]
    );
    // A later repeat imports V1's next rotation as live: a spent (not revoked)
    // refresh token does not mark the family revoked for new rows.
    let third = V1_HANDOFF_REPEAT
        .replace(&"f4".repeat(32), &"a7".repeat(32))
        .replace(&"f5".repeat(32), &"a8".repeat(32));
    let line = super::import_v1(&database, third.as_bytes()).await.unwrap();
    assert_eq!(
        line,
        report(&[
            ("tokens", 2),
            ("skipped_grants", 2),
            ("skipped_tokens", 1),
            ("superseded_tokens", 2),
        ])
    );
    assert_eq!(
        token_statuses(&database).await,
        pairs(&[
            ("a7", "active"),
            ("a8", "active"),
            ("b5", "revoked"),
            ("b6", "revoked"),
            ("c1", "spent"),
            ("d2", "revoked"),
            ("f4", "spent"),
            ("f5", "revoked"),
        ])
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// A copy that nothing on Core used becomes V1's current state, wider
/// permissions included; what V1 dropped leaves no row behind.
#[tokio::test]
async fn operator_import_repeat_replaces_an_unused_copy() {
    let (root, database) = import_database("mcp-oauth-unused").await;
    super::import_v1(&database, V1_HANDOFF.as_bytes())
        .await
        .unwrap();
    let mut repeat: Value = serde_json::from_str(V1_HANDOFF_REPEAT).unwrap();
    let line = super::import_v1(&database, repeat.to_string().as_bytes())
        .await
        .unwrap();
    assert_eq!(
        line,
        report(&[
            ("tokens", 2),
            ("skipped_grants", 2),
            ("skipped_tokens", 1),
            ("superseded_tokens", 2),
            ("revoked_grants", 1),
        ])
    );
    let current = pairs(&[("f4", "active"), ("f5", "active")]);
    assert_eq!(token_statuses(&database).await, current);
    let grants = imported_grants(&database).await;
    assert_eq!(grants.len(), 1);
    assert_eq!(grants[0]["grant_id"], "grant_a");

    // The first input again: grant_b comes back as V1 hands it over.
    let mut first: Value = serde_json::from_str(V1_HANDOFF).unwrap();
    super::import_v1(&database, first.to_string().as_bytes())
        .await
        .unwrap();
    assert_eq!(imported_grants(&database).await.len(), 2);
    first["grants"][1]["observe"] = json!("all");
    let line = super::import_v1(&database, first.to_string().as_bytes())
        .await
        .unwrap();
    assert_eq!(
        line,
        report(&[
            ("kept_tokens", 4),
            ("skipped_grants", 2),
            ("skipped_tokens", 1),
            ("updated_grants", 1),
        ])
    );
    assert_eq!(imported_grants(&database).await[1]["observe"], "all");

    // The owner's Disconnect on Core outlives a repeat.
    let store = Store::open(&database).await.unwrap();
    let owner = store.mcp_single_owner().await.unwrap().unwrap();
    assert!(store
        .mcp_revoke_connection(&owner, "grant_a", super::now_ms())
        .await
        .unwrap());
    store.close().await;
    repeat["grants"][0]["reply"] = json!("all");
    super::import_v1(&database, repeat.to_string().as_bytes())
        .await
        .unwrap();
    let grants = imported_grants(&database).await;
    assert_eq!((grants.len(), &grants[0]["revoked"]), (1, &json!(true)));
    assert!(token_statuses(&database)
        .await
        .iter()
        .all(|(_, status)| status == "revoked"));
    let _ = std::fs::remove_dir_all(&root);
}

/// Beside a running Core: the import waits for one busy writer only within its
/// limit, copies nothing, and leaves neither rows nor a lock when it is late.
#[tokio::test]
async fn operator_import_gives_up_before_a_core_writer_would() {
    use sqlx::{sqlite::SqliteConnectOptions, Connection, Executor, SqliteConnection};
    let (root, database) = import_database("mcp-oauth-overdue").await;
    let options = SqliteConnectOptions::new()
        .filename(&database)
        .busy_timeout(std::time::Duration::from_secs(5));
    let mut core = SqliteConnection::connect_with(&options).await.unwrap();
    core.execute("BEGIN IMMEDIATE").await.unwrap();
    let limit = std::time::Duration::from_millis(200);
    let late = super::import_v1_within(&database, V1_HANDOFF.as_bytes(), limit).await;
    assert_eq!(late.unwrap_err(), "mcp_oauth_import_overdue");
    core.execute("COMMIT").await.unwrap();
    // In the middle of its own transaction: these rows alone take longer.
    let mut long: Value = serde_json::from_str(V1_HANDOFF).unwrap();
    let changes: Vec<Value> = (1..=10_000)
        .map(|cursor| {
            json!({"cursor": cursor, "threadId": "thread-fixture", "messageId": format!("m-{cursor}"),
                   "type": "message.created", "originAgentId": null})
        })
        .collect();
    long["journal"] = json!({"epoch": oauth::secret_hash("fixture-long-journal"),
        "after": 0, "current": 10_000, "changes": changes});
    let late = super::import_v1_within(&database, long.to_string().as_bytes(), limit).await;
    let given_up = std::time::Instant::now();
    assert_eq!(late.unwrap_err(), "mcp_oauth_import_overdue");
    core.execute("BEGIN IMMEDIATE").await.unwrap();
    core.execute("COMMIT").await.unwrap();
    assert!(given_up.elapsed() < std::time::Duration::from_secs(1));
    let journal: i64 = sqlx::query_scalar("SELECT count(*) FROM mcp_bridge_changes")
        .fetch_one(&mut core)
        .await
        .unwrap();
    assert_eq!(journal, 0);
    assert!(imported_grants(&database).await.is_empty());
    super::import_v1(&database, V1_HANDOFF.as_bytes())
        .await
        .unwrap();
    assert_eq!(imported_grants(&database).await.len(), 2);
    let _ = std::fs::remove_dir_all(&root);
}

/// The repeat after the owner reconnected on V1: V1 keeps grant_a's id with a
/// new expiry. That grant takes the new expiry, its tokens are capped at it,
/// and the tokens V1 rotated are still retired.
#[tokio::test]
async fn operator_import_repeat_with_a_changed_grant_expiry_still_retires_rotated_tokens() {
    let (root, database) = import_database("mcp-oauth-expiry").await;
    super::import_v1(&database, V1_HANDOFF.as_bytes())
        .await
        .unwrap();
    use_on_core(&database, &USED).await;
    let mut repeat: Value = serde_json::from_str(V1_HANDOFF_REPEAT).unwrap();
    assert_eq!(repeat["grants"][0]["id"], "grant_a");
    repeat["grants"][0]["expiresAt"] = json!("2098-06-01T00:00:00.000Z");
    let line = super::import_v1(&database, repeat.to_string().as_bytes())
        .await
        .unwrap();
    assert_eq!(
        line,
        report(&[
            ("tokens", 2),
            ("skipped_grants", 2),
            ("skipped_tokens", 1),
            ("updated_grants", 1),
            ("superseded_tokens", 2),
            ("revoked_grants", 1),
        ])
    );
    assert_eq!(
        token_statuses(&database).await,
        pairs(&[
            ("b5", "revoked"),
            ("b6", "revoked"),
            ("c1", "spent"),
            ("d2", "revoked"),
            ("f4", "active"),
            ("f5", "active"),
        ])
    );
    let longer = ms("2098-06-01T00:00:00.000Z");
    let grants = imported_grants(&database).await;
    assert_eq!(grants[0]["expires_at_ms"], longer);
    let tokens = imported_tokens(&database).await;
    assert_eq!(tokens["f4"]["expires_at_ms"], longer);
    assert_eq!(
        tokens["f5"]["expires_at_ms"],
        ms("2097-01-01T00:00:00.000Z")
    );
    // A shorter expiry caps the tokens Core already holds.
    let shorter = ms("2097-06-01T00:00:00.000Z");
    repeat["grants"][0]["expiresAt"] = json!("2097-06-01T00:00:00.000Z");
    let line = super::import_v1(&database, repeat.to_string().as_bytes())
        .await
        .unwrap();
    assert_eq!(
        line,
        report(&[
            ("kept_tokens", 2),
            ("skipped_grants", 2),
            ("skipped_tokens", 1),
            ("updated_grants", 1),
        ])
    );
    let tokens = imported_tokens(&database).await;
    assert_eq!(tokens["f4"]["expires_at_ms"], shorter);
    assert_eq!(
        tokens["f5"]["expires_at_ms"],
        ms("2097-01-01T00:00:00.000Z")
    );
    assert_eq!(tokens["c1"]["status"], "spent");
    let _ = std::fs::remove_dir_all(&root);
}

/// A grant Core used and V1 now hands over with wider permissions is refused on its own: its
/// imported copy is revoked and its tokens are withheld, while the other
/// grants are still imported and retired. A narrower grant is accepted.
#[tokio::test]
async fn operator_import_refuses_only_a_widened_grant() {
    let (root, database) = import_database("mcp-oauth-widened").await;
    super::import_v1(&database, V1_HANDOFF.as_bytes())
        .await
        .unwrap();
    use_on_core(&database, &USED).await;
    let rotated = V1_HANDOFF
        .replace(&"c1".repeat(32), &"f4".repeat(32))
        .replace(&"d2".repeat(32), &"f5".repeat(32));
    let mut widened: Value = serde_json::from_str(&rotated).unwrap();
    widened["journal"] = Value::Null;
    assert_eq!(widened["grants"][1]["id"], "grant_b");
    widened["grants"][1]["observe"] = json!("all");
    let line = super::import_v1(&database, widened.to_string().as_bytes())
        .await
        .unwrap();
    assert_eq!(
        line,
        report(&[
            ("tokens", 2),
            ("withheld_tokens", 2),
            ("skipped_grants", 2),
            ("skipped_tokens", 1),
            ("refused_grants", 1),
            ("superseded_tokens", 2),
            ("revoked_grants", 1),
        ])
    );
    assert_eq!(
        token_statuses(&database).await,
        pairs(&[
            ("b5", "revoked"),
            ("b6", "revoked"),
            ("c1", "spent"),
            ("d2", "revoked"),
            ("f4", "active"),
            ("f5", "active"),
        ])
    );
    let grants = imported_grants(&database).await;
    assert_eq!(grants[1]["revoked"], true);
    assert_eq!(grants[1]["observe"], json!(["thread-fixture"]));

    let (narrow_root, narrow) = import_database("mcp-oauth-narrowed").await;
    super::import_v1(&narrow, V1_HANDOFF.as_bytes())
        .await
        .unwrap();
    let mut narrowed: Value = serde_json::from_str(V1_HANDOFF).unwrap();
    narrowed["grants"][1]["reply"] = json!(["thread-fixture"]);
    narrowed["grants"][0]["whatsappRead"] = json!(["orkestr"]);
    let line = super::import_v1(&narrow, narrowed.to_string().as_bytes())
        .await
        .unwrap();
    assert_eq!(
        line,
        report(&[
            ("kept_tokens", 4),
            ("skipped_grants", 2),
            ("skipped_tokens", 1),
            ("updated_grants", 2),
        ])
    );
    let grants = imported_grants(&narrow).await;
    assert_eq!(grants[0]["whatsapp_read"], json!(["orkestr"]));
    assert_eq!(grants[1]["reply"], json!(["thread-fixture"]));
    assert_eq!(grants[1]["revoked"], false);
    assert_eq!(imported_tokens(&narrow).await["b5"]["status"], "active");
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&narrow_root);
}

/// After the owner reconnected on Core, the grant is Core's: the repeat keeps
/// it, withholds V1's copy and its tokens, and retires the imported tokens
/// left under it, also when V1 no longer hands that grant over at all.
#[tokio::test]
async fn operator_import_keeps_a_core_consent_and_retires_imported_tokens_under_it() {
    use sqlx::{sqlite::SqliteConnectOptions, Connection, SqliteConnection};
    for drop_from_v1 in [false, true] {
        let (root, database) = import_database("mcp-oauth-consent").await;
        super::import_v1(&database, V1_HANDOFF.as_bytes())
            .await
            .unwrap();
        use_on_core(&database, &USED).await;
        // What mcp_upsert_grant leaves after a Core consent for the same client.
        let mut db =
            SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&database))
                .await
                .unwrap();
        sqlx::query(
            "UPDATE delegated_agent_grants SET origin = 'consent', expires_at_ms = ? WHERE grant_id = 'grant_a'",
        )
        .bind(ms("2099-06-01T00:00:00.000Z"))
        .execute(&mut db)
        .await
        .unwrap();
        db.close().await.unwrap();
        let mut repeat: Value = serde_json::from_str(V1_HANDOFF_REPEAT).unwrap();
        if drop_from_v1 {
            repeat["grants"].as_array_mut().unwrap().remove(0);
            repeat["oauth"]["tokens"]
                .as_array_mut()
                .unwrap()
                .retain(|token| token["grantId"] != "grant_a");
        }
        let line = super::import_v1(&database, repeat.to_string().as_bytes())
            .await
            .unwrap();
        let withheld = if drop_from_v1 { 0 } else { 2 };
        assert_eq!(
            line,
            report(&[
                ("withheld_tokens", withheld),
                ("skipped_grants", 2),
                ("skipped_tokens", 1),
                ("core_grants", u32::from(!drop_from_v1)),
                ("superseded_tokens", 2),
                ("revoked_grants", 1),
            ]),
            "drop_from_v1={drop_from_v1}"
        );
        assert_eq!(
            token_statuses(&database).await,
            pairs(&[
                ("b5", "revoked"),
                ("b6", "revoked"),
                ("c1", "spent"),
                ("d2", "revoked"),
            ])
        );
        let grants = imported_grants(&database).await;
        assert_eq!(
            (grants[0]["origin"].clone(), grants[0]["revoked"].clone()),
            (json!("consent"), json!(false))
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// Fail-safe: when V1 no longer hands a grant over, the tokens Core issued
/// under it are revoked too; under a grant still handed over they are kept.
#[tokio::test]
async fn operator_import_revokes_core_issued_tokens_only_under_a_dropped_grant() {
    let (root, database) = import_database("mcp-oauth-issued").await;
    super::import_v1(&database, V1_HANDOFF.as_bytes())
        .await
        .unwrap();
    use_on_core(&database, &USED).await;
    super::import_v1(&database, V1_HANDOFF_REPEAT.as_bytes())
        .await
        .unwrap();
    let mut db = read_only(&database).await;
    let issued: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT grant_id, kind, status FROM mcp_oauth_tokens WHERE origin = 'issued' ORDER BY grant_id, kind",
    )
    .fetch_all(&mut db)
    .await
    .unwrap();
    let expected = [
        ("grant_a", "access", "active"),
        ("grant_a", "refresh", "active"),
        ("grant_b", "access", "revoked"),
        ("grant_b", "refresh", "revoked"),
    ];
    assert_eq!(
        issued,
        expected
            .iter()
            .map(|(g, k, s)| (g.to_string(), k.to_string(), s.to_string()))
            .collect::<Vec<_>>()
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn operator_import_refuses_unknown_fields_inside_records() {
    let (root, database) = import_database("mcp-oauth-strict").await;
    let handoff: Value = serde_json::from_str(V1_HANDOFF).unwrap();
    type Change = fn(&mut Value);
    let cases: [(&str, Change); 5] = [
        ("token revokedAt", |h| {
            h["oauth"]["tokens"][0]["revokedAt"] = json!("2026-12-21T00:00:00.000Z")
        }),
        ("grant deniedThreads", |h| {
            h["grants"][0]["deniedThreads"] = json!(["thread-fixture"])
        }),
        ("client secretPlain", |h| {
            h["oauth"]["clients"][0]["secretPlain"] = json!("synthetic")
        }),
        ("oauth codes", |h| h["oauth"]["codes"] = json!([])),
        ("skipped grant extra", |h| {
            h["grants"][2]["label"] = json!("expired")
        }),
    ];
    for (name, change) in cases {
        let mut input = handoff.clone();
        change(&mut input);
        assert_eq!(
            super::import_v1(&database, input.to_string().as_bytes())
                .await
                .unwrap_err(),
            "mcp_oauth_import_input",
            "{name}"
        );
    }
    // Nothing was written by the refused inputs.
    assert!(imported_tokens(&database).await.is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

/// Host mcp_oauth_config.py validates `public_origin` with the cases in
/// public-origins.json and never accepts one Core refuses; Core's own rule
/// must give the `core` answer for every case.
#[test]
fn host_public_origin_cases_match_core() {
    let cases: Vec<Value> = serde_json::from_str(PUBLIC_ORIGINS).unwrap();
    assert!(cases.len() > 20);
    for case in cases {
        let value = case["value"].as_str().unwrap();
        let core = case["core"].as_bool().unwrap();
        assert_eq!(super::valid_public_origin(value), core, "{value:?}");
        assert!(core || !case["host"].as_bool().unwrap(), "{value:?}");
    }
}

/// Core turns on with the file Host mcp_oauth_config.py writes.
#[test]
fn host_generated_config_turns_mcp_oauth_on() {
    let home = std::env::temp_dir().join(format!("mcp-oauth-config-{}", Uuid::new_v4()));
    std::fs::create_dir(&home).unwrap();
    std::fs::write(home.join(super::CONFIG_FILE), HOST_CONFIG).unwrap();
    assert_eq!(super::Slot::load(&home).status(), "on");
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test]
async fn operator_import_reads_one_json_object_and_prints_counts() {
    let root = std::env::temp_dir().join(format!("mcp-oauth-import-{}", Uuid::new_v4()));
    std::fs::create_dir(&root).unwrap();
    let database = root.join("core.sqlite3");
    let store = Store::open(&database).await.unwrap();
    store.setup("synthetic", "hash").await.unwrap();
    store.close().await;
    let hash = oauth::secret_hash("mrt_fixture");
    let mut input = json!({
        "oauth": {"clients": [], "tokens": [{
            "clientId": "mcp_fixture", "userId": "v1-owner", "grantId": "grant_mcp_fixture",
            "resource": "http://localhost/mcp", "scopes": ["threads:read"], "kind": "refresh",
            "hash": hash, "expiresAt": "2099-01-01T00:00:00.000Z"}]},
        "grants": [{"id": "grant_mcp_fixture", "enabled": true, "ownerUserId": "v1-owner",
            "agentId": "mcp_fixture", "clientId": "mcp_fixture", "agentName": "Fixture",
            "issuer": "orkestr", "authMethod": "orkestr-oauth", "observe": "all", "reply": "all",
            "message": "all", "createdAt": "2026-12-01T00:00:00.000Z", "expiresAt": "2099-01-01T00:00:00.000Z"}],
        "v1_owner": "v1-owner",
        "resource": "http://localhost/mcp",
        "journal": {"epoch": oauth::secret_hash("fixture-journal-epoch"),
            "after": 4, "current": 5, "changes": [
            {"cursor": 5, "threadId": "thread-a", "messageId": "message-a",
             "type": "message.deleted", "originAgentId": "mcp_fixture"}]},
    });
    let mut malformed = input["grants"][0].clone();
    malformed["files"] = json!({"fixture-restricted-data": "ignored"});
    let mut batch = input.clone();
    batch["grants"]
        .as_array_mut()
        .unwrap()
        .extend([malformed.clone(), malformed]);
    assert_eq!(
        super::import_v1(&database, batch.to_string().as_bytes())
            .await
            .unwrap_err(),
        "mcp_oauth_import_refused: invalid_file_policies=2"
    );
    input["grants"][0]["files"] = json!(["thread-b", "thread-a", "thread-b"]);
    let line = super::import_v1(&database, input.to_string().as_bytes())
        .await
        .unwrap();
    assert_eq!(
        line,
        report(&[("grants", 1), ("tokens", 1), ("journal_changes", 1)])
    );
    assert!(!line.contains(&hash));
    assert_eq!(
        super::import_v1(&database, b"{\"oauth\": {}}")
            .await
            .unwrap_err(),
        "mcp_oauth_import_input"
    );
    let _ = std::fs::remove_dir_all(&root);
}
