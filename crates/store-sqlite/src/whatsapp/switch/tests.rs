//! WhatsApp ownership and session recovery over synthetic data: enrolling
//! every binding at once, Core taking the account once, restarts, and a leaf
//! reconnect. Store reopens stand in for a Core restart. The single test
//! transport records every physical write, so duplicates show as extra
//! entries.
use super::*;
use crate::whatsapp::egress::{
    AckCorrelation, CorrelatedOutcome, DeliveryState, Dispatch, ProviderAck, ReplyPart, SendScope,
    SenderPeer, SenderStatus,
};
use crate::whatsapp::ingress::{
    BindingScope, ChatKind, Completion, EventKind, Observation, Session,
};
use crate::{AutomaticReplyConsumption, AutomaticReplyProducer, AutomaticReplyReservationResult};
use orkestr_v2_application::runtime::RuntimeStoreError;
use orkestr_v2_contracts::whatsapp_transport::ingress::IngressDisposition;
use orkestr_v2_contracts::whatsapp_transport::{InboundChange, WireId};
use orkestr_v2_contracts::ConversationId;
use uuid::Uuid;

const ACCOUNT: &str = "fixture-sender";
const BINDINGS: usize = 76;

fn peer_id() -> String {
    format!("{:x}", Sha256::digest(b"synthetic leaf certificate"))
}

fn chat(index: usize) -> String {
    format!("fixture-group-{index:03}@g.us")
}

fn binding(index: usize) -> String {
    format!("fixture-binding-{index:03}")
}

fn wire(value: &str) -> WireId {
    value.to_owned().try_into().unwrap()
}

struct Rehearsal {
    _scratch: crate::capability_registry::tests::Scratch,
    path: std::path::PathBuf,
    store: Store,
    owner: OwnerId,
    conversations: Vec<ConversationId>,
    manifest: RouteManifest,
}

impl Rehearsal {
    async fn new() -> Self {
        let scratch = crate::capability_registry::tests::Scratch::new();
        let path = scratch.db();
        let store = Store::open(&path).await.unwrap();
        let home = store
            .setup("synthetic-owner", "synthetic-hash")
            .await
            .unwrap();
        let (owner, _) = store.credentials("synthetic-owner").await.unwrap().unwrap();
        let mut conversations = vec![home];
        for _ in 1..BINDINGS {
            let id = Uuid::new_v4();
            sqlx::query("INSERT INTO conversations(id,owner_id,standalone) VALUES(?,?,1)")
                .bind(id.to_string())
                .bind(owner.to_string())
                .execute(&store.pool)
                .await
                .unwrap();
            conversations.push(ConversationId(id));
        }
        let manifest = RouteManifest {
            format: MANIFEST_FORMAT.into(),
            account_id: ACCOUNT.into(),
            peer_id: peer_id(),
            peer_rotation_from: None,
            owner_id: owner.to_string(),
            default_egress_policy: None,
            bindings: conversations
                .iter()
                .enumerate()
                .map(|(index, conversation)| ManifestBinding {
                    binding_id: binding(index),
                    chat_id: chat(index),
                    chat_kind: ManifestChatKind::Group,
                    conversation_id: conversation.to_string(),
                    pending_limit: 8,
                    attachments_enabled: true,
                    instructions_path: None,
                    label_owner: false,
                    egress_policy: None,
                    aliases: vec![
                        alias("owner@c.us", "owner", ManifestRole::Owner, "Owner"),
                        alias("owner@lid", "owner", ManifestRole::Owner, "Owner"),
                        alias(
                            &format!("member-{index}@lid"),
                            &format!("member-{index}"),
                            ManifestRole::Member,
                            "Participant",
                        ),
                    ],
                })
                .collect(),
        };
        Self {
            _scratch: scratch,
            path,
            store,
            owner,
            conversations,
            manifest,
        }
    }

    async fn reopen(&mut self) {
        self.store.close().await;
        self.store = Store::open(&self.path).await.unwrap();
    }

    async fn take(&self) -> SwitchOutcome {
        self.store.take_whatsapp_route(ACCOUNT).await.unwrap()
    }

    async fn report(&self) -> RouteReport {
        self.store.whatsapp_route_report(ACCOUNT).await.unwrap()
    }

    async fn session(&self) -> Result<u64> {
        self.store.begin_whatsapp_session(&peer_id(), ACCOUNT).await
    }

    async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sql)
            .fetch_one(&self.store.pool)
            .await
            .unwrap()
    }

    async fn drain_all(&self) -> usize {
        let mut drained = 0;
        for (owner, binding) in self.store.whatsapp_route_bindings(ACCOUNT).await.unwrap() {
            drained += self
                .store
                .drain_whatsapp_ingress(&owner, &binding)
                .await
                .unwrap()
                .len();
        }
        drained
    }
}

fn alias(sender: &str, participant: &str, role: ManifestRole, label: &str) -> ManifestAlias {
    ManifestAlias {
        sender_id: sender.into(),
        participant_id: participant.into(),
        role,
        label: label.into(),
    }
}

fn scope(index: usize) -> (String, String) {
    (binding(index), chat(index))
}

/// One leaf observation through the authenticated ingress calls.
struct Inbound {
    index: usize,
    event: String,
    provider: String,
    sender: String,
    text: String,
}

impl Inbound {
    fn owner(index: usize, n: usize) -> Self {
        Self {
            index,
            event: format!("event-{index}-{n}"),
            provider: format!("true_{index}_{n}_FIXTURE"),
            sender: "owner@c.us".into(),
            text: format!("synthetic input {n}"),
        }
    }

    async fn reserve(&self, store: &Store, epoch: u64) -> Result<Option<u64>> {
        let peer = peer_id();
        let (binding, chat) = scope(self.index);
        let session = Session {
            peer_id: &peer,
            account_id: ACCOUNT,
            epoch,
        };
        let scope = BindingScope {
            binding_id: &binding,
            chat_id: &chat,
            chat_kind: ChatKind::Group,
        };
        let observation = Observation {
            event_id: &self.event,
            provider_message_id: &self.provider,
            sender_id: &self.sender,
            from_me: false,
            expects_media: false,
            placeholder: false,
            kind: EventKind::Message,
            observed_at_ms: 1_000 + self.index as u64,
            replay_only: false,
        };
        Ok(store
            .reserve_whatsapp_ingress(&session, &scope, &observation)
            .await?
            .map(|reserved| reserved.sequence))
    }

    async fn complete(
        &self,
        store: &Store,
        epoch: u64,
        sequence: u64,
    ) -> Result<IngressDisposition> {
        let peer = peer_id();
        let (binding, chat) = scope(self.index);
        let session = Session {
            peer_id: &peer,
            account_id: ACCOUNT,
            epoch,
        };
        let scope = BindingScope {
            binding_id: &binding,
            chat_id: &chat,
            chat_kind: ChatKind::Group,
        };
        let (event, provider, sender) =
            (wire(&self.event), wire(&self.provider), wire(&self.sender));
        Ok(store
            .complete_whatsapp_ingress(
                &session,
                &scope,
                Completion {
                    event_id: &event,
                    provider_message_id: &provider,
                    sender_id: &sender,
                    from_me: false,
                    sequence,
                    change: InboundChange::Message {
                        skipped: vec![],
                        text: self.text.clone(),
                        quote: None,
                        attachments: vec![],
                    },
                },
            )
            .await?
            .disposition)
    }

    async fn deliver(&self, store: &Store, epoch: u64) -> IngressDisposition {
        let sequence = self.reserve(store, epoch).await.unwrap().unwrap();
        self.complete(store, epoch, sequence).await.unwrap()
    }
}

fn admitted(disposition: &IngressDisposition) -> bool {
    matches!(disposition, IngressDisposition::Admitted { .. })
}

#[tokio::test]
async fn rehearsal_enrolls_every_binding_at_once_and_leaves_legacy_in_charge() {
    let f = Rehearsal::new().await;
    let receipt = f.store.enroll_whatsapp_route(&f.manifest).await.unwrap();
    assert_eq!(
        (receipt.bindings, receipt.created, receipt.unchanged),
        (BINDINGS, BINDINGS, 0)
    );
    assert_eq!(receipt.aliases_created, BINDINGS * 3);
    let replay = f.store.enroll_whatsapp_route(&f.manifest).await.unwrap();
    assert_eq!(
        (replay.created, replay.unchanged, replay.aliases_created),
        (0, BINDINGS, 0)
    );
    assert_eq!(replay.manifest_sha256, receipt.manifest_sha256);

    // A differing manifest is refused as a whole: the added binding is not written.
    let mut changed = f.manifest.clone();
    changed.bindings[5].conversation_id = f.conversations[6].to_string();
    changed.bindings.push(ManifestBinding {
        binding_id: "fixture-binding-extra".into(),
        chat_id: "fixture-group-extra@g.us".into(),
        ..f.manifest.bindings[0].clone()
    });
    assert!(matches!(
        f.store.enroll_whatsapp_route(&changed).await,
        Err(StoreError::Conflict)
    ));
    let mut second_owner = f.manifest.clone();
    second_owner.bindings[0].aliases[2].role = ManifestRole::Owner;
    second_owner.bindings[0].aliases[2].label = "Owner".into();
    assert!(matches!(second_owner.validate(), Err(StoreError::Invalid)));
    let mut other_peer = f.manifest.clone();
    other_peer.peer_id = "0".repeat(64);
    assert!(matches!(
        f.store.enroll_whatsapp_route(&other_peer).await,
        Err(StoreError::Conflict)
    ));

    let report = f.report().await;
    assert_eq!(report.owner.as_deref(), Some("legacy"));
    assert_eq!(
        (report.bindings_total, report.bindings_enabled),
        (BINDINGS as i64, BINDINGS as i64)
    );
    assert!(!report.transport_enabled && !report.session_active);
    assert_eq!(
        f.count("SELECT count(*) FROM whatsapp_egress_bindings WHERE enabled=1")
            .await,
        BINDINGS as i64
    );

    // Shadow leaf: no session, so it can neither observe nor send.
    assert!(matches!(f.session().await, Err(StoreError::NotFound)));
    let shadow = SenderPeer {
        account_id: ACCOUNT.into(),
        grant_id: peer_id(),
        epoch: 1,
    };
    assert_eq!(
        f.store.install_whatsapp_sender(&shadow).await,
        Err(RuntimeStoreError::Fenced)
    );
    assert_eq!(
        f.count("SELECT count(*) FROM whatsapp_ingress_events")
            .await,
        0
    );
    assert_eq!(f.count("SELECT count(*) FROM whatsapp_sends").await, 0);
}

#[tokio::test]
async fn enrollment_disables_preexisting_legacy_transport() {
    let f = Rehearsal::new().await;
    f.store.enroll_whatsapp_route(&f.manifest).await.unwrap();
    sqlx::query(
        "UPDATE whatsapp_transport_accounts SET enabled=1,session_active=1 WHERE account_id=?",
    )
    .bind(ACCOUNT)
    .execute(&f.store.pool)
    .await
    .unwrap();
    f.store.enroll_whatsapp_route(&f.manifest).await.unwrap();
    let report = f.report().await;
    assert_eq!(report.owner.as_deref(), Some("legacy"));
    assert!(!report.transport_enabled && !report.session_active);
    assert!(matches!(f.session().await, Err(StoreError::NotFound)));
}

#[tokio::test]
async fn peer_rotation_accepts_the_new_pin_and_fences_old_sessions() {
    let f = Rehearsal::new().await;
    f.store.enroll_whatsapp_route(&f.manifest).await.unwrap();
    f.take().await;
    let egress = Egress::new(&f).await;
    let old = egress.connect(&f).await;
    let old_epoch = old.epoch as u64;
    let intake = Inbound::owner(0, 1);
    let reserved = intake.reserve(&f.store, old_epoch).await.unwrap().unwrap();

    let mut rotated = f.manifest.clone();
    rotated.peer_id = "a".repeat(64);
    let unqualified_digest = rotated.digest();
    assert!(serde_json::to_value(&rotated)
        .unwrap()
        .get("peer_rotation_from")
        .is_none());
    rotated.peer_rotation_from = Some(f.manifest.peer_id.clone());
    assert_ne!(rotated.digest(), unqualified_digest);
    f.store.enroll_whatsapp_route(&rotated).await.unwrap();
    let report = f.report().await;
    assert_eq!(report.session_epoch.parse::<u64>().unwrap(), old_epoch + 1);
    assert!(report.transport_enabled && !report.session_active && !report.peer_connected);
    assert!(matches!(f.session().await, Err(StoreError::NotFound)));
    assert!(matches!(
        intake.complete(&f.store, old_epoch, reserved).await,
        Err(StoreError::NotFound)
    ));
    assert_eq!(
        f.store.retire_whatsapp_sender(&old).await,
        Err(RuntimeStoreError::Fenced)
    );

    // Replaying the rotation manifest preserves a newly authenticated session.
    let new_epoch = f
        .store
        .begin_whatsapp_session(&rotated.peer_id, ACCOUNT)
        .await
        .unwrap();
    assert!(new_epoch > old_epoch + 1);
    f.store.enroll_whatsapp_route(&rotated).await.unwrap();
    let report = f.report().await;
    assert!(report.session_active);
    assert_eq!(report.session_epoch.parse::<u64>().unwrap(), new_epoch);
}

#[tokio::test]
async fn peer_rotation_refuses_a_mismatched_or_missing_old_pin() {
    let f = Rehearsal::new().await;
    f.store.enroll_whatsapp_route(&f.manifest).await.unwrap();
    f.take().await;
    let epoch = f.session().await.unwrap();

    let mut rotated = f.manifest.clone();
    rotated.peer_id = "a".repeat(64);
    for old in [None, Some("b".repeat(64))] {
        rotated.peer_rotation_from = old;
        assert!(matches!(
            f.store.enroll_whatsapp_route(&rotated).await,
            Err(StoreError::Conflict)
        ));
    }
    let report = f.report().await;
    assert!(report.session_active);
    assert_eq!(report.session_epoch.parse::<u64>().unwrap(), epoch);
    assert!(matches!(
        f.store
            .begin_whatsapp_session(&rotated.peer_id, ACCOUNT)
            .await,
        Err(StoreError::NotFound)
    ));
}

#[tokio::test]
async fn rehearsal_concurrent_switch_attempts_select_one_writer() {
    let f = Rehearsal::new().await;
    f.store.enroll_whatsapp_route(&f.manifest).await.unwrap();
    let attempts = (0..6).map(|_| {
        let store = f.store.clone();
        tokio::spawn(async move { store.take_whatsapp_route(ACCOUNT).await })
    });
    let mut switched = 0;
    for attempt in attempts {
        match attempt.await.unwrap().unwrap() {
            SwitchOutcome::Switched { .. } => switched += 1,
            SwitchOutcome::Unchanged => {}
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(switched, 1);
    assert_eq!(f.report().await.owner.as_deref(), Some("core"));
}

#[tokio::test]
async fn rehearsal_inbound_crosses_the_cut_and_restarts_without_loss_or_duplicate() {
    let mut f = Rehearsal::new().await;
    f.store.enroll_whatsapp_route(&f.manifest).await.unwrap();
    assert!(matches!(f.take().await, SwitchOutcome::Switched { .. }));
    assert_eq!(f.drain_all().await, 0);
    let first = f.session().await.unwrap();
    let batch: Vec<_> = [0, 37, 75]
        .into_iter()
        .map(|index| Inbound::owner(index, 1))
        .collect();
    for input in &batch {
        assert!(admitted(&input.deliver(&f.store, first).await));
    }
    // Reconnect after a Core restart: the leaf replays the same provider events.
    f.reopen().await;
    let second = f.session().await.unwrap();
    assert!(second > first);
    assert!(matches!(
        batch[0].reserve(&f.store, first).await,
        Err(StoreError::NotFound)
    ));
    for input in &batch {
        let sequence = input.reserve(&f.store, second).await.unwrap().unwrap();
        assert_eq!(sequence, 1);
        assert!(admitted(
            &input.complete(&f.store, second, sequence).await.unwrap()
        ));
    }
    assert_eq!(f.count("SELECT count(*) FROM messages").await, 3);

    // A message reserved but not completed at a restart stays in Core custody.
    let pending = Inbound::owner(10, 2);
    let pending_sequence = pending.reserve(&f.store, second).await.unwrap().unwrap();
    f.reopen().await;
    assert_eq!(f.take().await, SwitchOutcome::Unchanged);
    let waiting = f.report().await;
    assert_eq!(waiting.ingress.get("reserved"), Some(&1));
    assert_eq!(waiting.ingress_unsettled(), 1);

    // The next session replays the pending event under its original identity.
    let third = f.session().await.unwrap();
    assert!(matches!(
        pending.complete(&f.store, second, pending_sequence).await,
        Err(StoreError::NotFound)
    ));
    assert_eq!(
        pending.reserve(&f.store, third).await.unwrap(),
        Some(pending_sequence)
    );
    assert!(admitted(
        &pending
            .complete(&f.store, third, pending_sequence)
            .await
            .unwrap()
    ));
    assert!(admitted(
        &Inbound::owner(10, 3).deliver(&f.store, third).await
    ));
    f.drain_all().await;
    assert_eq!(f.count("SELECT count(*) FROM messages").await, 5);
    assert_eq!(f.report().await.ingress_unsettled(), 0);
    let duplicates = f
        .count(
            "SELECT count(*) FROM (SELECT binding_id,provider_message_id FROM whatsapp_ingress_events
             GROUP BY 1,2 HAVING count(*)>1)",
        )
        .await;
    assert_eq!(duplicates, 0);
}

/// Producer authority for the home conversation, routed through binding 0.
struct Egress {
    handle: Store,
    credential: String,
    producer: AutomaticReplyProducer,
    route: SendScope,
}

impl Egress {
    async fn new(f: &Rehearsal) -> Self {
        use orkestr_v2_application::runtime::{
            ProductionSupervisorConfig, ProductionTakeover, ProviderKind,
        };
        let credential = "cd".repeat(32);
        f.store.save_session(&credential, &f.owner).await.unwrap();
        let handle = f
            .store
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
                &f.conversations[0],
                Uuid::new_v4(),
                ACCOUNT,
                0,
            )
            .await
            .unwrap();
        f.store
            .set_automatic_reply_permission_authenticated(
                &credential,
                &f.conversations[0],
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
        Self {
            handle,
            credential,
            producer,
            route: SendScope {
                binding_id: binding(0),
                account_id: ACCOUNT.into(),
                chat_id: chat(0),
                chat_kind: "group".into(),
            },
        }
    }

    async fn input(&self, identity: &str) -> Uuid {
        self.handle
            .register_automatic_reply_input(
                &self.credential,
                &self.producer,
                Uuid::new_v4(),
                identity,
            )
            .await
            .unwrap()
            .input_id
    }

    async fn queue(
        &self,
        input: Uuid,
        effect: &str,
    ) -> std::result::Result<Vec<String>, RuntimeStoreError> {
        self.handle
            .queue_whatsapp_reply(
                &self.credential,
                &self.producer,
                input,
                &self.route,
                effect,
                &[ReplyPart {
                    action_json: serde_json::json!({"type":"message","text":effect}).to_string(),
                    file: None,
                }],
            )
            .await
    }

    async fn connect(&self, f: &Rehearsal) -> SenderPeer {
        let epoch = f.session().await.unwrap();
        let peer = SenderPeer {
            account_id: ACCOUNT.into(),
            grant_id: peer_id(),
            epoch: epoch as i64,
        };
        f.store.install_whatsapp_sender(&peer).await.unwrap();
        f.store
            .record_whatsapp_sender_session(&peer, 1, SenderStatus::Ready)
            .await
            .unwrap();
        peer
    }

    async fn transmit(
        &self,
        peer: &SenderPeer,
        send: &str,
        provider: Option<&str>,
        wire: &mut Vec<Dispatch>,
    ) -> std::result::Result<(), RuntimeStoreError> {
        let pending = self
            .handle
            .begin_whatsapp_attempt(&self.credential, &self.producer, peer, send, provider)
            .await?;
        self.handle
            .transmit_whatsapp(
                &self.credential,
                &self.producer,
                peer,
                pending,
                |dispatch| {
                    wire.push(dispatch.clone());
                    Ok::<_, ()>(())
                },
            )
            .await?
            .unwrap();
        Ok(())
    }
}

async fn send_state(f: &Rehearsal, send: &str) -> String {
    sqlx::query_scalar("SELECT state FROM whatsapp_sends WHERE send_id=?")
        .bind(send)
        .fetch_one(&f.store.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn rehearsal_legacy_reservation_holds_the_cut_until_its_outcome() {
    let f = Rehearsal::new().await;
    f.store.enroll_whatsapp_route(&f.manifest).await.unwrap();
    let egress = Egress::new(&f).await;
    let legacy_input = egress.input("legacy-before-cut").await;
    let reserved = egress
        .handle
        .reserve_automatic_reply(
            &egress.credential,
            &egress.producer,
            legacy_input,
            "legacy",
            b"legacy reply",
        )
        .await
        .unwrap();
    let AutomaticReplyReservationResult::Reserved(reservation) = reserved else {
        panic!("expected a fresh legacy reservation");
    };
    // The cut refuses while the previous sender may still write.
    assert_eq!(
        f.take().await,
        SwitchOutcome::Refused {
            reason: "legacy_in_flight"
        }
    );
    assert_eq!(f.report().await.owner.as_deref(), Some("legacy"));
    let consumed = egress
        .handle
        .consume_automatic_reply(&egress.credential, reservation)
        .await
        .unwrap();
    assert!(matches!(consumed, AutomaticReplyConsumption::Deliver(_)));
    assert!(matches!(f.take().await, SwitchOutcome::Switched { .. }));
    // Each input keeps the one path that reserved it first.
    assert_eq!(
        egress.queue(legacy_input, "legacy-effect").await,
        Err(RuntimeStoreError::Fenced)
    );
    let fresh = egress.input("after-cut").await;
    assert!(matches!(
        egress
            .handle
            .reserve_automatic_reply(
                &egress.credential,
                &egress.producer,
                fresh,
                "legacy-late",
                b"late"
            )
            .await,
        Err(RuntimeStoreError::Fenced)
    ));
    assert_eq!(egress.queue(fresh, "core-effect").await.unwrap().len(), 1);
}

#[tokio::test]
async fn rehearsal_outbound_is_exactly_once_across_reconnects() {
    let f = Rehearsal::new().await;
    f.store.enroll_whatsapp_route(&f.manifest).await.unwrap();
    let egress = Egress::new(&f).await;
    assert!(matches!(f.take().await, SwitchOutcome::Switched { .. }));
    let mut wire = Vec::new();

    // A: dispatched with a qualified provider ID, then the leaf drops before the result.
    let a_input = egress.input("reply-a").await;
    let a = egress.queue(a_input, "effect-a").await.unwrap().remove(0);
    let first = egress.connect(&f).await;
    egress
        .transmit(&first, &a, Some("true_fixture-group-000@g.us_A"), &mut wire)
        .await
        .unwrap();
    f.store.retire_whatsapp_sender(&first).await.unwrap();
    assert_eq!(send_state(&f, &a).await, "terminal_unknown");
    // Reconnect under a new epoch. The provider ACK settles A.
    let second = egress.connect(&f).await;
    assert!(second.epoch > first.epoch);
    for ack in [1, 2] {
        f.store
            .record_whatsapp_provider_ack(
                &second,
                &ProviderAck {
                    chat_id: chat(0),
                    provider_message_id: "true_fixture-group-000@g.us_A".into(),
                    observed_ms: 10 * ack,
                    ack,
                },
            )
            .await
            .unwrap();
    }
    assert_eq!(send_state(&f, &a).await, "delivered");
    assert!(egress.transmit(&second, &a, None, &mut wire).await.is_err());

    // B: dispatched without a provider ID; retiring the peer keeps
    // the uncertain attempt available for a late correlated ACK.
    let b_input = egress.input("reply-b").await;
    let b = egress.queue(b_input, "effect-b").await.unwrap().remove(0);
    egress.transmit(&second, &b, None, &mut wire).await.unwrap();
    let b_attempt = wire.last().unwrap().attempt_id.clone();

    f.store.retire_whatsapp_sender(&second).await.unwrap();
    assert_eq!(send_state(&f, &b).await, "terminal_unknown");
    let waiting = f.report().await;
    assert_eq!(waiting.sends_unsettled(), 1);
    assert_eq!(waiting.unresolved_attempts, 1);
    // No other path can answer the same input.
    assert!(matches!(
        egress
            .handle
            .reserve_automatic_reply(
                &egress.credential,
                &egress.producer,
                b_input,
                "other-path",
                b"retry"
            )
            .await,
        Err(RuntimeStoreError::Fenced)
    ));
    let third = egress.connect(&f).await;
    // The leaf's durable correlation from B's epoch settles B under the new epoch.
    let correlation = AckCorrelation {
        binding_id: binding(0),
        send_id: b.clone(),
        attempt_id: b_attempt.clone(),
    };
    let b_ack = |provider: &str| ProviderAck {
        chat_id: chat(0),
        provider_message_id: provider.into(),
        observed_ms: 30,
        ack: 2,
    };
    f.store
        .record_whatsapp_correlated_ack(
            &third,
            &correlation,
            &b_ack("true_fixture-group-000@g.us_B"),
        )
        .await
        .unwrap();
    assert_eq!(send_state(&f, &b).await, "delivered");
    // A second, different provider ID for the same attempt is contradictory evidence.
    assert_eq!(
        f.store
            .record_whatsapp_correlated_ack(
                &third,
                &correlation,
                &b_ack("true_fixture-group-000@g.us_X")
            )
            .await,
        Err(RuntimeStoreError::Conflict)
    );
    assert_eq!(send_state(&f, &b).await, "delivered");
    // A replay of B reuses its send ID and writes nothing.
    assert_eq!(
        egress.queue(b_input, "effect-b").await.unwrap(),
        vec![b.clone()]
    );
    assert!(egress.transmit(&third, &b, None, &mut wire).await.is_err());

    let sent: Vec<_> = wire
        .iter()
        .map(|dispatch| dispatch.send_id.as_str())
        .collect();
    assert_eq!(sent, vec![a.as_str(), b.as_str()]);
    let report = f.report().await;
    assert_eq!(report.sends.get("delivered"), Some(&2));
    assert_eq!(report.sends.get("refused"), None);
    assert_eq!(
        (report.sends_unsettled(), report.unresolved_attempts),
        (0, 0)
    );
}

async fn age_send(f: &Rehearsal, send: &str, seconds: i64) {
    sqlx::query(
        "UPDATE whatsapp_sends SET updated_ms=(unixepoch()-?1)*1000,
            created_ms=(unixepoch()-?1)*1000 WHERE send_id=?2",
    )
    .bind(seconds)
    .bind(send)
    .execute(&f.store.pool)
    .await
    .unwrap();
}

/// The leaf reported the send as unclear and then found WhatsApp's ACK for it.
#[tokio::test]
async fn an_unclear_send_settled_by_its_ack_frees_the_chat_without_a_notice() {
    let f = Rehearsal::new().await;
    f.store.enroll_whatsapp_route(&f.manifest).await.unwrap();
    f.take().await;
    let egress = Egress::new(&f).await;
    let peer = egress.connect(&f).await;
    let mut wire = vec![];
    let b_input = egress.input("reply-b").await;
    let b = egress.queue(b_input, "effect-b").await.unwrap().remove(0);
    egress.transmit(&peer, &b, None, &mut wire).await.unwrap();
    let attempt = wire[0].attempt_id.clone();
    let c_input = egress.input("reply-c").await;
    let c = egress.queue(c_input, "effect-c").await.unwrap().remove(0);
    let provider = "true_fixture-group-000@g.us_B";
    f.store
        .record_whatsapp_outcome(
            &peer,
            &egress.route,
            &b,
            &attempt,
            10,
            &CorrelatedOutcome::Failure {
                code: "transport_unavailable".into(),
                dispatch: "unknown".into(),
                retryable_pre_invocation: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(send_state(&f, &b).await, "terminal_unknown");
    assert_eq!(
        egress.transmit(&peer, &c, None, &mut wire).await,
        Err(RuntimeStoreError::Fenced)
    );

    // The leaf reports the receipt first and then the raw ACK.
    f.store
        .record_whatsapp_outcome(
            &peer,
            &egress.route,
            &b,
            &attempt,
            20,
            &CorrelatedOutcome::Receipt {
                id: "receipt-b".into(),
                state: DeliveryState::Accepted,
                provider_message_id: Some(provider.into()),
            },
        )
        .await
        .unwrap();
    f.store
        .record_whatsapp_correlated_ack(
            &peer,
            &AckCorrelation {
                binding_id: binding(0),
                send_id: b.clone(),
                attempt_id: attempt,
            },
            &ProviderAck {
                chat_id: chat(0),
                provider_message_id: provider.into(),
                observed_ms: 30,
                ack: 2,
            },
        )
        .await
        .unwrap();
    assert_eq!(send_state(&f, &b).await, "delivered");
    egress.transmit(&peer, &c, None, &mut wire).await.unwrap();

    age_send(&f, &b, 120).await;
    f.store.release_due_whatsapp_unknowns().await.unwrap();
    assert_eq!(f.report().await.unknown_released, 0);
    let posts = f
        .store
        .conversation_posts(
            &egress.credential,
            &f.owner,
            &f.conversations[0],
            crate::PostListing::Latest,
            10,
        )
        .await
        .unwrap();
    assert!(posts.is_empty());
}

/// WhatsApp took the text and reported "pending", but never a confirmation,
/// and the leaf stays connected.
#[tokio::test]
async fn a_send_that_stays_pending_holds_the_chat_for_a_minute_at_most() {
    let f = Rehearsal::new().await;
    f.store.enroll_whatsapp_route(&f.manifest).await.unwrap();
    f.take().await;
    let egress = Egress::new(&f).await;
    let peer = egress.connect(&f).await;
    let mut wire = vec![];
    let b_input = egress.input("reply-b").await;
    let b = egress.queue(b_input, "effect-b").await.unwrap().remove(0);
    egress.transmit(&peer, &b, None, &mut wire).await.unwrap();
    let c_input = egress.input("reply-c").await;
    let c = egress.queue(c_input, "effect-c").await.unwrap().remove(0);
    let correlation = AckCorrelation {
        binding_id: binding(0),
        send_id: b.clone(),
        attempt_id: wire[0].attempt_id.clone(),
    };
    let ack = |ack, observed_ms| ProviderAck {
        chat_id: chat(0),
        provider_message_id: "true_fixture-group-000@g.us_B".into(),
        observed_ms,
        ack,
    };
    f.store
        .record_whatsapp_correlated_ack(&peer, &correlation, &ack(0, 10))
        .await
        .unwrap();
    assert_eq!(send_state(&f, &b).await, "in_flight");

    age_send(&f, &b, 30).await;
    f.store.release_due_whatsapp_unknowns().await.unwrap();
    assert_eq!(send_state(&f, &b).await, "in_flight");
    assert_eq!(
        egress.transmit(&peer, &c, None, &mut wire).await,
        Err(RuntimeStoreError::Fenced)
    );

    age_send(&f, &b, 60).await;
    f.store.release_due_whatsapp_unknowns().await.unwrap();
    f.store.release_due_whatsapp_unknowns().await.unwrap();
    assert_eq!(send_state(&f, &b).await, "terminal_unknown");
    assert_eq!(f.report().await.unknown_released, 1);
    let due = f
        .store
        .whatsapp_dispatch_candidates(&peer.account_id, 8, &[])
        .await
        .unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].send_id, c);
    assert_eq!(
        egress.transmit(&peer, &b, None, &mut wire).await,
        Err(RuntimeStoreError::Fenced),
        "never sent twice"
    );
    egress.transmit(&peer, &c, None, &mut wire).await.unwrap();
    assert_eq!(wire.len(), 2);

    // The confirmation comes after all.
    f.store
        .record_whatsapp_correlated_ack(&peer, &correlation, &ack(1, 20))
        .await
        .unwrap();
    assert_eq!(send_state(&f, &b).await, "accepted");
}

#[tokio::test]
async fn unknown_releases_later_replies_once_and_accepts_a_late_ack() {
    let f = Rehearsal::new().await;
    f.store.enroll_whatsapp_route(&f.manifest).await.unwrap();
    f.take().await;
    let egress = Egress::new(&f).await;
    let first = egress.connect(&f).await;
    let mut wire = vec![];
    let b_input = egress.input("reply-b").await;
    let b = egress.queue(b_input, "effect-b").await.unwrap().remove(0);
    egress.transmit(&first, &b, None, &mut wire).await.unwrap();
    let b_attempt = wire[0].attempt_id.clone();
    f.store.retire_whatsapp_sender(&first).await.unwrap();
    let second = egress.connect(&f).await;

    let c_input = egress.input("reply-c").await;
    let c = egress.queue(c_input, "effect-c").await.unwrap().remove(0);
    age_send(&f, &b, 30).await;
    assert_eq!(
        egress.transmit(&second, &c, None, &mut wire).await,
        Err(RuntimeStoreError::Fenced)
    );
    assert_eq!(f.report().await.unknown_released, 0);
    age_send(&f, &b, 60).await;
    egress.transmit(&second, &c, None, &mut wire).await.unwrap();
    assert_eq!(f.report().await.unknown_released, 1);
    assert_eq!(send_state(&f, &b).await, "terminal_unknown");
    assert_eq!(
        egress.transmit(&second, &b, None, &mut wire).await,
        Err(RuntimeStoreError::Fenced)
    );
    assert_eq!(
        egress.transmit(&second, &c, None, &mut wire).await,
        Err(RuntimeStoreError::Fenced)
    );
    f.store
        .record_whatsapp_outcome(
            &second,
            &egress.route,
            &c,
            &wire[1].attempt_id,
            20,
            &CorrelatedOutcome::Receipt {
                id: "receipt-c".into(),
                state: DeliveryState::Accepted,
                provider_message_id: Some("true_fixture-group-000@g.us_C".into()),
            },
        )
        .await
        .unwrap();
    assert_eq!(send_state(&f, &c).await, "accepted");

    // The durable marker keeps B from blocking newer replies again.
    let d_input = egress.input("reply-d").await;
    let d = egress.queue(d_input, "effect-d").await.unwrap().remove(0);
    egress.transmit(&second, &d, None, &mut wire).await.unwrap();
    assert_eq!(f.report().await.unknown_released, 1);
    assert_eq!(
        wire.iter().map(|frame| &frame.send_id).collect::<Vec<_>>(),
        vec![&b, &c, &d]
    );
    f.store
        .record_whatsapp_correlated_ack(
            &second,
            &AckCorrelation {
                binding_id: binding(0),
                send_id: b.clone(),
                attempt_id: b_attempt,
            },
            &ProviderAck {
                chat_id: chat(0),
                provider_message_id: "true_fixture-group-000@g.us_B".into(),
                observed_ms: 30,
                ack: 2,
            },
        )
        .await
        .unwrap();
    assert_eq!(send_state(&f, &b).await, "delivered");
    assert_eq!(f.report().await.unknown_released, 1);
    let posts = f
        .store
        .conversation_posts(
            &egress.credential,
            &f.owner,
            &f.conversations[0],
            crate::PostListing::Latest,
            10,
        )
        .await
        .unwrap();
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].request_key, format!("unknown-released:{b}"));
    assert_eq!(
        posts[0].text,
        "WhatsApp could not confirm one earlier reply. Later replies can continue."
    );
}

/// The state of a server that switched back and forth before this release: a
/// route file from the last cut, older sealed cuts, and one chat added later.
#[tokio::test]
async fn a_start_and_its_check_accept_older_sealed_cuts_and_a_chat_added_later() {
    let mut f = Rehearsal::new().await;
    let mut manifest = f.manifest.clone();
    let late = manifest.bindings.pop().unwrap();
    let mut template = policy_template();
    for (index, binding) in manifest.bindings.iter_mut().enumerate() {
        template.reply_prefix = Some(format!("fixture-{index}:"));
        binding.egress_policy = Some(template.clone());
    }
    let handover = fixture_handover(&manifest, 40);
    assert_eq!(handover.bindings.len(), BINDINGS - 1);
    f.store.enroll_whatsapp_route(&manifest).await.unwrap();
    assert_eq!(
        check_whatsapp_route(&f.path, &manifest, &handover)
            .await
            .unwrap(),
        Some("owner_not_core")
    );
    for generation in [10, 20, 30] {
        sqlx::query("INSERT INTO whatsapp_export_cuts VALUES(?,?,?,'[]')")
            .bind(ACCOUNT)
            .bind(generation)
            .bind("5".repeat(64))
            .execute(&f.store.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO whatsapp_reversal_inventories VALUES(?,?,1,?,'{}')")
            .bind(ACCOUNT)
            .bind(generation)
            .bind("6".repeat(64))
            .execute(&f.store.pool)
            .await
            .unwrap();
    }
    let (outcome, _) = f
        .store
        .switch_whatsapp_route_with_cut(&manifest, &handover)
        .await
        .unwrap();
    assert!(matches!(outcome, SwitchOutcome::Switched { .. }));

    crate::whatsapp_switch::register_default_egress_policy(
        &f.owner.to_string(),
        ACCOUNT,
        Some(policy_template()),
    );
    f.store
        .enroll_whatsapp_binding(ACCOUNT, &f.owner, &late)
        .await
        .unwrap();
    for _ in 0..2 {
        f.reopen().await;
        assert_eq!(
            check_whatsapp_route(&f.path, &manifest, &handover)
                .await
                .unwrap(),
            None
        );
        f.store.enroll_whatsapp_route(&manifest).await.unwrap();
        let (outcome, policies) = f
            .store
            .switch_whatsapp_route_with_cut(&manifest, &handover)
            .await
            .unwrap();
        assert_eq!(outcome, SwitchOutcome::Unchanged);
        assert_eq!((policies.created, policies.kept), (0, BINDINGS - 1));
        let cut = f
            .store
            .whatsapp_open_export_cut(ACCOUNT)
            .await
            .unwrap()
            .unwrap();
        assert_eq!((cut.generation, cut.starts.len()), (40, BINDINGS));
    }
    crate::whatsapp_switch::register_default_egress_policy(&f.owner.to_string(), ACCOUNT, None);

    // Any other handover is refused, by the check as by the start.
    let mut moved = handover.clone();
    moved.bindings.get_mut(&binding(3)).unwrap().legacy_outbox += 1;
    for changed in [fixture_handover(&manifest, 41), moved] {
        assert_eq!(
            check_whatsapp_route(&f.path, &manifest, &changed)
                .await
                .unwrap(),
            Some("handover_changed")
        );
        let (outcome, _) = f
            .store
            .switch_whatsapp_route_with_cut(&manifest, &changed)
            .await
            .unwrap();
        assert_eq!(
            outcome,
            SwitchOutcome::Refused {
                reason: "handover_changed"
            }
        );
    }
    let mut other_chat = manifest.clone();
    other_chat.bindings[3].chat_id = "fixture-group-other@g.us".into();
    assert_eq!(
        check_whatsapp_route(&f.path, &other_chat, &handover)
            .await
            .unwrap(),
        Some("manifest_conflict")
    );
    // The leaf's pin and every other enrolled row count, as in a start.
    let mut other_pin = manifest.clone();
    other_pin.peer_id = "9".repeat(64);
    let mut other_label = manifest.clone();
    other_label.bindings[3].aliases[2].label = "Somebody else".into();
    for stale in [&other_pin, &other_label] {
        assert_eq!(
            check_whatsapp_route(&f.path, stale, &handover)
                .await
                .unwrap(),
            Some("manifest_conflict")
        );
        assert!(matches!(
            f.store.enroll_whatsapp_route(stale).await,
            Err(StoreError::Conflict)
        ));
    }
    let before = f.report().await;
    other_pin.peer_rotation_from = Some(manifest.peer_id.clone());
    assert_eq!(
        check_whatsapp_route(&f.path, &other_pin, &handover)
            .await
            .unwrap(),
        None
    );
    assert_eq!(f.report().await, before);
    assert_eq!(before.owner.as_deref(), Some("core"));
}

fn policy_template() -> ManifestEgressPolicy {
    ManifestEgressPolicy {
        selector_sha256: "c".repeat(64),
        owner_only_verified: false,
        has_listed_participants: true,
        progress_updates: true,
        deep_heartbeat: true,
        work_notices: false,
        deep_updates: None,
        local_reply_mirror: true,
        connected_assistant_label: None,
        goal_footer_default: false,
        reply_prefix: None,
        max_reply_chars: None,
        append_debug_footer: false,
        footer_suppressed: false,
        acknowledgement: None,
    }
}
