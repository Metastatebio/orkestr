//! The owner's presentation route while a chat works: the producer reloads
//! the corrected policy and repeats no progress message.
use super::queued::receive;
use super::*;
use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use orkestr_v2_application::runtime::{
    DispatchClaimResult, NativeSessionConfirmation, ProductionSupervisorConfig, ProductionTakeover,
    ProviderAdmission, ProviderEvent, ProviderEventInput, ProviderKind, RuntimeStore,
};
use orkestr_v2_contracts::OwnerId;
use orkestr_v2_store_sqlite::ProductionSupervisorStore;
use sha2::{Digest, Sha256};
use tower::ServiceExt;

/// The signed-in owner's browser against the server's real router.
struct Page {
    app: axum::Router,
    path: String,
    cookie: String,
}

impl Page {
    async fn new(h: &Harness, app: crate::AppState, owner: &OwnerId, chat: &str) -> Self {
        let cookie = "cd".repeat(32);
        h.store
            .save_session(&format!("browser:{cookie}"), owner)
            .await
            .unwrap();
        Self {
            app: crate::router(app),
            path: format!("/api/v2/conversations/{chat}/whatsapp-presentation"),
            cookie,
        }
    }

    async fn send(&self, request: Request<Body>) -> (StatusCode, Value) {
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), 1 << 16).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    fn request(&self, method: &str) -> axum::http::request::Builder {
        Request::builder()
            .method(method)
            .uri(&self.path)
            .header("host", "localhost")
            .header("origin", "http://localhost")
            .header("content-type", "application/json")
            .header("cookie", format!("orkestr_v2_session={}", self.cookie))
    }

    async fn read(&self) -> Value {
        let (status, body) = self
            .send(self.request("GET").body(Body::empty()).unwrap())
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    async fn put(&self, body: &Value) -> (StatusCode, Value) {
        let csrf = Sha256::digest(format!("orkestr-v2-browser-csrf-v1:{}", self.cookie));
        let request = self
            .request("PUT")
            .header("x-orkestr-csrf", format!("{csrf:x}"))
            .body(Body::from(body.to_string()))
            .unwrap();
        self.send(request).await
    }
}

fn edit(revision: i64, suppressed: bool, prefix: Option<&str>) -> Value {
    json!({"expected_revision": revision, "footer_suppressed": suppressed,
           "reply_prefix": prefix, "work_notices": false})
}

/// A running Deep run of the chat's next input.
struct Working {
    store: ProductionSupervisorStore,
    owner: OwnerId,
    provider: ProviderAdmission,
    sequence: u64,
}

impl Working {
    async fn start(h: &Harness, owner: &OwnerId, conversation: &ConversationId) -> Self {
        let store = h
            .store
            .authorize_supervisor(
                &h.token,
                ProductionSupervisorConfig {
                    provider: ProviderKind::Codex,
                    namespace: "fixture-presentation".into(),
                    supervisor_key: "fixture-presentation".into(),
                    takeover: ProductionTakeover::First,
                },
            )
            .await
            .unwrap();
        let deep = store
            .ensure_role_bindings(owner, conversation)
            .await
            .unwrap()
            .deep;
        let deep = store
            .confirm_native_session(NativeSessionConfirmation {
                session_id: deep.session_id,
                expected_generation: deep.generation,
                native_session_id: "synthetic-presentation".into(),
                protocol_version: "codex-rpc-1".into(),
                source_event_key: "ready:presentation".into(),
            })
            .await
            .unwrap();
        let claim = store
            .claim_next(
                owner,
                conversation,
                &deep.session_id,
                Duration::from_secs(60),
            )
            .await
            .unwrap()
            .expect("the WhatsApp input is claimable");
        let run = store
            .admit_run(&claim, &deep.session_id, deep.generation, "run:one")
            .await
            .unwrap();
        let DispatchClaimResult::Reserved(dispatch) = store
            .claim_provider_dispatch(&run, "reserve:one")
            .await
            .unwrap()
        else {
            panic!("fresh dispatch");
        };
        store.consume_execution(&dispatch).await.unwrap();
        let mut working = Self {
            store,
            owner: owner.clone(),
            provider: run.provider,
            sequence: 0,
        };
        working.report(ProviderEvent::Started).await;
        working
    }

    async fn report(&mut self, event: ProviderEvent) {
        self.sequence += 1;
        let run = &self.provider.run;
        self.store
            .append_provider_event(
                &self.owner,
                &self.provider,
                &ProviderEventInput {
                    run_id: run.run_id.clone(),
                    session_id: run.session_id.clone(),
                    lease_generation: run.lease_generation,
                    dispatch_fence: run.dispatch_fence,
                    sequence: self.sequence,
                    event,
                },
            )
            .await
            .unwrap();
    }
}

/// The text of every send of the chat that contains `needle`.
async fn texts(h: &Harness, needle: &str) -> Vec<String> {
    let all: Vec<String> =
        sqlx::query_scalar("SELECT json_extract(action_json,'$.text') FROM whatsapp_sends")
            .fetch_all(&mut h.db().await)
            .await
            .unwrap();
    all.into_iter()
        .filter(|text| text.contains(needle))
        .collect()
}

/// Deliver the chat's sends until one contains `needle`; that one is
/// returned unanswered.
async fn deliver_until(leaf: &mut Leaf, needle: &str) -> Value {
    loop {
        let send = next_send(leaf).await;
        if send.to_string().contains(needle) {
            return send;
        }
        let id = send["send_id"].as_str().unwrap().to_owned();
        report(leaf, accepted(&send, &format!("true_fixture_{id}"))).await;
    }
}

const NOTE: &str = "The first half is checked.";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_corrected_presentation_reloads_and_repeats_no_progress() {
    let h = Harness::with_manifest_policy(true).await;
    let (app, _holds) = h.app();
    let route = h.start().await;
    wait_authority(&route).await;
    let (_, owner, chat) = h
        .store
        .whatsapp_egress_route_scope(BINDING)
        .await
        .unwrap()
        .expect("egress binding");
    let owner = OwnerId(owner.parse().unwrap());
    let conversation = ConversationId(chat.parse().unwrap());
    let page = Page::new(&h, app, &owner, &chat).await;

    // The state to correct: no footer and no prefix.
    let (status, body) = page.put(&edit(1, true, None)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({"revision": 2, "owner_only": false, "footer_suppressed": true,
               "reply_prefix": null, "work_notices": false})
    );
    assert_eq!(page.read().await, body);

    receive(&h, "presentation-event-1", "Please check both halves.").await;
    let (mut leaf, _) = h.connect().await;
    let mut run = Working::start(&h, &owner, &conversation).await;
    run.report(ProviderEvent::Progress(NOTE.into())).await;
    let note = deliver_until(&mut leaf, NOTE).await;
    assert_eq!(note["action"]["text"], NOTE);

    // The note is on its way: the write would stop its retry.
    let (status, body) = page.put(&edit(2, false, Some("fixture:"))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "whatsapp_send_open", "{body}");
    assert_eq!(page.read().await["revision"], 2);

    report(&mut leaf, accepted(&note, "true_fixture_NOTE")).await;
    let corrected = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let (status, body) = page.put(&edit(2, false, Some("fixture:"))).await;
            if status == StatusCode::OK {
                return body;
            }
            assert_eq!(body["code"], "whatsapp_send_open", "{body}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the note settles");
    assert_eq!(corrected["revision"], 3);

    // The run still shows the same note. The reloaded producer would take a
    // forgotten note again after its settle time.
    let settle = crate::whatsapp::egress::inrun::progress::PROGRESS_SETTLE_S;
    quiet(&mut leaf, (settle * 1000.0) as u64 + 3000).await;
    assert_eq!(texts(&h, NOTE).await, [NOTE]);

    // The next message carries the footer and the prefix.
    run.report(ProviderEvent::Progress("Both halves are fine.".into()))
        .await;
    run.report(ProviderEvent::CompletedProposal { synthetic: false })
        .await;
    let answer = deliver_until(&mut leaf, "Both halves are fine.").await;
    let text = answer["action"]["text"].as_str().unwrap();
    assert!(
        text.starts_with("fixture: Both halves are fine.\n\n"),
        "{text}"
    );
    assert_footer(text, "🤖 codex ? · Agent · msg:*final*");
    assert_eq!(texts(&h, NOTE).await, [NOTE]);
    drop(leaf);
    route.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_presentation_route_refuses_everything_but_the_owners_current_edit() {
    let h = Harness::with_manifest_policy(true).await;
    let (app, _holds) = h.app();
    let route = h.start().await;
    wait_authority(&route).await;
    let (_, owner, chat) = h
        .store
        .whatsapp_egress_route_scope(BINDING)
        .await
        .unwrap()
        .expect("egress binding");
    let owner = OwnerId(owner.parse().unwrap());
    let mut page = Page::new(&h, app, &owner, &chat).await;
    let before = page.read().await;
    assert_eq!(before["revision"], 1);

    let good = edit(1, true, None);
    // No CSRF token, no session, a machine token.
    let (status, _) = page
        .send(
            page.request("PUT")
                .body(Body::from(good.to_string()))
                .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    for (name, value) in [
        ("x-fixture", "none".to_owned()),
        ("authorization", format!("Bearer {}", h.token)),
    ] {
        for method in ["GET", "PUT"] {
            let request = Request::builder()
                .method(method)
                .uri(&page.path)
                .header("host", "localhost")
                .header("content-type", "application/json")
                .header(name, &value)
                .body(Body::from(good.to_string()))
                .unwrap();
            assert_eq!(page.send(request).await.0, StatusCode::UNAUTHORIZED);
        }
    }

    let (status, body) = page.put(&edit(2, true, None)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "whatsapp_presentation_changed");
    let mut missing = good.clone();
    missing.as_object_mut().unwrap().remove("reply_prefix");
    let mut unknown = good.clone();
    unknown["append_debug_footer"] = json!(true);
    for bad in [missing, unknown, edit(1, true, Some(&"x".repeat(65)))] {
        assert_eq!(page.put(&bad).await.0, StatusCode::BAD_REQUEST, "{bad}");
    }
    assert_eq!(page.read().await, before);

    page.path = page.path.replace(&chat, &Uuid::new_v4().to_string());
    assert_eq!(page.put(&good).await.0, StatusCode::NOT_FOUND);
    route.shutdown().await;
}
