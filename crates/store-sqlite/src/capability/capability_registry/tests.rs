use super::*;
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::{json, Value};
use std::path::PathBuf;
use uuid::Uuid;

pub(crate) const BROWSER: &str = "browser:synthetic-registry-owner";

pub(crate) struct Scratch(PathBuf);
impl Scratch {
    pub(crate) fn new() -> Self {
        let path = std::env::temp_dir().join(format!("capability-registry-{}", Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    pub(crate) fn db(&self) -> PathBuf {
        self.0.join("core.sqlite3")
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn sample(kind: &str, version: &str, chat: &ConversationId) -> CapabilityProposal {
    let mut body = json!({
        "schema_version": 1,
        "id": format!("example.{kind}"),
        "version": version,
        "kind": kind,
        "owner": {"thread": "thread:sample-maintainer"},
        "grants": {"default":"deny", "chats":[chat_ref(chat)]},
        "permissions": [],
        "alert_route": {"default":"info", "to":"owner_thread", "escalate":"owner_digest"}
    });
    if kind != "skill" {
        body["permissions"] = json!(["core:read:fixture"]);
        body["health"] = json!({"probe":"fixture/probe","interval":"10s","stale_after":"1m"});
    }
    match kind {
        "watcher" => {
            body["trigger"] = json!({"schedule":"*:0/15","deadline":"1m","overlap":"skip"})
        }
        "hook" => body["subscribes"] = json!(["fixture.received"]),
        "host_tool" => {
            body["operations"] = json!([{"name":"lookup","permissions":["core:read:fixture"],"input_schema":"lookup.json"}]);
            body["state"] = json!({"path":"/var/lib/orkestr/cap/example.host_tool","backup":true});
        }
        _ => (),
    }
    CapabilityProposal {
        proposing_chat: Some(chat.clone()),
        manifest: serde_json::from_value(body).unwrap(),
    }
}

pub(crate) fn proof(label: &str) -> EvidenceDigest {
    crate::digest(label).try_into().unwrap()
}

fn review_evidence(proposed: &RegisteredCapability) -> ReviewEvidence {
    ReviewEvidence {
        manifest_sha256: proposed.manifest_sha256.clone(),
        source_commit: "a".repeat(40).try_into().unwrap(),
        repository: "fixture/product".into(),
        merged_pull_request: 28,
        successful_ci_run: 29,
        independent_review: 30,
        coordinator_review: Some(31),
        owner_approval: Some(Uuid::from_u128(42)),
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut encoded = String::new();
    for byte in bytes {
        write!(encoded, "{byte:02x}").unwrap();
    }
    encoded
}

fn issuer_policy(
    train: &Ed25519KeyPair,
    revision: u64,
    revoked_key_ids: &[String],
) -> CapabilityIssuers {
    let key = |seed| {
        hex(Ed25519KeyPair::from_seed_unchecked(&[seed; 32])
            .unwrap()
            .public_key()
            .as_ref())
    };
    CapabilityIssuers::from_config(
        &json!({
            "audience": "fixture",
            "repository": "fixture/product",
            "revision": revision,
            "revoked_key_ids": revoked_key_ids,
            "train": hex(train.public_key().as_ref()),
            "independent": key(2),
            "coordinator": key(3),
            "owner": key(4),
        })
        .to_string(),
    )
    .unwrap()
}

async fn signed_action(
    store: &Store,
    proposal: &CapabilityProposal,
    action: LifecycleAction,
) -> (CapabilityIssuers, SignedCapabilityAction) {
    let manifest = proposal.manifest.v1();
    let (owner, expected_audit_sequence): (String, i64) = sqlx::query_as(
        "SELECT v.owner_id, max(a.seq) FROM capability_versions v JOIN capability_audit a ON a.capability_seq=v.seq
         WHERE v.capability_id=? AND v.version=? GROUP BY v.seq",
    )
    .bind(manifest.id.as_str()).bind(manifest.version.as_str())
    .fetch_one(&store.pool).await.unwrap();
    let payload = json!({
        "audience": "fixture",
        "issuer_policy_revision": 1,
        "owner": owner,
        "id": manifest.id,
        "version": manifest.version,
        "expected_audit_sequence": expected_audit_sequence,
        "expires_at_ms": now_ms() + 60_000,
        "action": action,
    })
    .to_string();
    let keys = [1, 2, 3, 4].map(|seed| Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).unwrap());
    let sign = |index: usize, role: &str| {
        hex(keys[index]
            .sign(format!("orkestr-capability-action-v1/{role}\n{payload}").as_bytes())
            .as_ref())
    };
    let signed = SignedCapabilityAction {
        train_signature: sign(0, "train"),
        independent_signature: Some(sign(1, "independent")),
        coordinator_signature: Some(sign(2, "coordinator")),
        owner_signature: Some(sign(3, "owner")),
        payload,
    };
    (issuer_policy(&keys[0], 1, &[]), signed)
}

pub(crate) async fn change(
    store: &Store,
    proposal: &CapabilityProposal,
    action: LifecycleAction,
) -> Result<RegisteredCapability> {
    let manifest = proposal.manifest.v1();
    if matches!(
        action,
        LifecycleAction::Disable | LifecycleAction::NominateRetirement
    ) {
        return store
            .change_capability_lifecycle(BROWSER, &manifest.id, &manifest.version, &action)
            .await;
    }
    let (issuers, signed) = signed_action(store, proposal, action).await;
    store
        .apply_capability_train_action(
            &issuers,
            &signed,
            async |_| Ok(()),
            |_, _| Ok(()),
            || Ok(()),
        )
        .await
}

pub(crate) async fn install(store: &Store, proposal: &CapabilityProposal) -> PackageEvidence {
    let proposed = store.propose_capability(BROWSER, proposal).await.unwrap();
    let review = review_evidence(&proposed);
    let package = PackageEvidence {
        version: proposal.manifest.v1().version.clone(),
        manifest_sha256: proposed.manifest_sha256,
        source_commit: review.source_commit.clone(),
        package_sha256: proof("package"),
        release_lock_sha256: proof(proposal.manifest.v1().version.as_str()),
    };
    change(
        store,
        proposal,
        LifecycleAction::Review { evidence: review },
    )
    .await
    .unwrap();
    change(
        store,
        proposal,
        LifecycleAction::Install {
            evidence: package.clone(),
        },
    )
    .await
    .unwrap();
    package
}

pub(crate) async fn health(
    store: &Store,
    proposal: &CapabilityProposal,
    package: &PackageEvidence,
    probe: ProbeResult,
) -> Result<RegisteredCapability> {
    // The production handler requires each observation to have a fresh and
    // strictly increasing timestamp. Drive the fixture clock in real ms.
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    change(
        store,
        proposal,
        LifecycleAction::ReportHealth {
            package: package.clone(),
            probe,
            observed_at_ms: now_ms(),
        },
    )
    .await
}

pub(crate) async fn grant(
    store: &Store,
    proposal: &CapabilityProposal,
    chat: &ConversationId,
    enabled: bool,
) -> Result<CapabilityGrantStatus> {
    let manifest = proposal.manifest.v1();
    store
        .change_capability_grant(
            BROWSER,
            &manifest.id,
            &manifest.version,
            chat,
            CapabilityGrantChange { enabled },
        )
        .await
}

pub(crate) async fn fixture() -> (Scratch, Store, ConversationId, OwnerId) {
    let scratch = Scratch::new();
    let store = Store::open(&scratch.db())
        .await
        .unwrap()
        .with_capability_lock_operations(true);
    let chat = store
        .setup("synthetic-owner", "synthetic-hash")
        .await
        .unwrap();
    let (owner, _) = store.credentials("synthetic-owner").await.unwrap().unwrap();
    store.save_session(BROWSER, &owner).await.unwrap();
    (scratch, store, chat, owner)
}

#[tokio::test]
async fn default_shadow_refuses_every_lock_transition_and_keeps_review_audit() {
    let (scratch, store, chat, _) = fixture().await;
    store.close().await;
    let store = Store::open(&scratch.db()).await.unwrap();
    let proposal = sample("host_tool", "1.0.0", &chat);
    let proposed = store.propose_capability(BROWSER, &proposal).await.unwrap();
    let review = review_evidence(&proposed);
    let package = PackageEvidence {
        version: proposal.manifest.v1().version.clone(),
        manifest_sha256: proposed.manifest_sha256,
        source_commit: review.source_commit.clone(),
        package_sha256: proof("package"),
        release_lock_sha256: proof("accepted lock"),
    };
    let reviewed = change(
        &store,
        &proposal,
        LifecycleAction::Review { evidence: review },
    )
    .await
    .unwrap();
    let retirement = retirement(package.clone());
    let rollback = |restored_state| LifecycleAction::Rollback {
        evidence: PackageRollbackEvidence {
            replacing_lock_sha256: proof("replacing lock"),
            restored_package: package.clone(),
            restored_state,
            healthy_at_ms: None,
        },
    };
    for action in [
        LifecycleAction::Install {
            evidence: package.clone(),
        },
        LifecycleAction::Activate,
        rollback(None),
        rollback(retirement.archive.clone()),
        LifecycleAction::Retire {
            evidence: retirement,
        },
    ] {
        assert!(matches!(
            change(&store, &proposal, action).await,
            Err(LOCK_OPERATIONS_DISABLED)
        ));
    }
    let page = store.capability_registry(BROWSER, 0).await.unwrap();
    assert_eq!(
        page.entries[0].capability.status.lifecycle,
        CapabilityLifecycle::Reviewed
    );
    assert_eq!(
        page.entries[0].capability.audit_sequence,
        reviewed.audit_sequence
    );
    assert!(!page.entries[0].capability.current_install);
    assert!(page.entries[0].capability.package.is_none());
}

#[tokio::test]
async fn four_kinds_have_version_owner_and_health_after_reopen() {
    let (scratch, store, chat, _owner) = fixture().await;
    for kind in ["skill", "watcher", "hook", "host_tool"] {
        let proposal = sample(kind, "1.0.0", &chat);
        let package = install(&store, &proposal).await;
        if kind != "skill" {
            assert!(matches!(
                change(&store, &proposal, LifecycleAction::Activate).await,
                Err(ResourceError::Conflict("capability_health_gate"))
            ));
            health(&store, &proposal, &package, ProbeResult::Healthy)
                .await
                .unwrap();
        }
        change(&store, &proposal, LifecycleAction::Activate)
            .await
            .unwrap();
        grant(&store, &proposal, &chat, true).await.unwrap();
    }
    store.close().await;
    let store = Store::open(&scratch.db())
        .await
        .unwrap()
        .with_capability_lock_operations(true);
    let page = store
        .chat_capabilities(RegistryViewer::OwnerBrowser(BROWSER), &chat, 0)
        .await
        .unwrap();
    assert_eq!(page.capabilities.len(), 4);
    for status in page.capabilities {
        assert_eq!(status.owner.as_str(), "thread:sample-maintainer");
        assert_eq!(status.version.as_str(), "1.0.0");
        assert_eq!(status.lifecycle, CapabilityLifecycle::Active);
        assert!(lifecycle::healthy(status.health));
    }
    let page = store.capability_registry(BROWSER, 0).await.unwrap();
    assert_eq!(
        page.entries
            .iter()
            .filter(|row| row.capability.package.is_some())
            .count(),
        4
    );
    assert!(matches!(
        store.capability_registry("browser:expired", 0).await,
        Err(ResourceError::Unauthorized)
    ));
    store.close().await;
}

#[tokio::test]
async fn version_review_is_exact_and_permission_increases_need_review() {
    let (_scratch, store, chat, _owner) = fixture().await;
    let first = sample("skill", "1.0.0", &chat);
    let first_package = install(&store, &first).await;
    change(&store, &first, LifecycleAction::Activate)
        .await
        .unwrap();
    grant(&store, &first, &chat, true).await.unwrap();

    let mut body = serde_json::to_value(&first.manifest).unwrap();
    body["version"] = json!("2.0.0");
    body["permissions"] = json!(["root:write:fixture"]);
    let second = CapabilityProposal {
        proposing_chat: Some(chat.clone()),
        manifest: serde_json::from_value(body).unwrap(),
    };
    let proposed = store.propose_capability(BROWSER, &second).await.unwrap();
    assert_eq!(proposed.required_tier, ReviewTier::T2);
    assert!(matches!(
        change(
            &store,
            &second,
            LifecycleAction::Install {
                evidence: first_package.clone()
            }
        )
        .await,
        Err(TRANSITION)
    ));
    let mut review = review_evidence(&proposed);
    review.owner_approval = None;
    assert!(matches!(
        change(
            &store,
            &second,
            LifecycleAction::Review { evidence: review }
        )
        .await,
        Err(EVIDENCE)
    ));
    let mut review = review_evidence(&proposed);
    review.manifest_sha256 = first_package.manifest_sha256.clone();
    assert!(matches!(
        change(
            &store,
            &second,
            LifecycleAction::Review { evidence: review }
        )
        .await,
        Err(EVIDENCE)
    ));
    let review = review_evidence(&proposed);
    change(
        &store,
        &second,
        LifecycleAction::Review { evidence: review },
    )
    .await
    .unwrap();
    let package = PackageEvidence {
        version: second.manifest.v1().version.clone(),
        manifest_sha256: proposed.manifest_sha256,
        ..first_package.clone()
    };
    let wrong = PackageEvidence {
        source_commit: "b".repeat(40).try_into().unwrap(),
        ..package.clone()
    };
    assert!(matches!(
        change(
            &store,
            &second,
            LifecycleAction::Install { evidence: wrong }
        )
        .await,
        Err(EVIDENCE)
    ));
    assert!(matches!(
        change(
            &store,
            &second,
            LifecycleAction::Install {
                evidence: package.clone()
            }
        )
        .await,
        Err(TRANSITION)
    ));
    change(&store, &first, LifecycleAction::Disable)
        .await
        .unwrap();
    change(
        &store,
        &second,
        LifecycleAction::Install { evidence: package },
    )
    .await
    .unwrap();
    let view = store
        .chat_capabilities(RegistryViewer::OwnerBrowser(BROWSER), &chat, 0)
        .await
        .unwrap();
    assert!(
        view.capabilities.is_empty(),
        "old grants cannot authorize a new version"
    );

    let downgrade = sample("skill", "0.9.0", &chat);
    let proposed = store.propose_capability(BROWSER, &downgrade).await.unwrap();
    let review = review_evidence(&proposed);
    change(
        &store,
        &downgrade,
        LifecycleAction::Review { evidence: review },
    )
    .await
    .unwrap();
    let package = PackageEvidence {
        version: downgrade.manifest.v1().version.clone(),
        manifest_sha256: proposed.manifest_sha256,
        ..first_package
    };
    assert!(matches!(
        change(
            &store,
            &downgrade,
            LifecycleAction::Install { evidence: package }
        )
        .await,
        Err(ResourceError::Conflict("capability_version_downgrade"))
    ));
    store.close().await;
}

pub(crate) fn retirement(package: PackageEvidence) -> RetirementEvidence {
    RetirementEvidence {
        package,
        registration_release_sha256: proof("registrations-released"),
        owner_approval: None,
        archive: Some(StateArchiveEvidence {
            archive_sha256: proof("off-host-archive"),
            verified_restore_sha256: proof("isolated-restore-receipt"),
        }),
    }
}

#[tokio::test]
async fn repeated_health_failure_disables_and_stateful_retirement_needs_restore() {
    let (scratch, store, chat, _owner) = fixture().await;
    let proposal = sample("host_tool", "1.0.0", &chat);
    let package = install(&store, &proposal).await;
    health(&store, &proposal, &package, ProbeResult::Healthy)
        .await
        .unwrap();
    change(&store, &proposal, LifecycleAction::Activate)
        .await
        .unwrap();
    grant(&store, &proposal, &chat, true).await.unwrap();

    let status = health(&store, &proposal, &package, ProbeResult::Failed)
        .await
        .unwrap();
    assert_eq!(status.status.health, CapabilityHealth::Failed);
    assert_eq!(status.status.lifecycle, CapabilityLifecycle::Active);
    health(&store, &proposal, &package, ProbeResult::Failed)
        .await
        .unwrap();
    let disabled = health(&store, &proposal, &package, ProbeResult::Failed)
        .await
        .unwrap();
    assert_eq!(disabled.status.lifecycle, CapabilityLifecycle::Disabled);
    assert_eq!(
        disabled.retirement_candidate,
        Some(RetirementReason::PersistentFailure)
    );

    // The disabled/candidate state is durable across a restart.
    store.close().await;
    let store = Store::open(&scratch.db())
        .await
        .unwrap()
        .with_capability_lock_operations(true);
    let mut evidence = retirement(package.clone());
    evidence.archive = None;
    assert!(matches!(
        change(&store, &proposal, LifecycleAction::Retire { evidence }).await,
        Err(EVIDENCE)
    ));
    let retired = change(
        &store,
        &proposal,
        LifecycleAction::Retire {
            evidence: retirement(package),
        },
    )
    .await
    .unwrap();
    assert_eq!(retired.status.lifecycle, CapabilityLifecycle::Retired);
    assert!(matches!(
        change(&store, &proposal, LifecycleAction::Activate).await,
        Err(TRANSITION)
    ));
    assert!(matches!(
        grant(&store, &proposal, &chat, true).await,
        Err(ResourceError::Conflict("capability_grant_scope"))
    ));
    let page = store
        .chat_capabilities(RegistryViewer::OwnerBrowser(BROWSER), &chat, 0)
        .await
        .unwrap();
    assert!(page.capabilities.is_empty());
    let saved: Value = parse_json(
        &sqlx::query_scalar::<_, String>("SELECT finalizer FROM capability_versions")
            .fetch_one(&store.pool)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        saved["archive"]["verified_restore_sha256"],
        json!(proof("isolated-restore-receipt"))
    );
    store.close().await;
}

#[tokio::test]
async fn governance_rejects_browser_claims_forged_records_and_replays() {
    let (_scratch, store, chat, _) = fixture().await;
    let proposal = sample("skill", "1.0.0", &chat);
    let proposed = store.propose_capability(BROWSER, &proposal).await.unwrap();
    let manifest = proposal.manifest.v1();
    let evidence = review_evidence(&proposed);
    let valid_review = LifecycleAction::Review {
        evidence: evidence.clone(),
    };
    assert!(matches!(
        store
            .change_capability_lifecycle(BROWSER, &manifest.id, &manifest.version, &valid_review)
            .await,
        Err(ResourceError::Unauthorized)
    ));
    let (issuers, valid) = signed_action(&store, &proposal, valid_review).await;
    let mut forged = valid.clone();
    forged.independent_signature = Some(forged.train_signature.clone());
    assert!(matches!(
        store
            .apply_capability_train_action(
                &issuers,
                &forged,
                async |_| Ok(()),
                |_, _| Ok(()),
                || Ok(())
            )
            .await,
        Err(EVIDENCE)
    ));
    forged = valid.clone();
    forged.payload = forged
        .payload
        .replace("fixture/product", "different/product");
    assert!(matches!(
        store
            .apply_capability_train_action(
                &issuers,
                &forged,
                async |_| Ok(()),
                |_, _| Ok(()),
                || Ok(())
            )
            .await,
        Err(ResourceError::Unauthorized)
    ));
    let unmerged = LifecycleAction::Review {
        evidence: ReviewEvidence {
            merged_pull_request: 0,
            ..evidence
        },
    };
    let (_, signed_unmerged) = signed_action(&store, &proposal, unmerged).await;
    assert!(matches!(
        store
            .apply_capability_train_action(
                &issuers,
                &signed_unmerged,
                async |_| Ok(()),
                |_, _| Ok(()),
                || Ok(())
            )
            .await,
        Err(EVIDENCE)
    ));
    assert!(matches!(
        store
            .apply_capability_train_action(
                &issuers,
                &valid,
                async |_| Err(EVIDENCE),
                |_, _| Ok(()),
                || Ok(())
            )
            .await,
        Err(EVIDENCE)
    ));
    // Rotation wins after the evidence checks. Refusing the commit guard
    // must roll back both the lifecycle record and its audit event.
    let policy_changed = std::cell::Cell::new(false);
    assert!(matches!(
        store
            .apply_capability_train_action(
                &issuers,
                &valid,
                async |_| Ok(()),
                |_, _| {
                    policy_changed.set(true);
                    Ok(())
                },
                || {
                    assert!(policy_changed.get());
                    Err::<(), _>(ResourceError::Unauthorized)
                }
            )
            .await,
        Err(ResourceError::Unauthorized)
    ));
    let after_refusal = store.capability_registry(BROWSER, 0).await.unwrap();
    assert_eq!(
        after_refusal.entries[0].capability.status.lifecycle,
        CapabilityLifecycle::Proposed
    );
    assert_eq!(
        after_refusal.entries[0].capability.audit_sequence,
        proposed.audit_sequence
    );
    let reviewed = store
        .apply_capability_train_action(&issuers, &valid, async |_| Ok(()), |_, _| Ok(()), || Ok(()))
        .await
        .unwrap();
    assert_eq!(reviewed.status.lifecycle, CapabilityLifecycle::Reviewed);
    assert!(matches!(
        store
            .apply_capability_train_action(
                &issuers,
                &valid,
                async |_| Ok(()),
                |_, _| Ok(()),
                || Ok(())
            )
            .await,
        Err(EVIDENCE)
    ));
}

#[tokio::test]
async fn train_rollback_restores_predecessor_and_requires_state_and_fresh_health() {
    let (_scratch, store, chat, _) = fixture().await;
    let prior = sample("host_tool", "1.0.0", &chat);
    let prior_package = install(&store, &prior).await;
    health(&store, &prior, &prior_package, ProbeResult::Healthy)
        .await
        .unwrap();
    change(&store, &prior, LifecycleAction::Activate)
        .await
        .unwrap();
    grant(&store, &prior, &chat, true).await.unwrap();
    change(&store, &prior, LifecycleAction::Disable)
        .await
        .unwrap();
    let newer = sample("host_tool", "2.0.0", &chat);
    let newer_package = install(&store, &newer).await;
    grant(&store, &newer, &chat, true).await.unwrap();
    change(&store, &newer, LifecycleAction::Disable)
        .await
        .unwrap();

    let mut evidence = PackageRollbackEvidence {
        replacing_lock_sha256: newer_package.release_lock_sha256.clone(),
        restored_package: prior_package.clone(),
        restored_state: None,
        healthy_at_ms: Some(now_ms()),
    };
    let denied = LifecycleAction::Rollback {
        evidence: evidence.clone(),
    };
    let manifest = prior.manifest.v1();
    assert!(matches!(
        store
            .change_capability_lifecycle(BROWSER, &manifest.id, &manifest.version, &denied)
            .await,
        Err(ResourceError::Unauthorized)
    ));
    assert!(matches!(
        change(&store, &prior, denied).await,
        Err(EVIDENCE)
    ));
    evidence.restored_state = retirement(prior_package.clone()).archive;
    // Lock B retained V1 unchanged, between its original install under A and V2 under C.
    evidence.restored_package.release_lock_sha256 = proof("accepted lock B");
    let mut wrong_package = evidence.clone();
    wrong_package.restored_package.package_sha256 = proof("substituted package");
    assert!(matches!(
        change(
            &store,
            &prior,
            LifecycleAction::Rollback {
                evidence: wrong_package
            }
        )
        .await,
        Err(EVIDENCE)
    ));
    let mut stale = evidence.clone();
    stale.healthy_at_ms = Some(now_ms() - 120_000);
    assert!(matches!(
        change(
            &store,
            &prior,
            LifecycleAction::Rollback { evidence: stale }
        )
        .await,
        Err(ResourceError::Conflict("capability_health_gate"))
    ));
    let expected_package = evidence.restored_package.clone();
    let restored = change(&store, &prior, LifecycleAction::Rollback { evidence })
        .await
        .unwrap();
    assert_eq!(restored.status.lifecycle, CapabilityLifecycle::Active);
    assert_eq!(restored.status.health, CapabilityHealth::Healthy);
    assert_eq!(restored.package, Some(expected_package));
    let directory = store.capability_registry(BROWSER, 0).await.unwrap();
    assert!(directory.entries[0].capability.current_install);
    assert!(!directory.entries[1].capability.current_install);
    for entry in directory.entries {
        let grants: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM capability_chat_grants WHERE capability_seq=? AND enabled=1",
        )
        .bind(entry.cursor)
        .fetch_one(&store.pool)
        .await
        .unwrap();
        assert_eq!(grants, 0);
    }
    change(&store, &prior, LifecycleAction::Disable)
        .await
        .unwrap();
    let mut wrong = newer_package.clone();
    wrong.package_sha256 = proof("rebuilt at same version");
    assert!(matches!(
        change(&store, &newer, LifecycleAction::Install { evidence: wrong }).await,
        Err(EVIDENCE)
    ));
    let reapplied = change(
        &store,
        &newer,
        LifecycleAction::Install {
            evidence: newer_package,
        },
    )
    .await
    .unwrap();
    assert_eq!(reapplied.status.lifecycle, CapabilityLifecycle::Installed);
    assert_eq!(reapplied.status.health, CapabilityHealth::Unknown);
}

#[tokio::test]
async fn audit_stores_vetted_evidence_and_only_verified_signatures() {
    let (_scratch, store, chat, _) = fixture().await;
    let proposal = sample("skill", "1.0.0", &chat);
    let proposed = store.propose_capability(BROWSER, &proposal).await.unwrap();
    let review = review_evidence(&proposed);
    let package = PackageEvidence {
        version: proposal.manifest.v1().version.clone(),
        manifest_sha256: proposed.manifest_sha256,
        source_commit: review.source_commit.clone(),
        package_sha256: proof("package"),
        release_lock_sha256: proof("accepted lock"),
    };
    change(
        &store,
        &proposal,
        LifecycleAction::Review { evidence: review },
    )
    .await
    .unwrap();
    let (issuers, mut signed) = signed_action(
        &store,
        &proposal,
        LifecycleAction::Install { evidence: package },
    )
    .await;
    let sentinel = "unused-unchecked-owner-text";
    signed.owner_signature = Some(sentinel.into());
    store
        .apply_capability_train_action(
            &issuers,
            &signed,
            async |_| Ok(()),
            |_, _| Ok(()),
            || Ok(()),
        )
        .await
        .unwrap();
    let raw: String =
        sqlx::query_scalar("SELECT train_receipt FROM capability_audit WHERE event='installed'")
            .fetch_one(&store.pool)
            .await
            .unwrap();
    assert!(!raw.contains(sentinel));
    let receipt: Value = parse_json(&raw).unwrap();
    assert_eq!(receipt["payload_sha256"], crate::digest(&signed.payload));
    assert_eq!(receipt["action"]["action"]["action"], "install");
    assert_eq!(
        receipt["signatures"]["train"]["signature"],
        signed.train_signature
    );
    assert_eq!(receipt["signatures"].as_object().unwrap().len(), 1);
}

#[tokio::test]
async fn revoked_train_key_cannot_regain_authority_under_an_old_key_selection() {
    let (scratch, store, chat, _) = fixture().await;
    let proposal = sample("skill", "1.0.0", &chat);
    install(&store, &proposal).await;
    let (original, mut signed) = signed_action(&store, &proposal, LifecycleAction::Activate).await;
    let old_key = Ed25519KeyPair::from_seed_unchecked(&[1; 32]).unwrap();
    let new_key = Ed25519KeyPair::from_seed_unchecked(&[5; 32]).unwrap();
    assert!(original.authenticate(&signed).is_ok());
    let revoked = [crate::digest(&hex(old_key.public_key().as_ref()))];
    let rotated = issuer_policy(&new_key, 2, &revoked);
    assert!(rotated.authenticate(&signed).is_err());
    store.close().await;
    let store = Store::open(&scratch.db())
        .await
        .unwrap()
        .with_capability_lock_operations(true);
    let mut payload: Value = parse_json(&signed.payload).unwrap();
    payload["issuer_policy_revision"] = json!(2);
    signed.payload = payload.to_string();
    let message = format!("orkestr-capability-action-v1/train\n{}", signed.payload);
    signed.train_signature = hex(old_key.sign(message.as_bytes()).as_ref());
    let stale_selection_with_host_revocations = issuer_policy(&old_key, 2, &revoked);
    assert!(matches!(
        store
            .apply_capability_train_action(
                &stale_selection_with_host_revocations,
                &signed,
                async |_| Ok(()),
                |_, _| Ok(()),
                || Ok(())
            )
            .await,
        Err(ResourceError::Unauthorized)
    ));
    signed.train_signature = hex(new_key.sign(message.as_bytes()).as_ref());
    let accepted = store
        .apply_capability_train_action(
            &rotated,
            &signed,
            async |_| Ok(()),
            |_, _| Ok(()),
            || Ok(()),
        )
        .await
        .unwrap();
    assert_eq!(accepted.status.lifecycle, CapabilityLifecycle::Active);
    store.close().await;
}
