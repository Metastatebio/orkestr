//! Isolated callback tests through the canonical router and guard: a synthetic Core owner,
//! a fake Google and a fake vault (plus one synthetic OpenBao for the vault adapter). No
//! network, no real account, synthetic values only; every answer is checked for them.
use super::config::{tests::file, Config, SecretRef};
use super::grants::{BaoGrants, GrantVault, GrantWrite, VaultFailure};
use super::provider::{
    synthetic_id_token, BoxFuture, Exchange, Provider, ProviderError, Secret, SecretSource, Tokens,
};
use super::GoogleConnect;
use crate::AppState;
use axum::{body::Body, http::Request, Router};
use orkestr_v2_contracts::OwnerId;
use orkestr_v2_store_sqlite::Store;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;
use uuid::Uuid;

const COOKIE: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const SERVICE_COOKIE: &str = "2222222222222222222222222222222222222222222222222222222222222222";
const OTHER_COOKIE: &str = "4444444444444444444444444444444444444444444444444444444444444444";
const CLIENT: &str = "000000000000-synthetic.apps.googleusercontent.com";
const CLIENT_SECRET: &str = "synthetic-Client-Secret-6612";
const ACCESS: &str = "synthetic-Access-Token-2290";
const REFRESH: &str = "synthetic-Refresh-Token-4417";
const CODE: &str = "synthetic-Authorization-Code-8803";
const ACCOUNT: &str = "probe.non-owner@example.invalid";
const SEND: &str = "https://www.googleapis.com/auth/gmail.send";
const READ: &str = "https://www.googleapis.com/auth/gmail.readonly";
const IDENTITY: &str = "openid https://www.googleapis.com/auth/userinfo.email https://www.googleapis.com/auth/userinfo.profile";

/// Google as the callback sees it: one configured answer per exchange.
struct FakeGoogle {
    scope: Mutex<String>,
    refresh: Mutex<Option<String>>,
    claims: Mutex<Value>,
    reject: Mutex<bool>,
    exchanges: Mutex<Vec<(String, String)>>,
    revoked: Mutex<Vec<String>>,
}
impl FakeGoogle {
    fn new() -> Self {
        Self {
            scope: Mutex::new(format!("{IDENTITY} {SEND}")),
            refresh: Mutex::new(Some(REFRESH.into())),
            claims: Mutex::new(json!({"iss": "https://accounts.google.com", "aud": CLIENT,
                "exp": 4_000_000_000_i64, "email": ACCOUNT, "email_verified": true})),
            reject: Mutex::new(false),
            exchanges: Mutex::default(),
            revoked: Mutex::default(),
        }
    }
    fn exchanges(&self) -> usize {
        self.exchanges.lock().unwrap().len()
    }
    fn revoked(&self) -> Vec<String> {
        self.revoked.lock().unwrap().clone()
    }
}
impl Provider for FakeGoogle {
    fn exchange<'a>(
        &'a self,
        request: Exchange<'a>,
    ) -> BoxFuture<'a, Result<Tokens, ProviderError>> {
        Box::pin(async move {
            assert_eq!(request.client_id, CLIENT);
            assert_eq!(request.client_secret.expose(), CLIENT_SECRET);
            assert_eq!(
                request.redirect_uri,
                "https://connect.example.invalid/oauth/gmail/callback"
            );
            self.exchanges
                .lock()
                .unwrap()
                .push((request.code.to_owned(), request.verifier.to_owned()));
            if *self.reject.lock().unwrap() || request.code != CODE {
                return Err(ProviderError::Rejected);
            }
            Ok(Tokens {
                access_token: Secret::new(ACCESS.into()),
                refresh_token: self.refresh.lock().unwrap().clone().map(Secret::new),
                scope: self.scope.lock().unwrap().clone(),
                id_token: Some(Secret::new(synthetic_id_token(
                    self.claims.lock().unwrap().clone(),
                ))),
            })
        })
    }
    fn revoke<'a>(&'a self, token: &'a Secret) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            self.revoked.lock().unwrap().push(token.expose().to_owned());
            true
        })
    }
}

struct FakeSecrets;
impl SecretSource for FakeSecrets {
    fn client_secret(&self, reference: &SecretRef) -> Result<Secret, &'static str> {
        assert_eq!(
            reference,
            &SecretRef::SystemdCredential("google-oauth-client-secret".into())
        );
        Ok(Secret::new(CLIENT_SECRET.into()))
    }
}

/// One stored grant: owner, account, capabilities and the value the vault received.
type Stored = (OwnerId, String, Vec<&'static str>, String);

#[derive(Default)]
struct FakeVault {
    grants: Mutex<Vec<Stored>>,
    fail: Mutex<Option<VaultFailure>>,
}
impl GrantVault for FakeVault {
    fn store<'a>(&'a self, grant: GrantWrite<'a>) -> BoxFuture<'a, Result<String, VaultFailure>> {
        Box::pin(async move {
            if let Some(failure) = *self.fail.lock().unwrap() {
                return Err(failure);
            }
            self.grants.lock().unwrap().push((
                grant.owner.clone(),
                grant.account.to_owned(),
                grant.capabilities.to_vec(),
                grant.refresh_token.expose().to_owned(),
            ));
            Ok(format!(
                "openbao:orkestr/creds/{}",
                super::grants::slug(grant.owner, grant.account)
            ))
        })
    }
}

struct Case {
    root: PathBuf,
    store: Store,
    app: Router,
    google: Arc<FakeGoogle>,
    vault: Arc<FakeVault>,
    owner: OwnerId,
}

fn config(ttl: Option<std::time::Duration>) -> Config {
    config_with(json!({}), ttl)
}
fn config_with(extra: Value, ttl: Option<std::time::Duration>) -> Config {
    let mut config = Config::parse(&file(extra)).unwrap();
    if let Some(ttl) = ttl {
        config.state_ttl = ttl;
    }
    config
}

impl Case {
    async fn new() -> Self {
        Self::with(config(None), true).await
    }
    async fn with(config: Config, vault: bool) -> Self {
        let root = std::env::temp_dir().join(format!("google-connect-{}", Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let store = Store::open(&root.join("core.sqlite3")).await.unwrap();
        store.setup("synthetic", "hash").await.unwrap();
        let owner = store.credentials("synthetic").await.unwrap().unwrap().0;
        store
            .save_session(&format!("browser:{COOKIE}"), &owner)
            .await
            .unwrap();
        store
            .save_session(&format!("browser:{OTHER_COOKIE}"), &owner)
            .await
            .unwrap();
        let service = "6".repeat(64);
        store
            .create_service_credential(&format!("browser:{COOKIE}"), "hash", "adapter", &service)
            .await
            .unwrap()
            .unwrap();
        store
            .exchange_service_session(&service, &format!("browser:{SERVICE_COOKIE}"))
            .await
            .unwrap()
            .unwrap();
        let google = Arc::new(FakeGoogle::new());
        let fake_vault = Arc::new(FakeVault::default());
        let state = AppState::new(store.clone(), "ef".repeat(32), "http://localhost".into())
            .unwrap()
            .with_google_connect_runtime(GoogleConnect::new(
                config,
                google.clone(),
                Arc::new(FakeSecrets),
                vault.then(|| fake_vault.clone() as Arc<dyn GrantVault>),
            ));
        Self {
            root,
            store,
            app: crate::router(state),
            google,
            vault: fake_vault,
            owner,
        }
    }

    async fn call(
        &self,
        method: &str,
        uri: &str,
        cookie: Option<&str>,
        body: Option<Value>,
    ) -> (u16, axum::http::HeaderMap, String) {
        call(&self.app, method, uri, cookie, body).await
    }

    /// Starts a flow through the JSON API; answers the flow id, state and authorize address.
    async fn start(&self, capabilities: Value) -> (String, String, String) {
        let (status, _, text) = self
            .call(
                "POST",
                super::FLOWS,
                Some(COOKIE),
                Some(json!({"capabilities": capabilities})),
            )
            .await;
        assert_eq!(status, 201, "{text}");
        let body: Value = serde_json::from_str(&text).unwrap();
        let url = body["authorize_url"].as_str().unwrap().to_owned();
        let state = param(&url, "state").unwrap();
        (body["flow_id"].as_str().unwrap().to_owned(), state, url)
    }

    async fn callback(&self, query: &str) -> (u16, String) {
        let (status, headers, text) = self
            .call("GET", &format!("/oauth/gmail/callback?{query}"), None, None)
            .await;
        assert_eq!(headers["content-type"], "text/html; charset=utf-8");
        assert_eq!(headers["referrer-policy"], "no-referrer");
        (status, text)
    }

    async fn flow(&self, id: &str) -> Value {
        let (status, _, text) = self
            .call("GET", &format!("{}/{id}", super::FLOWS), Some(COOKIE), None)
            .await;
        assert_eq!(status, 200, "{text}");
        serde_json::from_str(&text).unwrap()
    }

    fn grants(&self) -> usize {
        self.vault.grants.lock().unwrap().len()
    }

    async fn finish(self) {
        self.store.close().await;
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    cookie: Option<&str>,
    body: Option<Value>,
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
            request = request
                .header("origin", "http://localhost")
                .header("x-orkestr-csrf", csrf);
        }
    }
    let request = match body {
        Some(body) => request
            .header("content-type", "application/json")
            .body(Body::from(body.to_string())),
        None => request.body(Body::empty()),
    }
    .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    for value in [CLIENT_SECRET, ACCESS, REFRESH, CODE] {
        assert!(!text.contains(value), "a value left the server: {text}");
        for (_, header) in headers.iter() {
            assert!(
                !header.to_str().unwrap_or_default().contains(value),
                "a value in a header"
            );
        }
    }
    (status, headers, text)
}

/// One decoded query parameter of an address.
fn param(url: &str, key: &str) -> Option<String> {
    let query = url.split_once('?')?.1;
    let pairs = super::pairs(Some(query))?;
    super::one(&pairs, key).ok()?
}

fn encode(value: &str) -> String {
    percent_encoding::utf8_percent_encode(value, percent_encoding::NON_ALPHANUMERIC).to_string()
}

fn answer(state: &str, scope: &str) -> String {
    format!(
        "state={}&code={}&scope={}",
        encode(state),
        encode(CODE),
        encode(scope)
    )
}

#[tokio::test]
async fn success_grants_exactly_the_consented_capabilities_by_vault_reference() {
    let case = Case::new().await;
    let (id, state, url) = case.start(json!(["gmail_send", "gmail_read"])).await;
    // The consent request: Core's issuer prefix, PKCE, offline access, exact scopes, the
    // callback Google already knows, and no merging with earlier grants.
    assert!(url.starts_with("https://accounts.google.com/o/oauth2/v2/auth?"));
    assert!(state.starts_with("ork2g1."));
    assert_eq!(
        param(&url, "redirect_uri").unwrap(),
        "https://connect.example.invalid/oauth/gmail/callback"
    );
    assert_eq!(param(&url, "code_challenge_method").unwrap(), "S256");
    assert_eq!(param(&url, "access_type").unwrap(), "offline");
    assert_eq!(param(&url, "prompt").unwrap(), "consent");
    assert_eq!(
        param(&url, "scope").unwrap(),
        format!("{IDENTITY} {SEND} {READ}")
    );
    assert_eq!(param(&url, "include_granted_scopes"), None);
    assert_eq!(case.flow(&id).await["status"], "pending");

    *case.google.scope.lock().unwrap() = format!("{READ} {IDENTITY} {SEND}");
    let (status, page) = case.callback(&answer(&state, "ignored-by-core")).await;
    assert_eq!(status, 200, "{page}");
    assert!(page.contains(ACCOUNT));
    // The verifier sent to Google is the one the challenge was made from.
    let (code, verifier) = case.google.exchanges.lock().unwrap()[0].clone();
    assert_eq!(code, CODE);
    assert_eq!(
        crate::push_vapid::b64url(&Sha256::digest(verifier.as_bytes())),
        param(&url, "code_challenge").unwrap()
    );
    let grants = case.vault.grants.lock().unwrap().clone();
    assert_eq!(grants.len(), 1);
    assert_eq!(
        grants[0],
        (
            case.owner.clone(),
            ACCOUNT.to_owned(),
            vec!["gmail_send", "gmail_read"],
            REFRESH.to_owned()
        )
    );
    assert!(case.google.revoked().is_empty());
    let flow = case.flow(&id).await;
    assert_eq!(flow["status"], "granted");
    assert_eq!(flow["account"], ACCOUNT);
    assert_eq!(
        flow["granted_capabilities"],
        json!(["gmail_send", "gmail_read"])
    );
    assert_eq!(
        flow["vault_ref"],
        format!(
            "openbao:orkestr/creds/{}",
            super::grants::slug(&case.owner, ACCOUNT)
        )
    );
    case.finish().await;
}

#[tokio::test]
async fn denied_consent_and_denied_scope_store_nothing() {
    let case = Case::new().await;
    // The owner pressed "Cancel" on Google's screen: no exchange at all.
    let (id, state, _) = case.start(json!(["gmail_send"])).await;
    let (status, page) = case
        .callback(&format!("state={}&error=access_denied", encode(&state)))
        .await;
    assert_eq!(status, 403, "{page}");
    assert_eq!(case.google.exchanges(), 0);
    let flow = case.flow(&id).await;
    assert_eq!(
        (
            flow["status"].as_str(),
            flow["error"].as_str(),
            flow["tokens"].as_str()
        ),
        (
            Some("denied"),
            Some("google_connect_consent_denied"),
            Some("not_issued")
        )
    );

    // Granular consent: the owner unticked one requested scope. Nothing is stored and the
    // tokens are discarded, not revoked: revocation would end the account's whole grant to
    // this client, including tokens another flow holds.
    let (id, state, _) = case.start(json!(["gmail_send", "gmail_read"])).await;
    *case.google.scope.lock().unwrap() = format!("{IDENTITY} {READ}");
    let (status, page) = case.callback(&answer(&state, "")).await;
    assert_eq!(status, 403, "{page}");
    assert!(page.contains("discarded without being stored"));
    assert!(case.google.revoked().is_empty());
    let flow = case.flow(&id).await;
    assert_eq!(flow["status"], "denied");
    assert_eq!(flow["error"], "google_connect_scope_denied");
    assert_eq!(flow["denied_capabilities"], json!(["gmail_send"]));
    assert_eq!(flow["tokens"], "discarded");
    assert_eq!(case.grants(), 0);
    case.finish().await;
}

#[tokio::test]
async fn an_expired_state_is_refused_before_any_exchange() {
    let case = Case::with(config(Some(std::time::Duration::from_millis(200))), true).await;
    let (id, state, _) = case.start(json!([])).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let (status, page) = case.callback(&answer(&state, "")).await;
    assert_eq!(status, 410, "{page}");
    assert_eq!(case.google.exchanges(), 0);
    assert_eq!(case.flow(&id).await["status"], "expired");
    // Expired stays expired: a second attempt is a replay, still without an exchange.
    assert_eq!(case.callback(&answer(&state, "")).await.0, 409);
    assert_eq!((case.google.exchanges(), case.grants()), (0, 0));
    case.finish().await;
}

#[tokio::test]
async fn a_replayed_callback_is_refused_and_stores_once() {
    let case = Case::new().await;
    let (_, state, _) = case.start(json!(["gmail_send"])).await;
    assert_eq!(case.callback(&answer(&state, "")).await.0, 200);
    let (status, page) = case.callback(&answer(&state, "")).await;
    assert_eq!(status, 409, "{page}");
    assert_eq!((case.google.exchanges(), case.grants()), (1, 1));
    case.finish().await;
}

#[tokio::test]
async fn mismatched_and_foreign_states_never_reach_google() {
    let case = Case::new().await;
    let (_, state, _) = case.start(json!(["gmail_send"])).await;
    let unknown = format!("ork2g1.{}", "A".repeat(43));
    for (query, expected) in [
        // Issued by Core's format but by no pending flow (another process, replaced).
        (answer(&unknown, ""), 400),
        // Issued by the previous flow: its custody, refused here without a lookup.
        (answer("6f1c3a52-6f1c-4c3a-9a52-000000000001", ""), 421),
        (
            answer(
                "tenant:vm-synthetic:6f1c3a52-6f1c-4c3a-9a52-000000000001",
                "",
            ),
            421,
        ),
        // Two states, or none.
        (
            format!("{}&state={}", answer(&state, ""), encode(&unknown)),
            400,
        ),
        (format!("code={}", encode(CODE)), 400),
    ] {
        let (status, page) = case.callback(&query).await;
        assert_eq!(status, expected, "{query}: {page}");
    }
    assert_eq!((case.google.exchanges(), case.grants()), (0, 0));
    // The real flow is still pending and completes normally.
    assert_eq!(case.callback(&answer(&state, "")).await.0, 200);
    case.finish().await;
}

#[tokio::test]
async fn rollback_mid_flow_discards_and_leaves_no_grant() {
    // The vault refuses after Google issued tokens: the tokens are discarded (revoked only
    // when configured), nothing is stored, and the flow cannot be retried with the same answer.
    let case = Case::new().await;
    let (id, state, _) = case.start(json!(["gmail_send"])).await;
    *case.vault.fail.lock().unwrap() = Some(VaultFailure::Unavailable);
    let (status, page) = case.callback(&answer(&state, "")).await;
    assert_eq!(status, 503, "{page}");
    assert!(case.google.revoked().is_empty());
    let flow = case.flow(&id).await;
    assert_eq!(
        (
            flow["status"].as_str(),
            flow["error"].as_str(),
            flow["tokens"].as_str()
        ),
        (
            Some("failed"),
            Some("google_connect_vault_write_failed"),
            Some("discarded")
        )
    );
    assert_eq!(case.callback(&answer(&state, "")).await.0, 409);
    assert_eq!(case.grants(), 0);

    // A Core rollback while a flow waits (the process is replaced): its callback finds no
    // pending flow, nothing is exchanged and the owner is asked to start again.
    let (_, pending, _) = case.start(json!(["gmail_send"])).await;
    let replaced = Case::new().await;
    let (status, page) = replaced.callback(&answer(&pending, "")).await;
    assert_eq!(status, 400, "{page}");
    assert!(page.contains("Start again"));
    assert_eq!((replaced.google.exchanges(), replaced.grants()), (0, 0));
    replaced.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn refused_tokens_are_discarded_by_default_and_revoked_only_when_configured() {
    for revoke in [false, true] {
        refusals(revoke).await;
    }
}

async fn refusals(revoke: bool) {
    let extra = if revoke {
        json!({"refused_tokens": "revoke"})
    } else {
        json!({})
    };
    let case = Case::with(config_with(extra, None), true).await;
    for (setup, expected, code) in [
        ("widened", 502, "google_connect_scope_widened"),
        ("unverified", 502, "google_connect_account_unverified"),
        ("offline", 502, "google_connect_offline_access_missing"),
        ("conflict", 409, "google_connect_vault_conflict"),
    ] {
        *case.google.scope.lock().unwrap() = format!("{IDENTITY} {SEND}");
        *case.google.refresh.lock().unwrap() = Some(REFRESH.into());
        *case.vault.fail.lock().unwrap() = None;
        match setup {
            "widened" => {
                *case.google.scope.lock().unwrap() =
                    format!("{IDENTITY} {SEND} https://www.googleapis.com/auth/drive")
            }
            "unverified" => case.google.claims.lock().unwrap()["email_verified"] = json!(false),
            "offline" => *case.google.refresh.lock().unwrap() = None,
            _ => *case.vault.fail.lock().unwrap() = Some(VaultFailure::Conflict),
        }
        let before = case.google.revoked().len();
        let (id, state, _) = case.start(json!(["gmail_send"])).await;
        let (status, page) = case.callback(&answer(&state, "")).await;
        assert_eq!(status, expected, "{setup}: {page}");
        let flow = case.flow(&id).await;
        assert_eq!(flow["error"], code);
        let revoked = case.google.revoked();
        if revoke {
            assert_eq!(flow["tokens"], "revoked", "{setup}");
            assert_eq!(revoked.len(), before + 1, "{setup}");
            let expected_token = if setup == "offline" { ACCESS } else { REFRESH };
            assert_eq!(revoked.last().unwrap(), expected_token);
        } else {
            assert_eq!(flow["tokens"], "discarded", "{setup}");
            assert!(revoked.is_empty(), "{setup}: revoked by default");
        }
        case.google.claims.lock().unwrap()["email_verified"] = json!(true);
    }
    // A named account must be the one Google signed in.
    let (status, _, text) = case
        .call(
            "POST",
            super::FLOWS,
            Some(COOKIE),
            Some(json!({"login_hint": "someone.else@example.invalid"})),
        )
        .await;
    assert_eq!(status, 201);
    let url: Value = serde_json::from_str(&text).unwrap();
    let state = param(url["authorize_url"].as_str().unwrap(), "state").unwrap();
    assert_eq!(case.callback(&answer(&state, "")).await.0, 403);
    assert_eq!(case.grants(), 0);
    case.finish().await;
}

#[tokio::test]
async fn starts_need_the_owner_password_session_and_offered_capabilities() {
    let case = Case::new().await;
    let start = json!({"capabilities": ["gmail_send"]});
    assert_eq!(
        case.call("POST", super::FLOWS, None, Some(start.clone()))
            .await
            .0,
        401
    );
    let (status, _, _) = case
        .call(
            "POST",
            super::FLOWS,
            Some(SERVICE_COOKIE),
            Some(start.clone()),
        )
        .await;
    assert!(
        status == 401 || status == 403,
        "a service session started a flow: {status}"
    );
    let (status, _, text) = case
        .call(
            "POST",
            super::FLOWS,
            Some(COOKIE),
            Some(json!({"capabilities": ["drive_file"]})),
        )
        .await;
    assert_eq!(status, 403, "{text}");
    assert!(text.contains("google_connect_capability_not_allowed"));
    let (status, _, _) = case
        .call(
            "POST",
            super::FLOWS,
            Some(COOKIE),
            Some(json!({"capabilities": ["gmail_send"], "scope": "https://mail.google.com/"})),
        )
        .await;
    assert_eq!(status, 400);
    // A flow belongs to its owner session's owner; an unknown id reads as absent.
    let (status, _, _) = case
        .call(
            "GET",
            &format!("{}/{}", super::FLOWS, "B".repeat(43)),
            Some(COOKIE),
            None,
        )
        .await;
    assert_eq!(status, 404);
    case.finish().await;

    // Without a vault that can take a value from Core, no flow starts.
    let no_vault = Case::with(config(None), false).await;
    let (status, _, text) = no_vault
        .call("POST", super::FLOWS, Some(COOKIE), Some(start))
        .await;
    assert_eq!(status, 503, "{text}");
    assert!(text.contains("google_connect_vault_unavailable"));
    no_vault.finish().await;
}

#[tokio::test]
async fn the_start_page_ticket_is_single_use_and_session_bound() {
    let case = Case::new().await;
    let (status, headers, page) = case.call("GET", super::PAGE, Some(COOKIE), None).await;
    assert_eq!(status, 200, "{page}");
    assert!(headers["content-security-policy"]
        .to_str()
        .unwrap()
        .contains("default-src 'none'"));
    let ticket = form_ticket(&page);
    assert!(page.contains("value=\"gmail_send\" checked") && page.contains("value=\"gmail_read\""));
    assert!(!page.contains("drive_file"));
    let go = format!("{}?ticket={ticket}&capability=gmail_read", super::GO);
    // Another browser session cannot use it.
    assert_eq!(case.call("GET", &go, Some(OTHER_COOKIE), None).await.0, 403);
    let (status, headers, _) = case.call("GET", &go, Some(COOKIE), None).await;
    assert_eq!(status, 303);
    let location = headers["location"].to_str().unwrap();
    assert!(location.starts_with("https://accounts.google.com/o/oauth2/v2/auth?"));
    assert_eq!(
        param(location, "scope").unwrap(),
        format!("{IDENTITY} {READ}")
    );
    assert_eq!(case.call("GET", &go, Some(COOKIE), None).await.0, 403);
    // Without a session the page asks for a sign-in and mints nothing.
    assert_eq!(case.call("GET", super::PAGE, None, None).await.0, 401);
    case.finish().await;
}

fn form_ticket(page: &str) -> &str {
    page.split("name=\"ticket\" value=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap()
}

#[tokio::test]
async fn an_owner_can_correct_the_start_form_without_reselecting_access() {
    let case = Case::new().await;
    let (_, _, page) = case.call("GET", super::PAGE, Some(COOKIE), None).await;
    let first_ticket = form_ticket(&page);
    let no_access = format!("{}?ticket={first_ticket}", super::GO);
    let (status, headers, page) = case.call("GET", &no_access, Some(COOKIE), None).await;
    assert_eq!(status, 422);
    assert_eq!(headers["cache-control"], "no-store");
    assert!(page.contains("role=\"alert\">Choose at least one kind of access."));
    assert!(!page.contains(" checked"));
    let second_ticket = form_ticket(&page);
    assert_ne!(first_ticket, second_ticket);

    let bad_email = format!(
        "{}?ticket={second_ticket}&capability=gmail_read&login_hint=invalid-example",
        super::GO
    );
    let (status, _, page) = case.call("GET", &bad_email, Some(COOKIE), None).await;
    assert_eq!(status, 422);
    assert!(page.contains("That Google account address is not valid."));
    assert!(page.contains("value=\"gmail_read\" checked"));
    assert!(!page.contains("value=\"gmail_send\" checked"));
    assert!(!page.contains("invalid-example"));
    let replacement = form_ticket(&page);
    assert_ne!(second_ticket, replacement);

    for spent in [first_ticket, second_ticket] {
        let url = format!("{}?ticket={spent}&capability=gmail_read", super::GO);
        assert_eq!(case.call("GET", &url, Some(COOKIE), None).await.0, 403);
    }
    let correct = format!(
        "{}?ticket={replacement}&capability=gmail_read&login_hint=owner%40example.test",
        super::GO
    );
    assert_eq!(
        case.call("GET", &correct, Some(OTHER_COOKIE), None).await.0,
        403
    );
    let (status, headers, _) = case.call("GET", &correct, Some(COOKIE), None).await;
    assert_eq!(status, 303);
    let location = headers["location"].to_str().unwrap();
    assert_eq!(
        param(location, "scope").unwrap(),
        format!("{IDENTITY} {READ}")
    );
    assert_eq!(
        param(location, "login_hint").as_deref(),
        Some("owner@example.test")
    );
    assert_eq!((case.google.exchanges(), case.grants()), (0, 0));
    case.finish().await;
}

#[tokio::test]
async fn entry_addresses_lead_to_the_versioned_start_page() {
    let case = Case::new().await;
    for entry in super::ENTRIES {
        let (status, headers, _) = case
            .call(
                "GET",
                &format!("{entry}?connect=legacy-link-id"),
                None,
                None,
            )
            .await;
        assert_eq!(status, 303, "{entry}");
        assert_eq!(
            headers["location"],
            "https://app.example.invalid/api/v2/connectors/google/connect"
        );
    }
    case.finish().await;
    // Unconfigured: the callback and entries answer without touching anything.
    let root = std::env::temp_dir().join(format!("google-connect-off-{}", Uuid::new_v4()));
    std::fs::create_dir(&root).unwrap();
    let store = Store::open(&root.join("core.sqlite3")).await.unwrap();
    let app = crate::router(
        AppState::new(store.clone(), "ef".repeat(32), "http://localhost".into()).unwrap(),
    );
    assert_eq!(
        call(
            &app,
            "GET",
            "/oauth/gmail/callback?state=x&code=y",
            None,
            None
        )
        .await
        .0,
        503
    );
    assert_eq!(
        call(&app, "GET", "/connect/google", None, None).await.0,
        503
    );
    store.close().await;
    let _ = std::fs::remove_dir_all(&root);
}

/// One entry of the synthetic store: custom metadata, current version, the last written
/// value fields and whether the current version is (soft-)deleted.
#[derive(Clone, Default)]
struct Entry {
    custom: Map<String, Value>,
    version: i64,
    data: Map<String, Value>,
    deleted: bool,
}

/// A synthetic OpenBao with the admin AppRole's rights: it can write values and
/// metadata, never read a value. `fail` makes the next value write answer
/// "unavailable" (503), "conflict" (400), or "steal" (another writer replaces the
/// metadata, then 503); `fail_meta` makes metadata writes answer 503.
#[derive(Default)]
struct Bao {
    entries: Mutex<BTreeMap<String, Entry>>,
    log: Mutex<Vec<String>>,
    fail: Mutex<Option<&'static str>>,
    fail_meta: Mutex<bool>,
}

async fn bao(
    axum::extract::State(bao): axum::extract::State<Arc<Bao>>,
    request: axum::extract::Request,
) -> axum::response::Response {
    use axum::http::StatusCode as S;
    use axum::response::IntoResponse;
    let method = request.method().as_str().to_owned();
    let path = request.uri().path().to_owned();
    let bytes = axum::body::to_bytes(request.into_body(), 1 << 20)
        .await
        .unwrap_or_default();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    bao.log.lock().unwrap().push(format!("{method} {path}"));
    let ok = |value: Value| (S::OK, axum::Json(value)).into_response();
    if path == "/v1/auth/approle/login" {
        return ok(json!({"auth": {"client_token": "synthetic-bao-token", "lease_duration": 120}}));
    }
    let mut entries = bao.entries.lock().unwrap();
    if let Some(slug) = path.strip_prefix("/v1/orkestr/metadata/creds/") {
        return match method.as_str() {
            "GET" => match entries.get(slug) {
                Some(e) => ok(
                    json!({"data": {"custom_metadata": e.custom, "current_version": e.version,
                    "updated_time": "2026-01-01T00:00:00Z", "versions": {e.version.to_string(): {"destroyed": false,
                    "deletion_time": if e.deleted { "2026-01-01T00:00:01Z" } else { "" }}}}}),
                ),
                None => S::NOT_FOUND.into_response(),
            },
            "POST" if *bao.fail_meta.lock().unwrap() => S::SERVICE_UNAVAILABLE.into_response(),
            "POST" => {
                let custom = body["custom_metadata"]
                    .as_object()
                    .cloned()
                    .unwrap_or_default();
                entries.entry(slug.to_owned()).or_default().custom = custom;
                S::NO_CONTENT.into_response()
            }
            "DELETE" => {
                entries.remove(slug);
                S::NO_CONTENT.into_response()
            }
            _ => S::FORBIDDEN.into_response(),
        };
    }
    if let (Some(slug), "POST") = (
        path.strip_prefix("/v1/orkestr/data/creds/"),
        method.as_str(),
    ) {
        let Some(entry) = entries.get_mut(slug) else {
            return S::BAD_REQUEST.into_response();
        };
        match bao.fail.lock().unwrap().take() {
            Some("unavailable") => return S::SERVICE_UNAVAILABLE.into_response(),
            Some("conflict") => return S::BAD_REQUEST.into_response(),
            Some(_) => {
                entry
                    .custom
                    .insert("grant_write".into(), json!("another-writer"));
                return S::SERVICE_UNAVAILABLE.into_response();
            }
            None => {}
        }
        if body["options"]["cas"].as_i64() != Some(entry.version) {
            return S::BAD_REQUEST.into_response();
        }
        entry.version += 1;
        entry.deleted = false;
        entry.data = body["data"].as_object().cloned().unwrap_or_default();
        return ok(json!({"data": {"version": entry.version}}));
    }
    // Reading a value is outside the admin AppRole's rights.
    S::FORBIDDEN.into_response()
}

struct BaoCase {
    fake: Arc<Bao>,
    vault: BaoGrants,
    task: tokio::task::JoinHandle<()>,
}
impl BaoCase {
    async fn new() -> Self {
        let fake = Arc::new(Bao::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = axum::Router::new().fallback(bao).with_state(fake.clone());
        let task = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
        let root = std::env::temp_dir().join(format!("google-connect-bao-{}", Uuid::new_v4()));
        let backend = crate::credentials_http::Backend::parse(
            &json!({"format": "orkestr-v2-credentials-backend-v1", "backend": "openbao", "address": format!("http://{address}"),
                "role_id": "00000000-0000-4000-8000-0000000000r1", "secret_id": "00000000-0000-4000-8000-0000000000s1"}).to_string(),
            &root,
        );
        let vault = BaoGrants::from_backend(&backend).expect("openbao backend");
        Self { fake, vault, task }
    }
    async fn store(
        &self,
        owner: &OwnerId,
        token: &str,
        capabilities: &[&'static str],
    ) -> Result<String, VaultFailure> {
        let token = Secret::new(token.into());
        self.vault
            .store(GrantWrite {
                owner,
                account: ACCOUNT,
                capabilities,
                refresh_token: &token,
            })
            .await
    }
    fn entry(&self, slug: &str) -> Option<Entry> {
        self.fake.entries.lock().unwrap().get(slug).cloned()
    }
    fn allow_chat(&self, slug: &str) {
        let mut entries = self.fake.entries.lock().unwrap();
        let custom = &mut entries.get_mut(slug).unwrap().custom;
        // The credentials page rewrites `source` when the owner allows a chat.
        custom.insert("source".into(), json!("orkestr-page"));
        custom.insert("allowed".into(), json!(CHAT));
    }
}
impl Drop for BaoCase {
    fn drop(&mut self) {
        self.task.abort();
    }
}

const CHAT: &str = "00000000-0000-4000-8000-00000000000a";

#[tokio::test]
async fn the_openbao_grant_is_written_by_reference_and_never_over_a_foreign_entry() {
    let case = BaoCase::new().await;
    let owner = OwnerId(Uuid::from_u128(42));
    let slug = super::grants::slug(&owner, ACCOUNT);
    let reference = case.store(&owner, REFRESH, &["gmail_send"]).await.unwrap();
    assert_eq!(reference, format!("openbao:orkestr/creds/{slug}"));
    assert!(!reference.contains(REFRESH));
    let entry = case.entry(&slug).unwrap();
    assert_eq!(entry.version, 1);
    assert_eq!(entry.data["token"], REFRESH);
    assert_eq!(entry.custom["source"], "google-connect");
    assert_eq!(entry.custom["type"], "token");
    assert_eq!(entry.custom["capabilities"], "gmail_send");
    assert!(
        !entry.custom.contains_key("allowed"),
        "no chat may use a new grant"
    );
    assert!(entry.custom.values().all(|v| v != REFRESH));
    // An entry with that name that is not this owner's Google grant stays untouched.
    let other = OwnerId(Uuid::from_u128(43));
    let foreign = super::grants::slug(&other, ACCOUNT);
    case.fake.entries.lock().unwrap().insert(
        foreign.clone(),
        Entry {
            custom: json!({"type": "token", "source": "orkestr-page"})
                .as_object()
                .cloned()
                .unwrap(),
            version: 1,
            ..Entry::default()
        },
    );
    assert_eq!(
        case.store(&other, REFRESH, &["gmail_send"]).await,
        Err(VaultFailure::Conflict)
    );
    assert_eq!(case.entry(&foreign).unwrap().version, 1);
    assert!(case
        .fake
        .log
        .lock()
        .unwrap()
        .iter()
        .all(|line| !line.starts_with("GET /v1/orkestr/data/")));
}

#[tokio::test]
async fn a_reconnect_keeps_allowed_chats_only_for_a_live_grant_no_wider_than_before() {
    let case = BaoCase::new().await;
    let owner = OwnerId(Uuid::from_u128(42));
    let slug = super::grants::slug(&owner, ACCOUNT);
    case.store(&owner, REFRESH, &["gmail_send", "gmail_read"])
        .await
        .unwrap();
    case.allow_chat(&slug);
    // The same or fewer capabilities: the chat keeps the grant.
    case.store(&owner, "synthetic-Refresh-2", &["gmail_send"])
        .await
        .unwrap();
    let entry = case.entry(&slug).unwrap();
    assert_eq!(
        (entry.version, entry.custom["allowed"].as_str()),
        (2, Some(CHAT))
    );
    assert_eq!(entry.custom["capabilities"], "gmail_send");
    // Wider than what the chat was allowed for: the owner allows it again.
    case.store(&owner, "synthetic-Refresh-3", &["gmail_send", "gmail_read"])
        .await
        .unwrap();
    let entry = case.entry(&slug).unwrap();
    assert_eq!(entry.version, 3);
    assert!(
        !entry.custom.contains_key("allowed"),
        "a wider grant kept its chats"
    );
    // Deleted on the credentials page: reconnecting gives a fresh grant without chats.
    case.allow_chat(&slug);
    case.fake
        .entries
        .lock()
        .unwrap()
        .get_mut(&slug)
        .unwrap()
        .deleted = true;
    case.store(&owner, "synthetic-Refresh-4", &["gmail_send"])
        .await
        .unwrap();
    let entry = case.entry(&slug).unwrap();
    assert_eq!((entry.version, entry.deleted), (4, false));
    assert!(
        !entry.custom.contains_key("allowed"),
        "a deleted grant came back with its chats"
    );
}

#[tokio::test]
async fn a_failed_reconnect_write_leaves_the_previous_grant_current() {
    let case = BaoCase::new().await;
    let owner = OwnerId(Uuid::from_u128(42));
    let slug = super::grants::slug(&owner, ACCOUNT);
    case.store(&owner, REFRESH, &["gmail_send"]).await.unwrap();
    case.allow_chat(&slug);
    let before = case.entry(&slug).unwrap();
    // The value write fails after the metadata went first: the metadata is restored and
    // the previous value stays current, so the new token (refused by the caller) never is.
    *case.fake.fail.lock().unwrap() = Some("unavailable");
    let wider = case
        .store(
            &owner,
            "synthetic-Refresh-new",
            &["gmail_send", "gmail_read"],
        )
        .await;
    assert_eq!(wider, Err(VaultFailure::Unavailable));
    let after = case.entry(&slug).unwrap();
    assert_eq!(
        (after.version, after.data["token"].as_str()),
        (1, Some(REFRESH))
    );
    assert_eq!(after.custom, before.custom, "metadata was not restored");
    // The metadata write fails first: nothing changes at all.
    *case.fake.fail_meta.lock().unwrap() = true;
    assert_eq!(
        case.store(&owner, "synthetic-Refresh-new", &["gmail_send"])
            .await,
        Err(VaultFailure::Unavailable)
    );
    let after = case.entry(&slug).unwrap();
    assert_eq!((after.version, after.custom == before.custom), (1, true));
}

#[tokio::test]
async fn a_failed_first_write_never_removes_an_entry_written_meanwhile() {
    let case = BaoCase::new().await;
    let owner = OwnerId(Uuid::from_u128(42));
    let slug = super::grants::slug(&owner, ACCOUNT);
    // Unavailable while the metadata is still this write's and no value exists: removed.
    *case.fake.fail.lock().unwrap() = Some("unavailable");
    assert_eq!(
        case.store(&owner, REFRESH, &["gmail_send"]).await,
        Err(VaultFailure::Unavailable)
    );
    assert!(case.entry(&slug).is_none());
    // A check-and-set conflict: another writer's value is current, nothing is removed.
    *case.fake.fail.lock().unwrap() = Some("conflict");
    assert_eq!(
        case.store(&owner, REFRESH, &["gmail_send"]).await,
        Err(VaultFailure::Conflict)
    );
    assert!(case.entry(&slug).is_some());
    case.fake.entries.lock().unwrap().clear();
    // Another writer replaced the metadata before the value write failed: kept.
    *case.fake.fail.lock().unwrap() = Some("steal");
    assert_eq!(
        case.store(&owner, REFRESH, &["gmail_send"]).await,
        Err(VaultFailure::Unavailable)
    );
    assert_eq!(
        case.entry(&slug).unwrap().custom["grant_write"],
        "another-writer"
    );
}
