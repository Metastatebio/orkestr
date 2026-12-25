//! A WhatsApp message Core took starts its execution window with nobody
//! signed in: no browser session exists in these tests, only the egress
//! service's machine credential.
use super::*;
use orkestr_v2_contracts::whatsapp_transport::ingress::IngressDisposition;
use orkestr_v2_contracts::whatsapp_transport::{InboundChange, WireId};
use orkestr_v2_store_sqlite::whatsapp_ingress::{
    BindingScope, ChatKind, Completion, EventKind, Observation, Session,
};

/// "Within seconds", below the dispatcher's pass without a wake.
const SOON: Duration = Duration::from_secs(4);

impl Harness {
    /// Server state with the execution window runtime; its manager is absent,
    /// so a window opens in Core and then fails, which is all these tests need.
    async fn window_app(&self) -> crate::AppState {
        let (owner, _) = self
            .store
            .credentials("synthetic-owner")
            .await
            .unwrap()
            .unwrap();
        let conversation: String = sqlx::query_scalar(
            "SELECT conversation_id FROM whatsapp_ingress_bindings WHERE binding_id=?",
        )
        .bind(BINDING)
        .fetch_one(&mut self.db().await)
        .await
        .unwrap();
        let config: crate::beta_config::BetaConfig = serde_json::from_value(json!({
            "schema_version":1,"owner_id":owner,"conversation_id":conversation,
            "manager_socket":self.pki.path("absent-manager.sock"),
            "launcher":"/opt/synthetic/launcher","launcher_sha256":"a".repeat(64),
            "workspace":"/srv/synthetic/workspace","namespace":"synthetic-intake",
            "supervisor_key":"synthetic-intake-supervisor"
        }))
        .unwrap();
        crate::AppState::new(
            self.store.clone(),
            "synthetic-bootstrap-token-at-least-32-bytes".into(),
            "http://localhost".into(),
        )
        .unwrap()
        .with_beta_config(&config, &self.pki.dir, std::os::unix::process::parent_id())
        .unwrap()
    }

    /// One message through Core's WhatsApp intake; its input event.
    pub(super) async fn receive(&self, id: &str) -> String {
        let peer = self.pki.fingerprint("leaf");
        let epoch = self
            .store
            .begin_whatsapp_session(&peer, ACCOUNT)
            .await
            .unwrap();
        let session = Session {
            peer_id: &peer,
            account_id: ACCOUNT,
            epoch,
        };
        let binding = BindingScope {
            binding_id: BINDING,
            chat_id: CHAT,
            chat_kind: ChatKind::Group,
        };
        let reserved = self
            .store
            .reserve_whatsapp_ingress(
                &session,
                &binding,
                &Observation {
                    event_id: id,
                    provider_message_id: id,
                    sender_id: "owner@c.us",
                    from_me: false,
                    expects_media: false,
                    placeholder: false,
                    kind: EventKind::Message,
                    observed_at_ms: 1,
                    replay_only: false,
                },
            )
            .await
            .unwrap()
            .expect("capacity");
        let wire = |value: &str| WireId::try_from(value.to_owned()).unwrap();
        let (event, sender) = (wire(id), wire("owner@c.us"));
        let disposition = self
            .store
            .complete_whatsapp_ingress(
                &session,
                &binding,
                Completion {
                    event_id: &event,
                    provider_message_id: &event,
                    sender_id: &sender,
                    from_me: false,
                    sequence: reserved.sequence,
                    change: InboundChange::Message {
                        skipped: vec![],
                        text: "What is the answer?".into(),
                        attachments: vec![],
                        quote: None,
                    },
                },
            )
            .await
            .unwrap()
            .disposition;
        let IngressDisposition::Admitted { event_id, .. } = disposition else {
            panic!("not admitted: {disposition:?}");
        };
        event_id.to_string()
    }

    async fn window_opened(&self, event: &str) -> bool {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM execution_window_queue q JOIN execution_windows w
             ON w.id=q.window_id WHERE q.event_id=? AND q.state='dispatched')",
        )
        .bind(event)
        .fetch_one(&mut self.db().await)
        .await
        .unwrap()
    }

    async fn wait_opened(&self, event: &str) {
        tokio::time::timeout(SOON, async {
            while !self.window_opened(event).await {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the message's window opens within seconds");
    }

    async fn browser_sessions(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM auth_sessions WHERE token_hash!=?")
            .bind({
                use sha2::{Digest, Sha256};
                format!("{:x}", Sha256::digest(self.token.as_bytes()))
            })
            .fetch_one(&mut self.db().await)
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn a_message_starts_with_nobody_signed_in() {
    let h = Harness::new().await;
    // The route's enrollment creates the binding the window runtime names.
    h.start().await.shutdown().await;
    let app = h.window_app().await;
    let route = h.start_with_app(app.clone()).await;
    wait_authority(&route).await;
    // The dispatcher's first pass is over: only a wake starts this message.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(h.browser_sessions().await, 0);
    let event = h.receive("intake-event-1").await;
    h.wait_opened(&event).await;
    route.shutdown().await;
    let _ = app.shutdown_beta_window().await;
}

#[tokio::test]
async fn a_message_left_by_a_killed_process_starts_after_the_restart() {
    let h = Harness::new().await;
    h.start().await.shutdown().await;
    let event = h.receive("intake-event-1").await;
    // The killed process still holds the egress lease for up to a minute.
    let _killed = h
        .store
        .authorize_whatsapp_egress_supervisor(&h.token)
        .await
        .unwrap();
    assert_eq!(h.browser_sessions().await, 0);
    let app = h.window_app().await;
    let route = h.start_with_app(app.clone()).await;
    h.wait_opened(&event).await;
    assert!(
        route.egress().unwrap().shared().authority().is_none(),
        "it did not wait for the lease"
    );
    route.shutdown().await;
    let _ = app.shutdown_beta_window().await;
}

#[tokio::test]
async fn the_credential_is_lent_only_while_core_owns_the_route() {
    let h = Harness::new().await;
    h.start().await.shutdown().await;
    let app = h.window_app().await;
    let window = app.window_controller.clone().unwrap();
    let route = h.start_with_app(app.clone()).await;
    wait_authority(&route).await;
    assert!(window.has_dispatch_credential().await);
    // The reversal commits while this process still runs.
    let handed_back = h
        .store
        .switch_all_whatsapp_routes_to_legacy(None)
        .await
        .unwrap();
    assert!(
        matches!(
            handed_back,
            orkestr_v2_store_sqlite::whatsapp_switch::ReversalOutcome::Reversed { .. }
        ),
        "{handed_back:?}"
    );
    assert!(!window.has_dispatch_credential().await, "handed back");
    route.shutdown().await;
    h.select("legacy");
    let route = h.start_with_app(app.clone()).await;
    assert!(route.egress().is_none());
    assert!(!window.has_dispatch_credential().await, "Legacy");
    route.shutdown().await;
    let _ = app.shutdown_beta_window().await;
}

#[tokio::test]
async fn a_revoked_session_is_refused_for_good() {
    let h = Harness::new().await;
    h.start().await.shutdown().await;
    let app = h.window_app().await;
    let window = app.window_controller.clone().unwrap();
    sqlx::query("DELETE FROM auth_sessions")
        .execute(&mut h.db().await)
        .await
        .unwrap();
    let route = h.start_with_app(app.clone()).await;
    tokio::time::timeout(SOON, async {
        loop {
            // Another loan of the same token changes nothing once refused.
            window.lend_dispatch_credential(&h.token, ACCOUNT);
            if !window.has_dispatch_credential().await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the refused token stays refused");
    route.shutdown().await;
    let _ = app.shutdown_beta_window().await;
}
