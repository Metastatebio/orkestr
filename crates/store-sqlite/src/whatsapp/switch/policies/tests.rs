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

    // A changed manifest policy is reported and never overwrites. The restart
    // enrolls the changed manifest before it asks for the switch, as the
    // route selector does.
    let mut changed = f.manifest.clone();
    changed.bindings[0].egress_policy = Some(policy("other:"));
    f.store.enroll_whatsapp_route(&changed).await.unwrap();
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

fn member() -> ManifestAlias {
    ManifestAlias {
        sender_id: "member@c.us".into(),
        participant_id: "member".into(),
        role: ManifestRole::Member,
        label: "Member".into(),
    }
}

#[tokio::test]
async fn a_policy_that_contradicts_its_binding_refuses_before_any_write() {
    let f = Fixture::new().await;
    f.store.enroll_whatsapp_route(&f.manifest).await.unwrap();
    let listed = ManifestEgressPolicy {
        has_listed_participants: true,
        ..policy("fixture:")
    };

    let refused =
        |manifest: &RouteManifest| matches!(manifest.validate(), Err(StoreError::Invalid));
    // A listed member alias, or the owner's label kept for denied
    // participants, contradicts "no listed participants".
    let mut with_member = f.manifest.clone();
    with_member.bindings[0].aliases.push(member());
    assert!(refused(&with_member));
    with_member.bindings[0].egress_policy = Some(listed.clone());
    assert!(with_member.validate().is_ok());
    let mut labelled = f.manifest.clone();
    labelled.bindings[0].label_owner = true;
    assert!(refused(&labelled));
    labelled.bindings[0].egress_policy = Some(listed.clone());
    assert!(labelled.validate().is_ok());
    // An owner-only attestation needs a group.
    let mut direct = f.manifest.clone();
    direct.bindings[0].chat_kind = ManifestChatKind::Direct;
    assert!(refused(&direct));
    direct.bindings[0].egress_policy = Some(ManifestEgressPolicy {
        owner_only_verified: false,
        ..policy("fixture:")
    });
    assert!(direct.validate().is_ok());

    // The switch refuses the contradiction before it writes anything.
    let switched = f
        .store
        .switch_whatsapp_route_with_cut(
            &with_member_without(&f),
            &fixture_handover(&with_member_without(&f), 1),
        )
        .await;
    assert!(matches!(switched, Err(StoreError::Invalid)));
    let policies: i64 = sqlx::query_scalar("SELECT count(*) FROM whatsapp_egress_policies")
        .fetch_one(&f.store.pool)
        .await
        .unwrap();
    assert_eq!(policies, 0);
    assert_eq!(
        f.store
            .whatsapp_route_report(ACCOUNT)
            .await
            .unwrap()
            .owner
            .as_deref(),
        Some("legacy")
    );
}

/// The fixture manifest with a member alias but the owner-only policy.
fn with_member_without(f: &Fixture) -> RouteManifest {
    let mut manifest = f.manifest.clone();
    manifest.bindings[0].aliases.push(member());
    manifest
}

impl Fixture {
    /// The owner changes the reply prefix through the console path.
    async fn owner_edit(&self, index: usize, prefix: &str) {
        let token = "browser:owner-edit".to_string();
        let _ = self.store.save_session(&token, &self.owner).await;
        let current = self.stored(index).await;
        let mut settings = current.settings.clone();
        settings.presentation.reply_prefix = Some(prefix.into());
        let update = self
            .store
            .update_whatsapp_egress_policy(
                &token,
                &self.route(index),
                current.revision,
                &settings,
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            update,
            crate::whatsapp::egress::PolicyUpdate::Applied(current.revision + 1)
        );
    }
}

#[tokio::test]
async fn an_owner_edit_wins_over_the_manifest_and_is_not_drift() {
    let f = Fixture::new().await;
    f.message(0, 4).await;
    f.store.enroll_whatsapp_route(&f.manifest).await.unwrap();
    f.store
        .switch_whatsapp_route_with_cut(&f.manifest, &fixture_handover(&f.manifest, 1))
        .await
        .unwrap();
    f.owner_edit(0, "owner:").await;
    let edited = f.stored(0).await;
    assert_eq!(edited.revision, 2);

    // Every restart, in the route selector's order, keeps the edit quietly.
    for _ in 0..2 {
        f.store.enroll_whatsapp_route(&f.manifest).await.unwrap();
        let (outcome, receipt) = f
            .store
            .switch_whatsapp_route_with_cut(&f.manifest, &fixture_handover(&f.manifest, 1))
            .await
            .unwrap();
        assert!(matches!(outcome, SwitchOutcome::Unchanged { .. }));
        assert_eq!(
            (receipt.owner_edited, receipt.kept, receipt.restarted),
            (1, 1, 0)
        );
        assert!(receipt.drifted.is_empty() && receipt.overridden.is_empty());
        assert_eq!(f.stored(0).await, edited);
    }

    // A re-cut advances the switch point and the revision but keeps the
    // owner's settings, and alerts that the manifest says something else.
    assert!(matches!(
        f.store
            .switch_all_whatsapp_routes_to_legacy(Some(
                &fixture_handover(&f.manifest, 1).unchanged_handback(),
            ))
            .await
            .unwrap(),
        ReversalOutcome::Reversed { .. }
    ));
    f.message(0, 20).await;
    let (outcome, receipt) = f
        .store
        .switch_whatsapp_route_with_cut(&f.manifest, &fixture_handover(&f.manifest, 2))
        .await
        .unwrap();
    assert!(matches!(outcome, SwitchOutcome::Switched { .. }));
    assert_eq!(
        (receipt.owner_edited, receipt.restarted),
        (1, 1),
        "{receipt:?}"
    );
    assert_eq!(receipt.overridden, vec!["fixture-binding-0".to_string()]);
    let recut = f.stored(0).await;
    assert_eq!(recut.revision, 3);
    assert_eq!(
        recut.settings.presentation.reply_prefix.as_deref(),
        Some("owner:")
    );
    assert_eq!(recut.settings.presentation.switched_sequence, 20);
    assert!(recut.settings.presentation.switched_ms >= edited.settings.presentation.switched_ms);

    // The kept edit still counts as the owner's: a restart is quiet, and a
    // second owner edit is still accepted at the new revision.
    let (_, receipt) = f
        .store
        .switch_whatsapp_route_with_cut(&f.manifest, &fixture_handover(&f.manifest, 2))
        .await
        .unwrap();
    assert_eq!((receipt.owner_edited, receipt.drifted.len()), (1, 0));
    f.owner_edit(0, "again:").await;
    assert_eq!(f.stored(0).await.revision, 4);
}

#[tokio::test]
async fn a_policy_the_store_refuses_is_reported_as_its_own_reason() {
    let f = Fixture::new().await;
    f.store.enroll_whatsapp_route(&f.manifest).await.unwrap();
    f.store
        .switch_whatsapp_route_with_cut(&f.manifest, &fixture_handover(&f.manifest, 1))
        .await
        .unwrap();
    f.store
        .switch_all_whatsapp_routes_to_legacy(None)
        .await
        .unwrap();
    // A stored policy of a newer binding generation than the live one.
    sqlx::query("UPDATE whatsapp_egress_policies SET binding_generation=99 WHERE binding_id='fixture-binding-0'")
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
            reason: "policy_conflict"
        }
    );
    assert_eq!(receipt, PolicyEnrollment::default());
    // The whole move rolled back.
    assert_eq!(
        f.store
            .whatsapp_route_report(ACCOUNT)
            .await
            .unwrap()
            .owner
            .as_deref(),
        Some("legacy")
    );
}

/// The state a later release writes when the owner archives a chat.
#[tokio::test]
async fn a_core_start_accepts_an_archived_chat_but_no_other_paused_link() {
    let f = Fixture::new().await;
    let token = "browser:archive".to_string();
    f.store.save_session(&token, &f.owner).await.unwrap();
    let handover = fixture_handover(&f.manifest, 1);
    f.store.enroll_whatsapp_route(&f.manifest).await.unwrap();
    f.store
        .switch_whatsapp_route_with_cut(&f.manifest, &handover)
        .await
        .unwrap();
    let pause = |index: usize| {
        sqlx::query("UPDATE whatsapp_ingress_bindings SET state='paused' WHERE binding_id=?")
            .bind(format!("fixture-binding-{index}"))
            .execute(&f.store.pool)
    };
    pause(0).await.unwrap();
    assert!(matches!(
        f.store.enroll_whatsapp_route(&f.manifest).await,
        Err(StoreError::Conflict)
    ));
    sqlx::query(
        "INSERT INTO sidebar_hidden_entries(owner_id,entry_key,reason,hidden_at_ms)
         VALUES(?,'v2:'||?,'Archived by the owner; WhatsApp and timers stopped',1)",
    )
    .bind(f.owner.to_string())
    .bind(f.conversations[0].to_string())
    .execute(&f.store.pool)
    .await
    .unwrap();
    assert_eq!(
        f.store.archived_whatsapp_links(ACCOUNT).await.unwrap(),
        BTreeSet::from(["fixture-binding-0".to_string()])
    );
    f.store.enroll_whatsapp_route(&f.manifest).await.unwrap();
    let (outcome, receipt) = f
        .store
        .switch_whatsapp_route_with_cut(&f.manifest, &handover)
        .await
        .unwrap();
    assert!(matches!(outcome, SwitchOutcome::Unchanged { .. }));
    assert_eq!((receipt.kept, receipt.drifted.len()), (2, 0));
    // So do a reversal and a fresh cut.
    assert!(matches!(
        f.store
            .switch_all_whatsapp_routes_to_legacy(Some(&handover.unchanged_handback()))
            .await
            .unwrap(),
        ReversalOutcome::Reversed { seals, .. } if matches!(
            seals.as_slice(),
            [(_, crate::whatsapp::egress::SealStatus::Sealed { .. })]
        )
    ));
    let (outcome, _) = f
        .store
        .switch_whatsapp_route_with_cut(&f.manifest, &fixture_handover(&f.manifest, 2))
        .await
        .unwrap();
    assert!(matches!(outcome, SwitchOutcome::Switched { .. }));
    let state: String = sqlx::query_scalar(
        "SELECT state FROM whatsapp_ingress_bindings WHERE binding_id='fixture-binding-0'",
    )
    .fetch_one(&f.store.pool)
    .await
    .unwrap();
    assert_eq!(state, "paused");
    // Showing the chat again would leave a paused link nothing explains.
    assert_eq!(
        f.store
            .set_sidebar_hidden(
                &token,
                &f.owner,
                &orkestr_v2_contracts::SidebarKey::V2(f.conversations[0].clone()),
                false,
                None
            )
            .await,
        Err(crate::conversation_resources::ResourceError::Conflict(
            "conversation_archived"
        ))
    );

    pause(1).await.unwrap();
    assert!(matches!(
        f.store.enroll_whatsapp_route(&f.manifest).await,
        Err(StoreError::Conflict)
    ));
}

/// One archived chat without a binding must not hold up the account: the start
/// skips it, on every start, and so do the reversal and the next cut.
#[tokio::test]
async fn a_core_start_skips_an_archived_chat_without_a_binding() {
    let f = Fixture::new().await;
    sqlx::query(
        "INSERT INTO whatsapp_chat_provisions(owner_id,request_key,conversation_id,name,
             v1_thread_id,remote_thread_id,stage,archived,created_at_ms,updated_at_ms)
         VALUES(?,?,?,'Fixture','fixture-thread',?,6,1,1,1)",
    )
    .bind(f.owner.to_string())
    .bind(Uuid::new_v4().to_string())
    .bind(f.conversations[0].to_string())
    .bind(Uuid::new_v4().to_string())
    .execute(&f.store.pool)
    .await
    .unwrap();
    // As the host writes it: every chat of the manifest.
    let handover = fixture_handover(&f.manifest, 1);
    for start in 0..2 {
        let receipt = f.store.enroll_whatsapp_route(&f.manifest).await.unwrap();
        assert_eq!(receipt.skipped, ["fixture-binding-0"]);
        assert_eq!(receipt.created + receipt.unchanged, 2);
        let (outcome, policies) = f
            .store
            .switch_whatsapp_route_with_cut(&f.manifest, &handover)
            .await
            .unwrap();
        assert_eq!(
            matches!(outcome, SwitchOutcome::Switched { .. }),
            start == 0,
            "{outcome:?}"
        );
        assert!(!matches!(outcome, SwitchOutcome::Refused { .. }));
        assert_eq!(
            (policies.created, policies.kept),
            if start == 0 { (1, 0) } else { (0, 1) }
        );
        assert_eq!(policies.missing, ["fixture-binding-2"]);
    }
    let on: Vec<String> = f
        .store
        .whatsapp_route_bindings(ACCOUNT)
        .await
        .unwrap()
        .into_iter()
        .map(|(_, binding)| binding)
        .collect();
    assert_eq!(on, ["fixture-binding-1", "fixture-binding-2"]);
    assert!(matches!(
        f.store
            .switch_all_whatsapp_routes_to_legacy(Some(&handover.unchanged_handback()))
            .await
            .unwrap(),
        ReversalOutcome::Reversed { seals, .. } if matches!(
            seals.as_slice(),
            [(_, crate::whatsapp::egress::SealStatus::Sealed { .. })]
        )
    ));
    let (outcome, _) = f
        .store
        .switch_whatsapp_route_with_cut(&f.manifest, &fixture_handover(&f.manifest, 2))
        .await
        .unwrap();
    assert!(matches!(outcome, SwitchOutcome::Switched { .. }));
}
