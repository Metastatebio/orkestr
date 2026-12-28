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
        approved_permissions_sha256: None,
        owner_approval_key_id: None,
        owner_approval_carried_from: None,
        release_statement: None,
        package_manifest: None,
        package_manifest_sha256: None,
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
        release_statement: None,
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
    // A newer version installs over the active predecessor, which stays disabled.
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

/// A release-stamped T2 watcher: `1.0.<release sequence>` with the given extra permissions.
/// `fs:write:` keeps it at T2; a read-only `fs:read:` mount alone is T1.
fn release(chat: &ConversationId, sequence: u64, extra: &[&str]) -> CapabilityProposal {
    let mut proposal = sample("watcher", &format!("1.0.{sequence}"), chat);
    let mut body = serde_json::to_value(&proposal.manifest).unwrap();
    let mut permissions = vec![
        json!("core:read:fixture"),
        json!("fs:write:fixture-evidence"),
    ];
    permissions.extend(extra.iter().map(|permission| json!(permission)));
    body["permissions"] = Value::Array(permissions);
    body["state"] = json!({"path":"/var/lib/orkestr/cap/example.watcher","backup":true});
    proposal.manifest = serde_json::from_value(body).unwrap();
    proposal
}

/// Propose and review one release version, as the train does before install.
async fn review_release(
    store: &Store,
    proposal: &CapabilityProposal,
    sequence: u64,
    owner_approval: Option<Uuid>,
) -> Result<(RegisteredCapability, PackageEvidence)> {
    let proposed = store.propose_capability(BROWSER, proposal).await?;
    let source_commit: SourceCommit = format!("{sequence:040x}").try_into().unwrap();
    let evidence = ReviewEvidence {
        source_commit: source_commit.clone(),
        owner_approval,
        ..review_evidence(&proposed)
    };
    let reviewed = change(store, proposal, LifecycleAction::Review { evidence }).await?;
    let package = PackageEvidence {
        version: proposal.manifest.v1().version.clone(),
        manifest_sha256: proposed.manifest_sha256,
        source_commit,
        package_sha256: proof(&format!("package r{sequence}")),
        release_lock_sha256: proof(&format!("release lock r{sequence}")),
    };
    Ok((reviewed, package))
}

/// The train's post-settle sequence for one release: install over the running
/// predecessor, report health, activate and issue the chat grants again.
async fn install_release(
    store: &Store,
    proposal: &CapabilityProposal,
    package: &PackageEvidence,
    chat: &ConversationId,
) -> Result<RegisteredCapability> {
    let evidence = package.clone();
    change(store, proposal, LifecycleAction::Install { evidence }).await?;
    health(store, proposal, package, ProbeResult::Healthy).await?;
    let active = change(store, proposal, LifecycleAction::Activate).await?;
    grant(store, proposal, chat, true).await?;
    Ok(active)
}

async fn row_state(store: &Store, proposal: &CapabilityProposal) -> (String, bool) {
    let manifest = proposal.manifest.v1();
    sqlx::query_as("SELECT lifecycle, current_install FROM capability_versions WHERE capability_id=? AND version=?")
        .bind(manifest.id.as_str())
        .bind(manifest.version.as_str())
        .fetch_one(&store.pool)
        .await
        .unwrap()
}

/// Whether the sealed live runner pin selects this version, and its live watcher timers.
async fn live_lane(store: &Store, owner: &OwnerId, proposal: &CapabilityProposal) -> (bool, i64) {
    let manifest = proposal.manifest.v1();
    let mut tx = store.pool.begin().await.unwrap();
    let row = version(&mut tx, owner, &manifest.id, &manifest.version)
        .await
        .unwrap();
    let qualified = store.live_runner(&row, manifest).unwrap().is_some();
    let timers = sqlx::query_scalar(
        "SELECT count(*) FROM capability_watch_timers WHERE capability_seq=? AND shadow=0",
    )
    .bind(row.seq)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    (qualified, timers)
}

#[test]
fn approved_permission_digest_is_canonical() {
    let manifest: CapabilityManifest = serde_json::from_value(json!({
        "schema_version": 1, "id": "example.tool", "version": "1.0.6161", "kind": "host_tool",
        "owner": {"thread": "thread:sample-maintainer"},
        "grants": {"default": "deny", "chats": ["chat:fixture-b", "chat:fixture-a"]},
        "permissions": ["fs:read:fixture", "credential:read:granted", "core:read:fixture"],
        "secrets": ["fixture-login"],
        "alert_route": {"default": "info", "to": "owner_thread", "escalate": "owner_digest"},
        "health": {"probe": "fixture/probe", "interval": "10s", "stale_after": "1m"},
        "operations": [
            {"name": "lookup", "permissions": ["core:read:fixture"], "input_schema": "lookup.json"},
            {"name": "fetch", "permissions": ["fs:read:fixture", "credential:read:granted"],
             "input_schema": "fetch.json"}
        ]
    }))
    .unwrap();
    // The release producer's Python reference computes the same digests.
    assert_eq!(
        lifecycle::approved_permissions(manifest.v1())
            .unwrap()
            .as_str(),
        "6398418d3ec1d5cb9163319b8128812d531ee67b27d590961e113643502a665c"
    );
    let hook: CapabilityManifest = serde_json::from_value(json!({
        "schema_version": 1, "id": "example.hook", "version": "1.0.6161", "kind": "hook",
        "owner": {"thread": "thread:sample-maintainer"},
        "grants": {"default": "deny", "chats": []},
        "permissions": ["core:read:fixture"],
        "state": {"path": "/var/lib/orkestr/cap/example.hook", "backup": true},
        "alert_route": {"default": "info", "to": "owner_thread", "escalate": "owner_digest"},
        "health": {"probe": "fixture/probe", "interval": "10s", "stale_after": "1m"},
        "subscribes": ["fixture.received"]
    }))
    .unwrap();
    assert_eq!(
        lifecycle::approved_permissions(hook.v1()).unwrap().as_str(),
        "00b42c5eb72c9bad1e89bf832a526741f17266b619d3daa80fd5cfcb8ebf7887"
    );
}

/// Change a release manifest's JSON.
fn edited(proposal: &CapabilityProposal, edit: impl FnOnce(&mut Value)) -> CapabilityProposal {
    let mut body = serde_json::to_value(&proposal.manifest).unwrap();
    edit(&mut body);
    CapabilityProposal {
        proposing_chat: proposal.proposing_chat.clone(),
        manifest: serde_json::from_value(body).unwrap(),
    }
}

/// Review without an owner approval or owner signature, under these issuers.
async fn review_without_owner(
    store: &Store,
    proposal: &CapabilityProposal,
    sequence: u64,
    issuers: Option<CapabilityIssuers>,
) -> Result<RegisteredCapability> {
    let proposed = store.propose_capability(BROWSER, proposal).await?;
    let evidence = ReviewEvidence {
        source_commit: format!("{sequence:040x}").try_into().unwrap(),
        owner_approval: None,
        ..review_evidence(&proposed)
    };
    let (default, mut signed) =
        signed_action(store, proposal, LifecycleAction::Review { evidence }).await;
    signed.owner_signature = None;
    store
        .apply_capability_train_action(
            &issuers.unwrap_or(default),
            &signed,
            async |_| Ok(()),
            |_, _| Ok(()),
            || Ok(()),
        )
        .await
}

/// The first release, approved once by the owner and running.
async fn approved_release(store: &Store, chat: &ConversationId) -> CapabilityProposal {
    let first = release(chat, 6161, &[]);
    let (_, package) = review_release(store, &first, 6161, Some(Uuid::from_u128(42)))
        .await
        .unwrap();
    install_release(store, &first, &package, chat)
        .await
        .unwrap();
    first
}

#[tokio::test]
async fn scope_changes_need_a_fresh_owner_signature() {
    let (_scratch, store, chat, _) = fixture().await;
    approved_release(&store, &chat).await;
    let unchanged = release(&chat, 6170, &[]);
    let carried = review_without_owner(&store, &unchanged, 6170, None)
        .await
        .unwrap();
    assert_eq!(
        carried.review.unwrap().owner_approval,
        Some(Uuid::from_u128(42))
    );

    // Moving operator posts to another conversation is a new scope.
    let redirected = edited(&release(&chat, 6175, &[]), |body| {
        body["owner"]["thread"] = json!("thread:some-other-group")
    });
    assert!(matches!(
        review_without_owner(&store, &redirected, 6175, None).await,
        Err(EVIDENCE)
    ));
    // So is turning the watcher into a hook with the same permissions.
    let hook = edited(&release(&chat, 6180, &[]), |body| {
        body["kind"] = json!("hook");
        body.as_object_mut().unwrap().remove("trigger");
        body["subscribes"] = json!(["fixture.received"]);
    });
    assert!(matches!(
        review_without_owner(&store, &hook, 6180, None).await,
        Err(EVIDENCE)
    ));
    let (reviewed, _) = review_release_again(&store, &hook, 6180, Some(Uuid::from_u128(44)))
        .await
        .unwrap();
    let fresh = reviewed.review.unwrap();
    assert_eq!(fresh.owner_approval, Some(Uuid::from_u128(44)));
    assert!(fresh.owner_approval_key_id.is_some());
    assert!(fresh.owner_approval_carried_from.is_none());
}

/// The proposed registry entry for this version, proposing it once.
async fn proposed(store: &Store, proposal: &CapabilityProposal) -> RegisteredCapability {
    let manifest = proposal.manifest.v1();
    match store.propose_capability(BROWSER, proposal).await {
        Ok(proposed) => proposed,
        Err(ResourceError::Conflict("capability_version_exists")) => store
            .capability_registry(BROWSER, 0)
            .await
            .unwrap()
            .entries
            .into_iter()
            .map(|entry| entry.capability)
            .find(|capability| capability.status.version == manifest.version)
            .unwrap(),
        Err(error) => panic!("propose failed: {error:?}"),
    }
}

type StatementEdit = fn(&mut Value);

/// A release statement for one capability version, signed by these seeds.
fn statement(
    proposal: &CapabilityProposal,
    sequence: u64,
    lock: &EvidenceDigest,
    signers: (u8, u8),
    edit: StatementEdit,
) -> SignedReleaseStatement {
    let manifest = proposal.manifest.v1();
    let scope = lifecycle::approved_permissions(manifest).unwrap();
    let mut body = json!({
        "audience": "fixture", "issuer_policy_revision": 1,
        "source_commit": format!("{sequence:040x}"), "ops_head": "b".repeat(40),
        "release_lock_sha256": lock, "signed_at_ms": now_ms() - 1_000,
        "expires_at_ms": now_ms() + 3_600_000,
        "capabilities": [{"id": manifest.id, "version": manifest.version,
                          "manifest_sha256": crate::digest(&json(&proposal.manifest).unwrap()),
                          "package_manifest_sha256": crate::digest(&json(&proposal.manifest).unwrap()),
                          "approved_permissions_sha256": scope}]
    });
    edit(&mut body);
    let text = body.to_string();
    let sign = |seed: u8, role: &str| {
        let key = Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).unwrap();
        hex(key
            .sign(format!("orkestr-capability-release-v1/{role}\n{text}").as_bytes())
            .as_ref())
    };
    SignedReleaseStatement {
        independent_signature: sign(signers.0, "independent"),
        coordinator_signature: sign(signers.1, "coordinator"),
        statement: text,
    }
}

/// Review with the train signature and a release statement only.
async fn review_with_statement(
    store: &Store,
    proposal: &CapabilityProposal,
    sequence: u64,
    release: SignedReleaseStatement,
) -> Result<RegisteredCapability> {
    let proposed = proposed(store, proposal).await;
    let evidence = ReviewEvidence {
        source_commit: format!("{sequence:040x}").try_into().unwrap(),
        owner_approval: None,
        ..review_evidence(&proposed)
    };
    let (issuers, mut signed) =
        signed_action(store, proposal, LifecycleAction::Review { evidence }).await;
    signed.independent_signature = None;
    signed.coordinator_signature = None;
    signed.owner_signature = None;
    signed.release_statement = Some(release);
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

#[tokio::test]
async fn release_statement_co_signs_a_carried_upgrade() {
    let (_scratch, store, chat, _) = fixture().await;
    approved_release(&store, &chat).await;
    let second = release(&chat, 6175, &[]);
    let lock = proof("release lock r6175");
    let refused: [(&str, StatementEdit); 11] = [
        ("version", |body| {
            body["capabilities"][0]["version"] = json!("1.0.6176")
        }),
        ("digest", |body| {
            body["capabilities"][0]["approved_permissions_sha256"] = json!("c".repeat(64))
        }),
        ("source", |body| {
            body["source_commit"] = json!(format!("{:040x}", 6176))
        }),
        ("expired", |body| {
            body["signed_at_ms"] = json!(now_ms() - 7_200_000);
            body["expires_at_ms"] = json!(now_ms() - 1);
        }),
        ("over a day", |body| {
            body["expires_at_ms"] = json!(now_ms() + 25 * 3_600_000)
        }),
        ("audience", |body| body["audience"] = json!("other")),
        ("other capability", |body| {
            body["capabilities"][0]["id"] = json!("example.other")
        }),
        ("other manifest", |body| {
            body["capabilities"][0]["manifest_sha256"] = json!("d".repeat(64))
        }),
        ("other package manifest", |body| {
            body["capabilities"][0]["package_manifest_sha256"] = json!("e".repeat(64))
        }),
        // The validity window cannot overflow into an unbounded statement.
        ("signed at the minimum", |body| {
            body["signed_at_ms"] = json!(i64::MIN)
        }),
        ("signed in the future", |body| {
            body["signed_at_ms"] = json!(now_ms() + 120_000)
        }),
    ];
    for (name, edit) in refused {
        let release = statement(&second, 6175, &lock, (2, 3), edit);
        let result = review_with_statement(&store, &second, 6175, release).await;
        assert!(matches!(result, Err(EVIDENCE)), "{name}: {result:?}");
    }
    // A statement signed by any other key is refused.
    for signers in [(9, 3), (2, 9)] {
        let release = statement(&second, 6175, &lock, signers, |_| ());
        assert!(matches!(
            review_with_statement(&store, &second, 6175, release).await,
            Err(EVIDENCE)
        ));
    }

    let release = statement(&second, 6175, &lock, (2, 3), |_| ());
    let signed_statement = release.statement.clone();
    let reviewed = review_with_statement(&store, &second, 6175, release)
        .await
        .unwrap();
    let review = reviewed.review.unwrap();
    assert_eq!(review.owner_approval, Some(Uuid::from_u128(42)));
    assert!(review.owner_approval_carried_from.is_some());
    let accepted = review.release_statement.unwrap();
    assert_eq!(accepted.release_lock_sha256, lock);
    assert_eq!(accepted.ops_head.as_str(), "b".repeat(40));
    assert_eq!(accepted.statement, signed_statement);
    assert_eq!(
        accepted.statement_sha256.as_str(),
        crate::digest(&signed_statement)
    );

    // Install needs the statement's release lock.
    let package = PackageEvidence {
        version: second.manifest.v1().version.clone(),
        manifest_sha256: reviewed.manifest_sha256,
        source_commit: review.source_commit,
        package_sha256: proof("package r6175"),
        release_lock_sha256: proof("another lock"),
    };
    assert!(matches!(
        change(
            &store,
            &second,
            LifecycleAction::Install {
                evidence: package.clone()
            }
        )
        .await,
        Err(EVIDENCE)
    ));
    let package = PackageEvidence {
        release_lock_sha256: lock,
        ..package
    };
    let active = install_release(&store, &second, &package, &chat)
        .await
        .unwrap();
    assert_eq!(active.status.lifecycle, CapabilityLifecycle::Active);
}

#[tokio::test]
async fn release_statement_binds_the_full_proposed_manifest() {
    let (_scratch, store, chat, _) = fixture().await;
    approved_release(&store, &chat).await;
    let changes: [(u64, StatementEdit); 2] = [
        (6177, |body| body["health"]["stale_after"] = json!("5m")),
        (6178, |body| body["trigger"]["schedule"] = json!("*:0/5")),
    ];
    for (sequence, change) in changes {
        // The statement signs the manifest as built; the train proposes a
        // different health probe or schedule with the same approved scope.
        let signed_for = release(&chat, sequence, &[]);
        let proposed = edited(&signed_for, change);
        assert_eq!(
            lifecycle::approved_permissions(proposed.manifest.v1()).unwrap(),
            lifecycle::approved_permissions(signed_for.manifest.v1()).unwrap()
        );
        let release = statement(&signed_for, sequence, &proof("lock"), (2, 3), |_| ());
        assert!(matches!(
            review_with_statement(&store, &proposed, sequence, release).await,
            Err(EVIDENCE)
        ));
    }
}

/// Carried review of a proposal built from this packaged `orkestr.json`.
async fn review_packaged(
    store: &Store,
    proposal: &CapabilityProposal,
    sequence: u64,
    packaged: &str,
) -> Result<RegisteredCapability> {
    let proposed = proposed(store, proposal).await;
    let evidence = ReviewEvidence {
        source_commit: format!("{sequence:040x}").try_into().unwrap(),
        owner_approval: None,
        package_manifest: Some(packaged.to_owned()),
        ..review_evidence(&proposed)
    };
    let (issuers, mut signed) =
        signed_action(store, proposal, LifecycleAction::Review { evidence }).await;
    signed.owner_signature = None;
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

#[tokio::test]
async fn install_names_the_packaged_manifest_under_the_grant_overlay() {
    let (_scratch, store, chat, _) = fixture().await;
    approved_release(&store, &chat).await;
    // The package ships without chat grants; the train proposes it with the
    // predecessor's approved grant scope added.
    let overlaid = release(&chat, 6175, &[]);
    let raw = |edit: StatementEdit| {
        let mut body = serde_json::to_value(&overlaid.manifest).unwrap();
        body["grants"]["chats"] = json!([]);
        edit(&mut body);
        body.to_string()
    };
    let packaged = raw(|_| ());
    // A packaged file that differs in anything but the grant scope is refused,
    // and so is a repeated key even when its last copy would match.
    let refused: [(&str, String); 5] = [
        (
            "health",
            raw(|body| body["health"]["stale_after"] = json!("5m")),
        ),
        (
            "permissions",
            raw(|body| body["permissions"] = json!(["core:read:fixture"])),
        ),
        ("not a manifest", "{\"grants\":{}}".into()),
        (
            "repeated permissions",
            packaged.replacen(
                "\"permissions\":[",
                "\"permissions\":[\"root:write:fixture\"],\"permissions\":[",
                1,
            ),
        ),
        (
            "repeated owner",
            packaged.replacen(
                "\"owner\":{",
                "\"owner\":{\"thread\":\"thread:other\"},\"owner\":{",
                1,
            ),
        ),
    ];
    for (name, packaged) in refused {
        let result = review_packaged(&store, &overlaid, 6175, &packaged).await;
        assert!(matches!(result, Err(EVIDENCE)), "{name}: {result:?}");
    }
    let reviewed = review_packaged(&store, &overlaid, 6175, &packaged)
        .await
        .unwrap();
    let review = reviewed.review.clone().unwrap();
    assert_eq!(review.owner_approval, Some(Uuid::from_u128(42)));
    assert!(review.package_manifest.is_none());
    let package_manifest = review.package_manifest_sha256.unwrap();
    assert_eq!(package_manifest.as_str(), crate::digest(&packaged));
    assert_ne!(package_manifest, reviewed.manifest_sha256);

    // Install evidence must name the packaged file, not the overlaid manifest.
    let package = PackageEvidence {
        version: overlaid.manifest.v1().version.clone(),
        manifest_sha256: reviewed.manifest_sha256.clone(),
        source_commit: review.source_commit,
        package_sha256: proof("package r6175"),
        release_lock_sha256: proof("release lock r6175"),
    };
    assert!(matches!(
        change(
            &store,
            &overlaid,
            LifecycleAction::Install {
                evidence: package.clone()
            }
        )
        .await,
        Err(EVIDENCE)
    ));
    let package = PackageEvidence {
        manifest_sha256: package_manifest,
        ..package
    };
    let active = install_release(&store, &overlaid, &package, &chat)
        .await
        .unwrap();
    assert_eq!(active.status.lifecycle, CapabilityLifecycle::Active);
}

#[tokio::test]
async fn core_alone_records_approval_provenance() {
    let (_scratch, store, chat, _) = fixture().await;
    approved_release(&store, &chat).await;
    let second = release(&chat, 6175, &[]);
    let proposed = proposed(&store, &second).await;
    let origin = CarriedApproval {
        audit_sequence: 1,
        owner_key_id: proof("owner key"),
    };
    let release = ReleaseReview {
        statement_sha256: proof("statement"),
        ops_head: "b".repeat(40).try_into().unwrap(),
        release_lock_sha256: proof("lock"),
        statement: "{}".into(),
    };
    for evidence in [
        ReviewEvidence {
            owner_approval_key_id: Some(proof("owner key")),
            ..review_evidence(&proposed)
        },
        ReviewEvidence {
            owner_approval_carried_from: Some(origin),
            ..review_evidence(&proposed)
        },
        ReviewEvidence {
            release_statement: Some(release),
            ..review_evidence(&proposed)
        },
        ReviewEvidence {
            package_manifest_sha256: Some(proof("packaged")),
            ..review_evidence(&proposed)
        },
    ] {
        assert!(matches!(
            change(&store, &second, LifecycleAction::Review { evidence }).await,
            Err(EVIDENCE)
        ));
    }
}

#[tokio::test]
async fn fresh_approval_still_needs_online_signatures() {
    let (_scratch, store, chat, _) = fixture().await;
    approved_release(&store, &chat).await;
    let wider = release(&chat, 6180, &["net:egress:fixture-site"]);
    let release = statement(&wider, 6180, &proof("release lock"), (2, 3), |_| ());
    assert!(matches!(
        review_with_statement(&store, &wider, 6180, release).await,
        Err(EVIDENCE)
    ));
    let (reviewed, _) = review_release_again(&store, &wider, 6180, Some(Uuid::from_u128(45)))
        .await
        .unwrap();
    let review = reviewed.review.unwrap();
    assert_eq!(review.owner_approval, Some(Uuid::from_u128(45)));
    assert!(review.release_statement.is_none());
}

#[tokio::test]
async fn train_overlays_the_approved_grant_scope_before_propose() {
    let (_scratch, store, chat, _) = fixture().await;
    approved_release(&store, &chat).await;
    // The packaged manifest grants no chats. Without the overlay its scope differs.
    let packaged = edited(&release(&chat, 6175, &[]), |body| {
        body["grants"]["chats"] = json!([])
    });
    assert!(matches!(
        review_without_owner(&store, &packaged, 6175, None).await,
        Err(EVIDENCE)
    ));
    // With the predecessor's approved grant scope overlaid, the approval carries.
    let overlaid = release(&chat, 6176, &[]);
    let reviewed = review_without_owner(&store, &overlaid, 6176, None)
        .await
        .unwrap();
    assert_eq!(
        reviewed.review.unwrap().owner_approval,
        Some(Uuid::from_u128(42))
    );
}

#[tokio::test]
async fn owner_stop_and_key_changes_end_the_carried_approval() {
    // An owner disable or retirement nomination stops the carry.
    for stop in [
        LifecycleAction::Disable,
        LifecycleAction::NominateRetirement,
    ] {
        let (_scratch, store, chat, _) = fixture().await;
        let first = approved_release(&store, &chat).await;
        change(&store, &first, stop).await.unwrap();
        assert!(matches!(
            review_without_owner(&store, &release(&chat, 6175, &[]), 6175, None).await,
            Err(EVIDENCE)
        ));
    }

    // A rotated or revoked owner key ends it too.
    let train = Ed25519KeyPair::from_seed_unchecked(&[1; 32]).unwrap();
    let key = |seed| {
        hex(Ed25519KeyPair::from_seed_unchecked(&[seed; 32])
            .unwrap()
            .public_key()
            .as_ref())
    };
    let policy = |owner: String, revoked: Vec<String>| {
        CapabilityIssuers::from_config(
            &json!({
                "audience": "fixture", "repository": "fixture/product", "revision": 1,
                "revoked_key_ids": revoked, "train": hex(train.public_key().as_ref()),
                "independent": key(2), "coordinator": key(3), "owner": owner,
            })
            .to_string(),
        )
        .unwrap()
    };
    let rotated = policy(key(6), Vec::new());
    let revoked = policy(key(4), vec![crate::digest(&key(4))]);
    for (sequence, issuers) in [(6175, rotated), (6176, revoked)] {
        let (_scratch, store, chat, _) = fixture().await;
        approved_release(&store, &chat).await;
        assert!(matches!(
            review_without_owner(
                &store,
                &release(&chat, sequence, &[]),
                sequence,
                Some(issuers)
            )
            .await,
            Err(EVIDENCE)
        ));
    }
}

#[tokio::test]
async fn consecutive_releases_upgrade_in_place_and_roll_back() {
    let (scratch, store, chat, owner) = fixture().await;
    let approval = Uuid::from_u128(42);

    // The hard switch records the owner's T2 approval once.
    let first = release(&chat, 6161, &[]);
    let (reviewed, first_package) = review_release(&store, &first, 6161, Some(approval))
        .await
        .unwrap();
    assert_eq!(reviewed.required_tier, ReviewTier::T2);
    let first_review = reviewed.review.unwrap();
    let scope = first_review.approved_permissions_sha256.clone().unwrap();
    assert!(first_review.owner_approval_key_id.is_some());
    assert!(first_review.owner_approval_carried_from.is_none());
    let active = install_release(&store, &first, &first_package, &chat)
        .await
        .unwrap();
    assert_eq!(active.status.lifecycle, CapabilityLifecycle::Active);

    // The next release's staging rebinds the live runner pin to its package
    // before the train installs it. The running predecessor stops qualifying.
    let second = release(&chat, 6175, &[]);
    let runner = runner::LiveRunner {
        package_sha256: proof("package r6175"),
        target: Uuid::from_u128(7),
    };
    store.close().await;
    let store = Store::open(&scratch.db())
        .await
        .unwrap()
        .with_capability_lock_operations(true)
        .with_live_capability_runners(runner::LiveRunners::from([(
            second.manifest.v1().id.clone(),
            runner,
        )]));
    assert_eq!(live_lane(&store, &owner, &first).await, (false, 1));

    // It keeps the approval for the same permissions, secrets and grant
    // scopes, and installs over the running predecessor.
    let (reviewed, second_package) = review_release(&store, &second, 6175, None).await.unwrap();
    let carried = reviewed.review.unwrap();
    assert_eq!(carried.owner_approval, Some(approval));
    assert_eq!(carried.approved_permissions_sha256, Some(scope.clone()));
    // The carried approval names the owner-signed review it comes from.
    let origin = carried.owner_approval_carried_from.unwrap();
    assert_eq!(
        Some(origin.owner_key_id),
        first_review.owner_approval_key_id
    );
    assert!(carried.owner_approval_key_id.is_none());
    let signed_review: i64 = sqlx::query_scalar(
        "SELECT max(a.seq) FROM capability_audit a JOIN capability_versions v ON v.seq=a.capability_seq
         WHERE v.version='1.0.6161' AND a.event='reviewed'",
    )
    .fetch_one(&store.pool)
    .await
    .unwrap();
    assert_eq!(origin.audit_sequence, signed_review);
    let active = install_release(&store, &second, &second_package, &chat)
        .await
        .unwrap();
    assert_eq!(active.status.lifecycle, CapabilityLifecycle::Active);
    assert_eq!(active.package, Some(second_package.clone()));
    assert_eq!(row_state(&store, &first).await, ("disabled".into(), false));
    assert_eq!(row_state(&store, &second).await, ("active".into(), true));
    assert_eq!(live_lane(&store, &owner, &first).await, (false, 0));
    assert_eq!(live_lane(&store, &owner, &second).await, (true, 1));

    // A manual downgrade is still refused.
    let older = release(&chat, 6170, &[]);
    let (_, older_package) = review_release(&store, &older, 6170, None).await.unwrap();
    assert!(matches!(
        change(
            &store,
            &older,
            LifecycleAction::Install {
                evidence: older_package
            }
        )
        .await,
        Err(ResourceError::Conflict("capability_version_downgrade"))
    ));
    assert_eq!(row_state(&store, &second).await, ("active".into(), true));

    // A changed permission set needs a fresh owner approval.
    let wider = release(&chat, 6180, &["net:egress:fixture-site"]);
    assert!(matches!(
        review_release(&store, &wider, 6180, None).await,
        Err(EVIDENCE)
    ));
    let (reviewed, _) = review_release_again(&store, &wider, 6180, Some(Uuid::from_u128(43)))
        .await
        .unwrap();
    let fresh = reviewed.review.unwrap();
    assert_eq!(fresh.owner_approval, Some(Uuid::from_u128(43)));
    assert_ne!(fresh.approved_permissions_sha256, Some(scope));

    // Rolling the release back restores the previous release's package.
    change(&store, &second, LifecycleAction::Disable)
        .await
        .unwrap();
    let evidence = PackageRollbackEvidence {
        replacing_lock_sha256: second_package.release_lock_sha256.clone(),
        restored_package: first_package.clone(),
        restored_state: retirement(first_package.clone()).archive,
        healthy_at_ms: Some(now_ms()),
    };
    let restored = change(&store, &first, LifecycleAction::Rollback { evidence })
        .await
        .unwrap();
    assert_eq!(restored.status.lifecycle, CapabilityLifecycle::Active);
    assert_eq!(restored.package, Some(first_package));
    grant(&store, &first, &chat, true).await.unwrap();
    assert_eq!(row_state(&store, &first).await, ("active".into(), true));
    assert_eq!(row_state(&store, &second).await, ("disabled".into(), false));
}

/// Review a version that was already proposed by an earlier, refused review.
async fn review_release_again(
    store: &Store,
    proposal: &CapabilityProposal,
    sequence: u64,
    owner_approval: Option<Uuid>,
) -> Result<(RegisteredCapability, PackageEvidence)> {
    let manifest = proposal.manifest.v1();
    let proposed = store
        .capability_registry(BROWSER, 0)
        .await?
        .entries
        .into_iter()
        .map(|entry| entry.capability)
        .find(|capability| capability.status.version == manifest.version)
        .ok_or(ResourceError::NotFound)?;
    let source_commit: SourceCommit = format!("{sequence:040x}").try_into().unwrap();
    let evidence = ReviewEvidence {
        source_commit: source_commit.clone(),
        owner_approval,
        ..review_evidence(&proposed)
    };
    let reviewed = change(store, proposal, LifecycleAction::Review { evidence }).await?;
    let package = PackageEvidence {
        version: manifest.version.clone(),
        manifest_sha256: proposed.manifest_sha256,
        source_commit,
        package_sha256: proof(&format!("package r{sequence}")),
        release_lock_sha256: proof(&format!("release lock r{sequence}")),
    };
    Ok((reviewed, package))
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

/// The review a T1 version needs: train, independent and coordinator signatures, no owner key.
async fn review_t1(
    store: &Store,
    proposal: &CapabilityProposal,
    proposed: &RegisteredCapability,
    sequence: u64,
    strip: impl FnOnce(&mut SignedCapabilityAction),
) -> Result<RegisteredCapability> {
    let evidence = ReviewEvidence {
        source_commit: format!("{sequence:040x}").try_into().unwrap(),
        owner_approval: None,
        ..review_evidence(proposed)
    };
    let (issuers, mut signed) =
        signed_action(store, proposal, LifecycleAction::Review { evidence }).await;
    signed.owner_signature = None;
    strip(&mut signed);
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

#[tokio::test]
async fn owner_notices_and_read_only_mounts_are_coordinator_reviewed() {
    let (_scratch, store, chat, _owner) = fixture().await;
    // The shape of a host monitor watcher: all-chat reads, a host-named
    // read-only evidence mount and notices to the owner's own thread.
    let monitor = |sequence: u64| {
        edited(&release(&chat, sequence, &[]), |body| {
            body["permissions"] = json!([
                "core:read:all-conversations",
                "fs:read:fixture-evidence",
                "host:deliver:owner-notice",
                "core:deliver:operator-alert",
            ]);
        })
    };
    let first = monitor(6161);
    let proposed = store.propose_capability(BROWSER, &first).await.unwrap();
    assert_eq!(proposed.required_tier, ReviewTier::T1);

    // T1 still needs the independent and the coordinator signature.
    let no_coordinator = review_t1(&store, &first, &proposed, 6161, |signed| {
        signed.coordinator_signature = None;
    })
    .await;
    assert!(matches!(no_coordinator, Err(EVIDENCE)));
    let no_independent = review_t1(&store, &first, &proposed, 6161, |signed| {
        signed.independent_signature = None;
    })
    .await;
    assert!(matches!(no_independent, Err(EVIDENCE)));

    let reviewed = review_t1(&store, &first, &proposed, 6161, |_| ())
        .await
        .unwrap();
    assert_eq!(reviewed.required_tier, ReviewTier::T1);
    let review = reviewed.review.clone().unwrap();
    assert!(review.owner_approval.is_none() && review.owner_approval_key_id.is_none());
    let package = PackageEvidence {
        version: first.manifest.v1().version.clone(),
        manifest_sha256: proposed.manifest_sha256.clone(),
        source_commit: format!("{:040x}", 6161).try_into().unwrap(),
        package_sha256: proof("package r6161"),
        release_lock_sha256: proof("release lock r6161"),
    };
    let active = install_release(&store, &first, &package, &chat)
        .await
        .unwrap();
    assert_eq!(active.status.lifecycle, CapabilityLifecycle::Active);

    // Host-named reads stay T2 outside a confined watcher: a host tool or skill
    // could mount a directory area, and a watcher with egress could send what it read.
    for (kind, sequence, permissions) in [
        ("host_tool", 6180, json!(["fs:read:fixture-evidence"])),
        (
            "host_tool",
            6181,
            json!(["fs:read:fixture-evidence", "host:deliver:owner-notice"]),
        ),
        ("skill", 6182, json!(["fs:read:fixture-evidence"])),
        (
            "watcher",
            6183,
            json!([
                "core:read:fixture",
                "fs:read:fixture-evidence",
                "net:egress:fixture-site"
            ]),
        ),
    ] {
        let wider = shaped(
            &chat,
            kind,
            &format!("example.read-{sequence}"),
            sequence,
            permissions,
        );
        let proposed = store.propose_capability(BROWSER, &wider).await.unwrap();
        assert_eq!(proposed.required_tier, ReviewTier::T2, "{kind} {sequence}");
        assert!(matches!(
            review_t1(&store, &wider, &proposed, sequence, |_| ()).await,
            Err(EVIDENCE)
        ));
    }

    // A write mount, any other host effect and a new secret stay T2: no owner
    // signature, no review.
    for (sequence, permissions) in [
        (
            6170,
            json!(["core:read:fixture", "fs:write:fixture-evidence"]),
        ),
        (6171, json!(["core:read:fixture", "host:deliver:fixture"])),
        (
            6172,
            json!([
                "core:read:fixture",
                "fs:read:fixture-evidence",
                "credential:read:granted"
            ]),
        ),
    ] {
        let wider = edited(&release(&chat, sequence, &[]), move |body| {
            body["permissions"] = permissions;
            if sequence == 6172 {
                body["secrets"] = json!(["fixture-login"]);
            }
        });
        let proposed = store.propose_capability(BROWSER, &wider).await.unwrap();
        assert_eq!(proposed.required_tier, ReviewTier::T2, "{sequence}");
        assert!(matches!(
            review_t1(&store, &wider, &proposed, sequence, |_| ()).await,
            Err(EVIDENCE)
        ));
    }
    store.close().await;
}

/// A minimal manifest of `kind` with the given ID and permissions (no state, no secrets).
fn shaped(
    chat: &ConversationId,
    kind: &str,
    id: &str,
    sequence: u64,
    permissions: Value,
) -> CapabilityProposal {
    edited(&sample(kind, &format!("1.0.{sequence}"), chat), |body| {
        body["id"] = json!(id);
        body["permissions"] = permissions.clone();
        body["state"] = Value::Null;
        if kind == "host_tool" {
            body["operations"] =
                json!([{"name": "run", "permissions": permissions, "input_schema": "run.json"}]);
        }
    })
}

/// The kinds and permissions of the four switched platform packages, as their
/// `orkestr.yaml` declares them (`capabilities/tests/test_standby_tiers.py` keeps
/// this file equal to the manifests).
const STANDBY_TIERS: &str = include_str!("standby_tiers.json");

#[tokio::test]
async fn the_four_switched_packages_review_at_t1_without_the_owner() {
    let (_scratch, store, chat, _owner) = fixture().await;
    let table: std::collections::BTreeMap<String, Value> =
        serde_json::from_str(STANDBY_TIERS).unwrap();
    assert_eq!(table.len(), 4);
    for (index, (id, shape)) in table.iter().enumerate() {
        let sequence = 6300 + index as u64;
        let kind = shape["kind"].as_str().unwrap();
        let package = shaped(&chat, kind, id, sequence, shape["permissions"].clone());
        let proposed = store.propose_capability(BROWSER, &package).await.unwrap();
        assert_eq!(proposed.required_tier, ReviewTier::T1, "{id}");
        let reviewed = review_t1(&store, &package, &proposed, sequence, |_| ())
            .await
            .unwrap();
        assert_eq!(reviewed.required_tier, ReviewTier::T1, "{id}");
    }
    store.close().await;
}

#[tokio::test]
async fn a_kind_change_between_versions_needs_the_owner() {
    let (_scratch, store, chat, _owner) = fixture().await;
    let stateful = |kind: &str, id: &str, sequence: u64, permissions: Value| {
        edited(&shaped(&chat, kind, id, sequence, permissions), |body| {
            body["state"] = json!({"path": format!("/var/lib/orkestr/cap/{id}"), "backup": true});
        })
    };
    // A confined watcher that could copy host evidence into its state directory.
    let watcher = stateful(
        "watcher",
        "probe.carry",
        7200,
        json!(["core:read:fixture", "fs:read:fixture-evidence"]),
    );
    let proposed = store.propose_capability(BROWSER, &watcher).await.unwrap();
    assert_eq!(proposed.required_tier, ReviewTier::T1);
    // Later host-tool versions of the same ID would get that state directory and are
    // each T1 on their own permissions; the kind change makes them T2.
    for (sequence, permissions) in [
        (7201, json!(["net:egress:fixture-site"])),
        (7202, json!(["core:deliver:operator-alert"])),
    ] {
        let tool = stateful("host_tool", "probe.carry", sequence, permissions);
        let proposed = store.propose_capability(BROWSER, &tool).await.unwrap();
        assert_eq!(proposed.required_tier, ReviewTier::T2, "{sequence}");
        assert!(matches!(
            review_t1(&store, &tool, &proposed, sequence, |_| ()).await,
            Err(EVIDENCE)
        ));
    }
    // The earlier watcher now has other-kind versions too, so its review needs the owner.
    assert!(matches!(
        review_t1(&store, &watcher, &proposed, 7200, |_| ()).await,
        Err(EVIDENCE)
    ));
    // The reverse order is refused the same way.
    let tool = stateful(
        "host_tool",
        "probe.reverse",
        7210,
        json!(["core:deliver:operator-alert"]),
    );
    let proposed = store.propose_capability(BROWSER, &tool).await.unwrap();
    assert_eq!(proposed.required_tier, ReviewTier::T1);
    let watcher = stateful(
        "watcher",
        "probe.reverse",
        7211,
        json!(["core:read:fixture", "fs:read:fixture-evidence"]),
    );
    let proposed = store.propose_capability(BROWSER, &watcher).await.unwrap();
    assert_eq!(proposed.required_tier, ReviewTier::T2);
    // Versions that keep their kind keep their tier.
    let next = stateful(
        "watcher",
        "probe.same",
        7220,
        json!(["core:read:fixture", "fs:read:fixture-evidence"]),
    );
    store.propose_capability(BROWSER, &next).await.unwrap();
    let later = stateful(
        "watcher",
        "probe.same",
        7221,
        json!(["core:read:fixture", "fs:read:fixture-evidence"]),
    );
    let proposed = store.propose_capability(BROWSER, &later).await.unwrap();
    assert_eq!(proposed.required_tier, ReviewTier::T1);
    review_t1(&store, &later, &proposed, 7221, |_| ())
        .await
        .unwrap();
    store.close().await;
}
