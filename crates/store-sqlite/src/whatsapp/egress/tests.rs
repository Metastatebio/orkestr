use super::*;

mod proof;
pub(crate) use proof::downgrade_empty_delivery_proof;

pub(crate) struct Case {
    pub(crate) store: Store,
    pub(crate) handle: Store,
    pub(crate) db_path: std::path::PathBuf,
    pub(crate) credential: String,
    pub(crate) producer: AutomaticReplyProducer,
    pub(crate) input: Uuid,
    pub(crate) route: SendScope,
    pub(crate) peer: SenderPeer,
}
impl Case {
    pub(crate) async fn new() -> Self {
        use orkestr_v2_application::runtime::{
            ProductionSupervisorConfig, ProductionTakeover, ProviderKind,
        };
        let root = std::path::PathBuf::from(std::env::var_os("ORKESTR_V2_HOME").unwrap())
            .join(format!("whatsapp-egress-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let db_path = root.join("core.sqlite3");
        let store = crate::test_template::open(&db_path).await;
        let conversation = store
            .setup("synthetic-owner", "synthetic-hash")
            .await
            .unwrap();
        let owner = store
            .credentials("synthetic-owner")
            .await
            .unwrap()
            .unwrap()
            .0;
        let credential = "ab".repeat(32);
        store.save_session(&credential, &owner).await.unwrap();
        let handle = store
            .authorize_supervisor(
                &credential,
                ProductionSupervisorConfig {
                    provider: ProviderKind::Codex,
                    namespace: "synthetic-subscription".into(),
                    supervisor_key: "deep-supervisor".into(),
                    takeover: ProductionTakeover::First,
                },
            )
            .await
            .unwrap();
        let producer = handle
            .bind_automatic_reply_route(
                &credential,
                &conversation,
                Uuid::new_v4(),
                "fixture-account",
                0,
            )
            .await
            .unwrap();
        store
            .set_automatic_reply_permission_authenticated(
                &credential,
                &conversation,
                &orkestr_v2_contracts::AutomaticReplyPermissionRequest {
                    route_id: producer.route_id(),
                    expected_route_generation: producer.route_generation(),
                    expected_permission_revision: 0,
                    request_key: "enable".into(),
                    enabled: true,
                },
            )
            .await
            .unwrap();
        let input = handle
            .register_automatic_reply_input(
                &credential,
                &producer,
                Uuid::new_v4(),
                "synthetic-input",
            )
            .await
            .unwrap()
            .input_id;
        let route = SendScope {
            binding_id: id("fixture-binding"),
            account_id: id("fixture-account"),
            chat_id: id("123@g.us"),
            chat_kind: "group".to_owned(),
        };
        let peer = SenderPeer {
            account_id: route.account_id.clone(),
            grant_id: id("fixture-peer"),
            epoch: 1,
        };
        sqlx::query(
            "INSERT INTO whatsapp_transport_accounts(account_id,peer_id,session_epoch,enabled,session_active)
             VALUES('fixture-account','fixture-peer','0000000000000000001',1,1);
             INSERT INTO whatsapp_sender_accounts(account_id,epoch,owner_kind,state)
             VALUES('fixture-account',0,'core','inactive');",
        )
        .execute(&store.pool).await.unwrap();
        sqlx::query(
            "INSERT INTO whatsapp_ingress_bindings(binding_id,account_id,chat_id,chat_kind,owner_id,
                conversation_id,state,pending_limit)
             VALUES('fixture-binding','fixture-account','123@g.us','group',?,?,'enabled',8)",
        )
        .bind(owner.to_string()).bind(conversation.to_string()).execute(&store.pool).await.unwrap();
        sqlx::query(
            "INSERT INTO whatsapp_egress_bindings(binding_id,owner_id,conversation_id,account_id,
                chat_id,chat_kind,generation,enabled)
             VALUES('fixture-binding',?,?,'fixture-account','123@g.us','group',1,1)",
        )
        .bind(owner.to_string())
        .bind(conversation.to_string())
        .execute(&store.pool)
        .await
        .unwrap();
        store.install_whatsapp_sender(&peer).await.unwrap();
        store
            .record_whatsapp_sender_session(&peer, 1, SenderStatus::Ready)
            .await
            .unwrap();
        Self {
            store,
            handle,
            db_path,
            credential,
            producer,
            input,
            route,
            peer,
        }
    }

    pub(crate) async fn queue(&self, effect: &str, text: &str) -> Result<Vec<String>> {
        self.handle
            .queue_whatsapp_reply(
                &self.credential,
                &self.producer,
                self.input,
                &self.route,
                effect,
                &[ReplyPart {
                    action_json: serde_json::json!({"type": "message", "text": text}).to_string(),
                    file: None,
                }],
            )
            .await
    }

    pub(crate) async fn begin(
        &self,
        send: &str,
        provider: Option<&str>,
    ) -> Result<PendingDispatch> {
        self.handle
            .begin_whatsapp_attempt(&self.credential, &self.producer, &self.peer, send, provider)
            .await
    }

    pub(crate) async fn send(
        &self,
        pending: PendingDispatch,
        observed: &mut Vec<Dispatch>,
    ) -> Result<()> {
        self.handle
            .transmit_whatsapp(
                &self.credential,
                &self.producer,
                &self.peer,
                pending,
                |value| {
                    observed.push(value.clone());
                    Ok::<_, ()>(())
                },
            )
            .await?
            .unwrap();
        Ok(())
    }

    pub(crate) async fn replace_peer(&mut self) {
        self.store.retire_whatsapp_sender(&self.peer).await.unwrap();
        sqlx::query("UPDATE whatsapp_transport_accounts SET session_epoch='0000000000000000003'")
            .execute(&self.store.pool)
            .await
            .unwrap();
        self.peer.epoch = 3;
        self.store
            .install_whatsapp_sender(&self.peer)
            .await
            .unwrap();
        self.store
            .record_whatsapp_sender_session(&self.peer, 1, SenderStatus::Ready)
            .await
            .unwrap();
    }

    pub(crate) async fn state(&self, send: &str) -> String {
        sqlx::query_scalar("SELECT state FROM whatsapp_sends WHERE send_id=?")
            .bind(send)
            .fetch_one(&self.store.pool)
            .await
            .unwrap()
    }
}

fn id(value: &str) -> String {
    value.to_owned()
}

fn attempt_id(frame: &Dispatch) -> &str {
    &frame.attempt_id
}

#[tokio::test]
async fn lost_result_reconciles_only_a_durable_exact_provider_id() {
    for known in [true, false] {
        let mut f = Case::new().await;
        let send = f
            .queue("stable-effect", "fixture body")
            .await
            .unwrap()
            .remove(0);
        let provider = id("true_123@g.us_TEST");
        let mut writes = Vec::new();
        f.send(
            f.begin(&send, known.then_some(provider.as_str()))
                .await
                .unwrap(),
            &mut writes,
        )
        .await
        .unwrap();
        let old = f.peer.clone();
        f.replace_peer().await;
        assert_eq!(f.state(&send).await, "terminal_unknown");
        assert!(matches!(
            f.begin(&send, None).await,
            Err(RuntimeStoreError::Fenced)
        ));
        assert_eq!(
            f.queue("stable-effect", "fixture body").await.unwrap(),
            vec![send.clone()]
        );
        assert_eq!(
            f.queue("other-effect", "fixture body").await,
            Err(RuntimeStoreError::Conflict)
        );

        let ack = ProviderAck {
            chat_id: f.route.chat_id.clone(),
            provider_message_id: provider,
            observed_ms: 10,
            ack: 3,
        };
        assert_eq!(
            f.store.record_whatsapp_provider_ack(&old, &ack).await,
            Err(RuntimeStoreError::Fenced)
        );
        f.store
            .record_whatsapp_provider_ack(&f.peer, &ack)
            .await
            .unwrap();
        f.store
            .record_whatsapp_provider_ack(&f.peer, &ack)
            .await
            .unwrap();
        assert_eq!(
            f.state(&send).await,
            if known { "read" } else { "terminal_unknown" }
        );
        let counts: (i64, i64) =
            sqlx::query_as("SELECT count(*), count(attempt_id) FROM whatsapp_send_evidence")
                .fetch_one(&f.store.pool)
                .await
                .unwrap();
        assert_eq!(counts, (1, i64::from(known)));
        assert!(matches!(
            f.begin(&send, None).await,
            Err(RuntimeStoreError::Fenced)
        ));
        assert_eq!(writes.len(), 1);
    }
}

#[tokio::test]
async fn early_ack_joins_correlated_receipt_without_regression_or_replay() {
    let f = Case::new().await;
    let send = f
        .queue("stable-effect", "fixture body")
        .await
        .unwrap()
        .remove(0);
    let mut writes = Vec::new();
    f.send(f.begin(&send, None).await.unwrap(), &mut writes)
        .await
        .unwrap();
    let attempt = attempt_id(&writes[0]);
    let provider = id("true_123@g.us_TEST");
    f.store
        .record_whatsapp_provider_ack(
            &f.peer,
            &ProviderAck {
                chat_id: f.route.chat_id.clone(),
                provider_message_id: provider.clone(),
                observed_ms: 10,
                ack: 3,
            },
        )
        .await
        .unwrap();
    assert_eq!(f.state(&send).await, "in_flight");
    let receipt = CorrelatedOutcome::Receipt {
        id: id("receipt-1"),
        state: DeliveryState::Accepted,
        provider_message_id: Some(provider),
    };
    for observed in [20, 30] {
        f.store
            .record_whatsapp_outcome(&f.peer, &f.route, &send, attempt, observed, &receipt)
            .await
            .unwrap();
    }
    let continuation = f
        .handle
        .register_automatic_reply_input(
            &f.credential,
            &f.producer,
            Uuid::new_v4(),
            "force-start-continuation",
        )
        .await
        .unwrap();
    let replayed = f
        .handle
        .queue_whatsapp_reply(
            &f.credential,
            &f.producer,
            continuation.input_id,
            &f.route,
            "stable-effect",
            &[ReplyPart {
                action_json: serde_json::json!({"type":"message","text":"fixture body"})
                    .to_string(),
                file: None,
            }],
        )
        .await
        .unwrap();
    assert_eq!(replayed, vec![send.clone()]);
    assert_eq!(f.state(&send).await, "read");
    let matched: i64 =
        sqlx::query_scalar("SELECT count(*) FROM whatsapp_send_evidence WHERE attempt_id=?")
            .bind(attempt)
            .fetch_one(&f.store.pool)
            .await
            .unwrap();
    assert_eq!(matched, 2);
    assert!(matches!(
        f.begin(&send, None).await,
        Err(RuntimeStoreError::Fenced)
    ));
    assert_eq!(writes.len(), 1);
}

#[tokio::test]
async fn retry_after_reopen_requires_authoritative_pre_invocation_failure() {
    let mut f = Case::new().await;
    let send = f
        .queue("stable-effect", "fixture body")
        .await
        .unwrap()
        .remove(0);
    let mut writes = Vec::new();
    f.send(f.begin(&send, None).await.unwrap(), &mut writes)
        .await
        .unwrap();
    f.store
        .record_whatsapp_outcome(
            &f.peer,
            &f.route,
            &send,
            attempt_id(&writes[0]),
            10,
            &CorrelatedOutcome::Failure {
                code: "transport_unavailable".into(),
                dispatch: "not_attempted".into(),
                retryable_pre_invocation: true,
            },
        )
        .await
        .unwrap();
    assert_eq!(f.state(&send).await, "retry_wait");
    f.replace_peer().await;
    let reopened = Store::open(&f.db_path).await.unwrap();
    f.handle = f.handle.reattach_supervisor(&reopened).await.unwrap();
    f.store = reopened;
    sqlx::query("UPDATE whatsapp_sends SET retry_at_ms=0")
        .execute(&f.store.pool)
        .await
        .unwrap();
    let second = f.begin(&send, None).await.unwrap();
    assert!(matches!(
        f.begin(&send, None).await,
        Err(RuntimeStoreError::Fenced)
    ));
    f.send(second, &mut writes).await.unwrap();
    assert_ne!(attempt_id(&writes[0]), attempt_id(&writes[1]));
    let receipt = CorrelatedOutcome::Receipt {
        id: id("retry-accepted"),
        state: DeliveryState::Accepted,
        provider_message_id: Some(id("true_123@g.us_RETRY")),
    };
    f.store
        .record_whatsapp_outcome(
            &f.peer,
            &f.route,
            &send,
            attempt_id(&writes[1]),
            20,
            &receipt,
        )
        .await
        .unwrap();
    assert_eq!(f.state(&send).await, "accepted");
    assert_eq!(writes.len(), 2);
    assert!(matches!(
        f.begin(&send, None).await,
        Err(RuntimeStoreError::Fenced)
    ));
}

#[tokio::test]
async fn numbered_text_parts_queue_in_order_before_files() {
    let f = Case::new().await;
    let text = |body: &str| ReplyPart {
        action_json: serde_json::json!({"type": "message", "text": body}).to_string(),
        file: None,
    };
    let parts = [text("(1/2)\nfirst"), text("(2/2)\nsecond")];
    let ids = f
        .handle
        .queue_whatsapp_reply(
            &f.credential,
            &f.producer,
            f.input,
            &f.route,
            "parts",
            &parts,
        )
        .await
        .unwrap();
    assert_eq!(ids.len(), 2);
    let replay = f
        .handle
        .queue_whatsapp_reply(
            &f.credential,
            &f.producer,
            f.input,
            &f.route,
            "parts",
            &parts,
        )
        .await
        .unwrap();
    assert_eq!(replay, ids);
    let order: Vec<(i64, i64)> =
        sqlx::query_as("SELECT part_index,sequence FROM whatsapp_sends ORDER BY sequence")
            .fetch_all(&f.store.pool)
            .await
            .unwrap();
    assert_eq!(order, vec![(0, 1), (1, 2)]);
    let empty = [text("first"), text("")];
    assert_eq!(
        f.handle
            .queue_whatsapp_reply(
                &f.credential,
                &f.producer,
                f.input,
                &f.route,
                "empty",
                &empty
            )
            .await,
        Err(RuntimeStoreError::InvalidInput)
    );
}

#[tokio::test]
async fn binding_generation_and_competing_legacy_reservation_are_fenced() {
    let f = Case::new().await;
    let send = f
        .queue("stable-effect", "fixture body")
        .await
        .unwrap()
        .remove(0);
    assert!(matches!(
        f.handle
            .reserve_automatic_reply(
                &f.credential,
                &f.producer,
                f.input,
                "legacy",
                b"fixture body"
            )
            .await,
        Err(RuntimeStoreError::Fenced)
    ));
    let pending = f.begin(&send, None).await.unwrap();
    sqlx::query("UPDATE whatsapp_ingress_bindings SET grant_generation=grant_generation+1")
        .execute(&f.store.pool)
        .await
        .unwrap();
    let mut writes = Vec::new();
    assert_eq!(
        f.send(pending, &mut writes).await,
        Err(RuntimeStoreError::Fenced)
    );
    assert!(writes.is_empty());
}

#[tokio::test]
async fn contradictory_proof_holds_the_send_and_retains_both_observations() {
    let f = Case::new().await;
    let send = f
        .queue("stable-effect", "fixture body")
        .await
        .unwrap()
        .remove(0);
    let mut writes = Vec::new();
    f.send(f.begin(&send, None).await.unwrap(), &mut writes)
        .await
        .unwrap();
    let attempt = attempt_id(&writes[0]);
    let refusal = CorrelatedOutcome::Failure {
        code: "transport_unavailable".into(),
        dispatch: "not_attempted".into(),
        retryable_pre_invocation: true,
    };
    f.store
        .record_whatsapp_outcome(&f.peer, &f.route, &send, attempt, 10, &refusal)
        .await
        .unwrap();
    let acceptance = CorrelatedOutcome::Receipt {
        id: id("receipt-conflict"),
        state: DeliveryState::Accepted,
        provider_message_id: Some(id("true_123@g.us_CONTRADICTION")),
    };
    assert_eq!(
        f.store
            .record_whatsapp_outcome(&f.peer, &f.route, &send, attempt, 20, &acceptance)
            .await,
        Err(RuntimeStoreError::Conflict),
    );
    assert_eq!(f.state(&send).await, "terminal_unknown");
    assert!(matches!(
        f.begin(&send, None).await,
        Err(RuntimeStoreError::Fenced)
    ));
    let evidence: i64 =
        sqlx::query_scalar("SELECT count(*) FROM whatsapp_send_evidence WHERE attempt_id=?")
            .bind(attempt)
            .fetch_one(&f.store.pool)
            .await
            .unwrap();
    assert_eq!(evidence, 2);
    assert_eq!(writes.len(), 1);
}

#[tokio::test]
async fn conflicting_provider_receipt_never_permits_a_second_transport_write() {
    let mut f = Case::new().await;
    let send = f
        .queue("stable-effect", "fixture body")
        .await
        .unwrap()
        .remove(0);
    let provider = "true_123@g.us_EXPECTED";
    let mut writes = Vec::new();
    f.send(f.begin(&send, Some(provider)).await.unwrap(), &mut writes)
        .await
        .unwrap();
    let attempt = attempt_id(&writes[0]).to_owned();
    let acceptance = CorrelatedOutcome::Receipt {
        id: id("receipt-conflict"),
        state: DeliveryState::Accepted,
        provider_message_id: Some(id("true_123@g.us_CONTRADICTORY")),
    };
    assert_eq!(
        f.store
            .record_whatsapp_outcome(&f.peer, &f.route, &send, &attempt, 10, &acceptance)
            .await,
        Err(RuntimeStoreError::Conflict),
    );
    assert_eq!(f.state(&send).await, "terminal_unknown");

    let reopened = Store::open(&f.db_path).await.unwrap();
    f.handle = f.handle.reattach_supervisor(&reopened).await.unwrap();
    f.store = reopened;
    let refusal = CorrelatedOutcome::Failure {
        code: "transport_unavailable".into(),
        dispatch: "not_attempted".into(),
        retryable_pre_invocation: true,
    };
    f.store
        .record_whatsapp_outcome(&f.peer, &f.route, &send, &attempt, 20, &refusal)
        .await
        .unwrap();
    sqlx::query("UPDATE whatsapp_sends SET retry_at_ms=0 WHERE send_id=? AND state='retry_wait'")
        .bind(&send)
        .execute(&f.store.pool)
        .await
        .unwrap();
    match f.begin(&send, Some("true_123@g.us_SECOND")).await {
        Ok(pending) => f.send(pending, &mut writes).await.unwrap(),
        Err(RuntimeStoreError::Fenced) => {}
        Err(error) => panic!("unexpected retry error: {error:?}"),
    }
    assert_eq!(writes.len(), 1);
    assert_eq!(f.state(&send).await, "terminal_unknown");

    f.replace_peer().await;
    let ack = ProviderAck {
        chat_id: f.route.chat_id.clone(),
        provider_message_id: id(provider),
        observed_ms: 30,
        ack: 3,
    };
    f.store
        .record_whatsapp_provider_ack(&f.peer, &ack)
        .await
        .unwrap();
    assert_eq!(f.state(&send).await, "terminal_unknown");
    let evidence: Vec<String> = sqlx::query_scalar(
        "SELECT outcome FROM whatsapp_send_evidence WHERE attempt_id=? ORDER BY observed_ms",
    )
    .bind(&attempt)
    .fetch_all(&f.store.pool)
    .await
    .unwrap();
    assert_eq!(evidence, ["accepted", "not_attempted", "read"]);
}

async fn assert_unknown_holds_after_not_attempted(first_dispatch: Option<&str>) {
    let mut f = Case::new().await;
    let send = f
        .queue("stable-effect", "fixture body")
        .await
        .unwrap()
        .remove(0);
    let mut writes = Vec::new();
    f.send(f.begin(&send, None).await.unwrap(), &mut writes)
        .await
        .unwrap();
    let attempt = attempt_id(&writes[0]).to_owned();
    if let Some(dispatch) = first_dispatch {
        f.store
            .record_whatsapp_outcome(
                &f.peer,
                &f.route,
                &send,
                &attempt,
                10,
                &CorrelatedOutcome::Failure {
                    code: "transport_timeout".into(),
                    dispatch: dispatch.into(),
                    retryable_pre_invocation: false,
                },
            )
            .await
            .unwrap();
    } else {
        f.store
            .record_whatsapp_sender_session(&f.peer, 2, SenderStatus::Disconnected)
            .await
            .unwrap();
    }
    assert_eq!(f.state(&send).await, "terminal_unknown");

    let result = f
        .store
        .record_whatsapp_outcome(
            &f.peer,
            &f.route,
            &send,
            &attempt,
            20,
            &CorrelatedOutcome::Failure {
                code: "transport_unavailable".into(),
                dispatch: "not_attempted".into(),
                retryable_pre_invocation: true,
            },
        )
        .await;
    f.replace_peer().await;
    sqlx::query("UPDATE whatsapp_sends SET retry_at_ms=0 WHERE send_id=? AND state='retry_wait'")
        .bind(&send)
        .execute(&f.store.pool)
        .await
        .unwrap();
    match f.begin(&send, None).await {
        Ok(pending) => f.send(pending, &mut writes).await.unwrap(),
        Err(RuntimeStoreError::Fenced) => {}
        Err(error) => panic!("unexpected retry error: {error:?}"),
    }
    assert_eq!(writes.len(), 1);
    assert_eq!(result, Err(RuntimeStoreError::Conflict));
    let (state, conflict, attempt_state): (String, bool, String) = sqlx::query_as(
        "SELECT s.state,s.evidence_conflict,a.state FROM whatsapp_sends s
         JOIN whatsapp_send_attempts a USING(send_id) WHERE a.attempt_id=?",
    )
    .bind(&attempt)
    .fetch_one(&f.store.pool)
    .await
    .unwrap();
    assert_eq!(state, "terminal_unknown");
    assert!(conflict);
    assert_eq!(attempt_state, "unknown");
    let evidence: Vec<String> = sqlx::query_scalar(
        "SELECT json_extract(observation_json,'$.dispatch') FROM whatsapp_send_evidence
         WHERE attempt_id=? ORDER BY observed_ms",
    )
    .bind(&attempt)
    .fetch_all(&f.store.pool)
    .await
    .unwrap();
    let expected: Vec<_> = first_dispatch
        .into_iter()
        .chain(["not_attempted"])
        .collect();
    assert_eq!(evidence, expected);
}

#[tokio::test]
async fn correlated_unknown_then_not_attempted_never_retries() {
    assert_unknown_holds_after_not_attempted(Some("unknown")).await;
}

#[tokio::test]
async fn confirmed_not_sent_then_not_attempted_never_retries() {
    assert_unknown_holds_after_not_attempted(Some("confirmed_not_sent")).await;
}

#[tokio::test]
async fn disconnected_session_then_not_attempted_never_retries() {
    assert_unknown_holds_after_not_attempted(None).await;
}

/// Reverse the unused egress schema before an isolated fixture rewinds 0142.
pub(crate) async fn downgrade_empty_egress(conn: &mut SqliteConnection) {
    crate::mcp_oauth::tests::downgrade_empty_mcp_oauth(conn).await;
    use sha2::{Digest, Sha384};
    const FORWARD: &[u8] = include_bytes!("../../../migrations/0143_whatsapp_egress.sql");
    const PIN: &str = include_str!("../../../migrations-down/0143_whatsapp_egress.sha384");
    let (version, checksum): (i64, Vec<u8>) = sqlx::query_as(
        "SELECT version,checksum FROM _sqlx_migrations ORDER BY version DESC LIMIT 1",
    )
    .fetch_one(&mut *conn)
    .await
    .unwrap();
    let expected = Sha384::digest(FORWARD);
    assert_eq!(version, 143);
    assert_eq!(checksum.as_slice(), expected.as_slice());
    assert_eq!(format!("{expected:x}\n"), PIN);
    let guards: serde_json::Value = serde_json::from_str(include_str!(
        "../../../migrations-down/0143_whatsapp_egress.guards.json"
    ))
    .unwrap();
    for guard in guards["must_be_empty"].as_array().unwrap() {
        let used: bool = sqlx::query_scalar(&format!(
            "SELECT EXISTS(SELECT 1 FROM {})",
            guard.as_str().unwrap()
        ))
        .fetch_one(&mut *conn)
        .await
        .unwrap();
        assert!(!used);
    }
    sqlx::raw_sql(include_str!(
        "../../../migrations-down/0143_whatsapp_egress.down.sql"
    ))
    .execute(&mut *conn)
    .await
    .unwrap();
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version=143")
        .execute(conn)
        .await
        .unwrap();
}
