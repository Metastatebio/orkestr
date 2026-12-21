//! Manifest egress policies at the switch: the switch point, restarts,
//! drift, a re-cut after a reversal and a refused move.
use super::super::*;
use super::*;
use crate::whatsapp::egress::SendScope;
use orkestr_v2_contracts::ConversationId;
use uuid::Uuid;

const ACCOUNT: &str = "fixture-sender";

fn policy(prefix: &str) -> ManifestEgressPolicy {
    ManifestEgressPolicy {
        selector_sha256: "c".repeat(64),
        owner_only_verified: true,
        has_listed_participants: false,
        progress_updates: true,
        deep_heartbeat: true,
        work_notices: true,
        deep_updates: None,
        local_reply_mirror: true,
        connected_assistant_label: None,
        goal_footer_default: false,
        reply_prefix: Some(prefix.into()),
        max_reply_chars: None,
        append_debug_footer: true,
        footer_suppressed: false,
        acknowledgement: None,
    }
}

struct Fixture {
    _scratch: crate::capability_registry::tests::Scratch,
    store: Store,
    owner: OwnerId,
    conversations: Vec<ConversationId>,
    manifest: RouteManifest,
}

impl Fixture {
    async fn new() -> Self {
        let scratch = crate::capability_registry::tests::Scratch::new();
        let store = Store::open(&scratch.db()).await.unwrap();
        let home = store
            .setup("synthetic-owner", "synthetic-hash")
            .await
            .unwrap();
        let (owner, _) = store.credentials("synthetic-owner").await.unwrap().unwrap();
        let mut conversations = vec![home];
        for _ in 1..3 {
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
            peer_id: "d".repeat(64),
            peer_rotation_from: None,
            owner_id: owner.to_string(),
            default_egress_policy: None,
            bindings: conversations
                .iter()
                .enumerate()
                .map(|(index, conversation)| ManifestBinding {
                    binding_id: format!("fixture-binding-{index}"),
                    chat_id: format!("fixture-group-{index}@g.us"),
                    chat_kind: ManifestChatKind::Group,
                    conversation_id: conversation.to_string(),
                    pending_limit: 8,
                    attachments_enabled: true,
                    instructions_path: None,
                    label_owner: false,
                    aliases: vec![ManifestAlias {
                        sender_id: "owner@c.us".into(),
                        participant_id: "owner".into(),
                        role: ManifestRole::Owner,
                        label: "Owner".into(),
                    }],
                    // The last binding has no reviewed policy.
                    egress_policy: (index < 2).then(|| policy("fixture:")),
                })
                .collect(),
        };
        Self {
            _scratch: scratch,
            store,
            owner,
            conversations,
            manifest,
        }
    }

    fn route(&self, index: usize) -> SendScope {
        SendScope {
            binding_id: format!("fixture-binding-{index}"),
            account_id: ACCOUNT.into(),
            chat_id: format!("fixture-group-{index}@g.us"),
            chat_kind: "group".into(),
        }
    }

    async fn message(&self, index: usize, sequence: i64) {
        sqlx::query(
            "INSERT INTO messages(id,owner_id,conversation_id,request_key,payload_digest,text,actor_kind,sequence)
             VALUES(?,?,?,?,'digest','synthetic','owner',?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(self.owner.to_string())
        .bind(self.conversations[index].to_string())
        .bind(Uuid::new_v4().to_string())
        .bind(sequence)
        .execute(&self.store.pool)
        .await
        .unwrap();
    }

    async fn stored(&self, index: usize) -> crate::whatsapp::egress::EgressPolicy {
        self.store
            .whatsapp_egress_policy(&self.route(index))
            .await
            .unwrap()
    }
}

#[test]
fn a_manifest_without_policies_keeps_its_digest_and_bad_policies_refuse() {
    let mut manifest = RouteManifest {
        format: MANIFEST_FORMAT.into(),
        account_id: ACCOUNT.into(),
        peer_id: "d".repeat(64),
        peer_rotation_from: None,
        owner_id: Uuid::new_v4().to_string(),
        default_egress_policy: None,
        bindings: vec![ManifestBinding {
            binding_id: "binding".into(),
            chat_id: "group@g.us".into(),
            chat_kind: ManifestChatKind::Group,
            conversation_id: Uuid::new_v4().to_string(),
            pending_limit: 8,
            attachments_enabled: false,
            instructions_path: None,
            label_owner: false,
            aliases: vec![ManifestAlias {
                sender_id: "owner@c.us".into(),
                participant_id: "owner".into(),
                role: ManifestRole::Owner,
                label: "Owner".into(),
            }],
            egress_policy: None,
        }],
    };
    let bare = manifest.digest();
    assert!(!serde_json::to_string(&manifest)
        .unwrap()
        .contains("egress_policy"));
    manifest.bindings[0].egress_policy = Some(policy("fixture:"));
    assert!(manifest.validate().is_ok());
    assert_ne!(manifest.digest(), bare);
    for broken in [
        ManifestEgressPolicy {
            selector_sha256: "C".repeat(64),
            ..policy("fixture:")
        },
        ManifestEgressPolicy {
            max_reply_chars: Some(10),
            ..policy("fixture:")
        },
        policy(&"x".repeat(65)),
    ] {
        manifest.bindings[0].egress_policy = Some(broken);
        assert!(matches!(manifest.validate(), Err(StoreError::Invalid)));
    }
    let unknown = serde_json::json!({"selector_sha256": "c".repeat(64), "extra": true});
    assert!(serde_json::from_value::<ManifestEgressPolicy>(unknown).is_err());
}

#[tokio::test]
async fn policies_enroll_with_the_switch_point_and_survive_restarts() {
    let f = Fixture::new().await;
    f.message(0, 4).await;
    f.message(0, 9).await;
    f.store.enroll_whatsapp_route(&f.manifest).await.unwrap();
    // Legacy enrollment writes no policy.
    assert_eq!(f.stored(0).await.revision, 0);

    let cut = fixture_handover(&f.manifest, 1);
    let (outcome, receipt) = f
        .store
        .switch_whatsapp_route_with_cut(&f.manifest, &cut)
        .await
        .unwrap();
    assert!(matches!(outcome, SwitchOutcome::Switched { .. }));
    assert_eq!(
        (receipt.created, receipt.restarted, receipt.kept),
        (2, 0, 0)
    );
    assert_eq!(receipt.missing, vec!["fixture-binding-2".to_string()]);
    let first = f.stored(0).await;
    assert_eq!(first.revision, 1);
    assert_eq!(first.settings.presentation.switched_sequence, 9);
    assert!(first.settings.presentation.switched_ms > 0);
    assert_eq!(
        first.settings.presentation.reply_prefix.as_deref(),
        Some("fixture:")
    );
    assert!(first.settings.owner_only());
    assert_eq!(f.stored(1).await.settings.presentation.switched_sequence, 0);
    assert_eq!(f.stored(2).await.revision, 0);

    // A restart keeps the stored policy and its switch point.
    f.message(0, 12).await;
    let (outcome, receipt) = f
        .store
        .switch_whatsapp_route_with_cut(&f.manifest, &cut)
        .await
        .unwrap();
    assert!(matches!(outcome, SwitchOutcome::Unchanged { .. }));
    assert_eq!((receipt.created, receipt.kept), (0, 2));
    assert_eq!(f.stored(0).await, first);

    // A changed manifest policy is reported and never overwrites.
    let mut changed = f.manifest.clone();
    changed.bindings[0].egress_policy = Some(policy("other:"));
    let (_, receipt) = f
        .store
        .switch_whatsapp_route_with_cut(&changed, &cut)
        .await
        .unwrap();
    assert_eq!(receipt.drifted, vec!["fixture-binding-0".to_string()]);
    assert_eq!(receipt.kept, 1);
    assert_eq!(f.stored(0).await, first);

    // A reversal seals the cut; a new cut fixes a fresh switch point under
    // the next revision.
    let ReversalOutcome::Reversed { seals, .. } = f
        .store
        .switch_all_whatsapp_routes_to_legacy(Some(&cut.unchanged_handback()))
        .await
        .unwrap()
    else {
        panic!("reversal refused");
    };
    assert!(matches!(
        seals.as_slice(),
        [(
            _,
            crate::whatsapp::egress::SealStatus::Sealed { generation: 1, .. }
        )]
    ));
    f.message(0, 15).await;
    let (outcome, receipt) = f
        .store
        .switch_whatsapp_route_with_cut(&f.manifest, &fixture_handover(&f.manifest, 2))
        .await
        .unwrap();
    assert!(matches!(outcome, SwitchOutcome::Switched { .. }));
    assert_eq!((receipt.created, receipt.restarted), (0, 2));
    let recut = f.stored(0).await;
    assert_eq!(recut.revision, 2);
    assert_eq!(recut.settings.presentation.switched_sequence, 15);
    assert!(recut.settings.presentation.switched_ms >= first.settings.presentation.switched_ms);
}

#[tokio::test]
async fn a_refused_move_enrolls_no_policy() {
    let f = Fixture::new().await;
    f.store.enroll_whatsapp_route(&f.manifest).await.unwrap();
    // A binding without an owner alias refuses the move.
    sqlx::query("DELETE FROM whatsapp_ingress_aliases WHERE binding_id='fixture-binding-0'")
        .execute(&f.store.pool)
        .await
        .unwrap();
    let (outcome, receipt) = f
        .store
        .switch_whatsapp_route_with_cut(&f.manifest, &fixture_handover(&f.manifest, 1))
        .await
        .unwrap();
    assert_eq!(
        outcome,
        SwitchOutcome::Refused {
            reason: "bindings_incomplete"
        }
    );
    assert_eq!(receipt, PolicyEnrollment::default());
    let policies: i64 = sqlx::query_scalar("SELECT count(*) FROM whatsapp_egress_policies")
        .fetch_one(&f.store.pool)
        .await
        .unwrap();
    assert_eq!(policies, 0);
}
