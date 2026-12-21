use super::{governance::VerifiedReceipt, runner::alerts, *};
use orkestr_v2_contracts::capability::HealthProbe;

const REPEATED_FAILURES: i64 = 3;

impl Store {
    pub async fn propose_capability(
        &self,
        credential: &str,
        proposal: &CapabilityProposal,
    ) -> Result<RegisteredCapability> {
        let manifest = proposal.manifest.v1();
        let body = json(&proposal.manifest)?;
        if body.len() > REGISTRY_BODY_MAX {
            return Err(ResourceError::Invalid);
        }
        semver::Version::parse(manifest.version.as_str()).map_err(|_| ResourceError::Invalid)?;
        let (mut tx, owner) = self.registry_owner(credential, true).await?;
        if let Some(chat) = &proposal.proposing_chat {
            crate::conversation_resources::owned(&mut tx, &owner, chat).await?;
        }
        let proposing_chat = proposal.proposing_chat.as_ref().map(ToString::to_string);
        let previous = current(&mut tx, &owner, &manifest.id).await?;
        let kind_change = kind_changes(&mut tx, &owner.to_string(), manifest).await?;
        let tier = tier(
            manifest,
            proposing_chat.as_deref(),
            previous.as_ref(),
            kind_change,
        )?;
        let seq: i64 = sqlx::query_scalar(
            "INSERT INTO capability_versions(owner_id,capability_id,version,manifest,manifest_sha256,proposing_conversation_id,required_tier,lifecycle)
             VALUES(?,?,?,?,?,?,?,'proposed') ON CONFLICT(owner_id,capability_id,version) DO NOTHING RETURNING seq",
        )
        .bind(owner.to_string())
        .bind(manifest.id.as_str())
        .bind(manifest.version.as_str())
        .bind(&body)
        .bind(crate::digest(&body))
        .bind(proposing_chat)
        .bind(tier as i64)
        .fetch_optional(&mut *tx)
        .await
        .map_err(unavailable)?
        .ok_or(ResourceError::Conflict("capability_version_exists"))?;
        event(&mut tx, seq, None, "proposed").await?;
        let row = version(&mut tx, &owner, &manifest.id, &manifest.version).await?;
        let status = row.registered(now_ms())?;
        self.commit_registry_write(tx).await?;
        Ok(status)
    }

    pub async fn change_capability_lifecycle(
        &self,
        credential: &str,
        id: &CapabilityId,
        revision: &PackageVersion,
        action: &LifecycleAction,
    ) -> Result<RegisteredCapability> {
        self.check_capability_action(action)?;
        if !matches!(
            action,
            LifecycleAction::Disable | LifecycleAction::NominateRetirement
        ) {
            return Err(ResourceError::Unauthorized);
        }
        let (mut tx, owner) = self.registry_owner(credential, true).await?;
        let updated = self
            .transition(&mut tx, &owner, id, revision, action, None)
            .await?;
        self.commit_registry_write(tx).await?;
        Ok(updated)
    }

    pub async fn apply_capability_train_action<G: Send + 'static>(
        &self,
        issuers: &CapabilityIssuers,
        signed: &SignedCapabilityAction,
        verify_source: impl AsyncFnOnce(&ReviewEvidence) -> Result<()>,
        verify_records: impl FnOnce(&CapabilityTrainAction, Option<&PackageEvidence>) -> Result<()>,
        guard_issuer_epoch: impl FnOnce() -> Result<G>,
    ) -> Result<RegisteredCapability> {
        self.check_registry_writes()?;
        let (request, train) = issuers.authenticate(signed)?;
        self.check_capability_action(&request.action)?;
        let mut receipt = VerifiedReceipt {
            action: &request,
            payload_sha256: crate::digest(&signed.payload),
            signatures: [("train", train)].into(),
        };
        if let LifecycleAction::Review { evidence } = &request.action {
            receipt
                .signatures
                .insert("independent", issuers.review_source(signed, evidence)?);
            // Resolve external objects before holding the SQLite writer lock.
            verify_source(evidence).await?;
        }
        let mut tx = self.registry_write().await?;
        let row = version(&mut tx, &request.owner, &request.id, &request.version).await?;
        if row.audit_sequence != request.expected_audit_sequence
            || request.expires_at_ms <= now_ms()
        {
            return Err(EVIDENCE);
        }
        let replacing = if matches!(request.action, LifecycleAction::Rollback { .. }) {
            Some(
                current(&mut tx, &request.owner, &request.id)
                    .await?
                    .ok_or(TRANSITION)?
                    .package()?
                    .ok_or(EVIDENCE)?,
            )
        } else {
            None
        };
        verify_records(&request, replacing.as_ref())?;
        let updated = self
            .transition(
                &mut tx,
                &request.owner,
                &request.id,
                &request.version,
                &request.action,
                Some((issuers, signed, receipt)),
            )
            .await?;
        let guard = guard_issuer_epoch()?;
        let store = self.clone();
        // A dropped request must not release the issuer guard while the SQLite
        // worker can still commit. The commit task owns both until completion.
        tokio::spawn(async move {
            let _guard = guard;
            store.commit_registry_write(tx).await
        })
        .await
        .map_err(unavailable)??;
        Ok(updated)
    }

    async fn transition<'a>(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
        owner: &OwnerId,
        id: &CapabilityId,
        revision: &PackageVersion,
        action: &LifecycleAction,
        mut authority: Option<(
            &CapabilityIssuers,
            &'a SignedCapabilityAction,
            VerifiedReceipt<'a>,
        )>,
    ) -> Result<RegisteredCapability> {
        let row = version(tx, owner, id, revision).await?;
        let manifest = row.manifest()?;
        let manifest = manifest.v1();
        let lifecycle = row.lifecycle()?;
        let now = now_ms();
        let event_name = match action {
            LifecycleAction::Review { evidence }
                if matches!(
                    lifecycle,
                    CapabilityLifecycle::Proposed | CapabilityLifecycle::Reviewed
                ) =>
            {
                let previous = current(tx, owner, id).await?;
                let kind_change = kind_changes(tx, &owner.to_string(), manifest).await?;
                let tier = tier(
                    manifest,
                    row.proposing_conversation_id.as_deref(),
                    previous.as_ref(),
                    kind_change,
                )?;
                let scope = approved_permissions(manifest)?;
                // Core alone records the approval scope and its provenance.
                if evidence
                    .approved_permissions_sha256
                    .as_ref()
                    .is_some_and(|claimed| *claimed != scope)
                    || evidence.owner_approval_key_id.is_some()
                    || evidence.owner_approval_carried_from.is_some()
                    || evidence.release_statement.is_some()
                    || evidence.package_manifest_sha256.is_some()
                {
                    return Err(EVIDENCE);
                }
                let package_manifest_sha256 = package_manifest(&row, manifest, evidence)?;
                let (issuers, signed, receipt) =
                    authority.as_mut().ok_or(ResourceError::Unauthorized)?;
                let carried =
                    carried_approval(tx, previous.as_ref(), tier, evidence, &scope, issuers)
                        .await?;
                // A release statement co-signs only an upgrade that keeps its
                // approved scope. Other reviews need the online signatures.
                let release = issuers.release_statement(signed)?;
                if let Some((statement, _)) = &release {
                    let listed = statement
                        .capabilities
                        .iter()
                        .filter(|listed| listed.id == *id);
                    let listed: Vec<_> = listed.collect();
                    if carried.is_none()
                        || statement.source_commit != evidence.source_commit
                        || !matches!(listed[..], [entry] if entry.version == *revision
                            && entry.manifest_sha256.as_str() == row.manifest_sha256
                            && entry.package_manifest_sha256 == package_manifest_sha256
                            && entry.approved_permissions_sha256 == scope)
                    {
                        return Err(EVIDENCE);
                    }
                }
                // A carried owner approval still needs the coordinator review.
                let signing_tier = if carried.is_some() {
                    ReviewTier::T1
                } else {
                    tier
                };
                issuers.review(signed, evidence, signing_tier, receipt)?;
                let mut recorded = evidence.clone();
                if let Some((approval, origin)) = carried {
                    recorded.owner_approval = Some(approval);
                    recorded.owner_approval_carried_from = Some(origin);
                } else if recorded.owner_approval.is_some() {
                    let key = receipt.signatures.get("owner").ok_or(EVIDENCE)?.key_id();
                    recorded.owner_approval_key_id =
                        Some(key.to_owned().try_into().map_err(unavailable)?);
                }
                recorded.approved_permissions_sha256 = recorded.owner_approval.map(|_| scope);
                recorded.package_manifest = None;
                recorded.package_manifest_sha256 = Some(package_manifest_sha256);
                recorded.release_statement =
                    release.map(|(statement, statement_sha256)| ReleaseReview {
                        statement_sha256,
                        ops_head: statement.ops_head,
                        release_lock_sha256: statement.release_lock_sha256,
                        statement: signed
                            .release_statement
                            .as_ref()
                            .map(|release| release.statement.clone())
                            .unwrap_or_default(),
                    });
                review(tx, &row, &recorded, tier).await?;
                "reviewed"
            }
            LifecycleAction::Install { evidence }
                if lifecycle == CapabilityLifecycle::Reviewed
                    || (lifecycle == CapabilityLifecycle::Disabled
                        && !row.current_install
                        && row.rolled_back) =>
            {
                let previous = current(tx, owner, id).await?;
                install(tx, &row, manifest, evidence, previous.as_ref(), now).await?;
                if self.capability_runner_enabled() {
                    if let Some(previous) = previous {
                        runner::release(tx, previous.seq, now).await?;
                    }
                }
                "installed"
            }
            LifecycleAction::ReportHealth {
                package,
                probe,
                observed_at_ms,
            } if row.current_install && lifecycle != CapabilityLifecycle::Retired => {
                let outcome =
                    report_health(tx, &row, manifest, package, *probe, *observed_at_ms, now)
                        .await?;
                let disabled = outcome == "disabled_after_failed_health";
                if self.capability_runner_enabled() && lifecycle == CapabilityLifecycle::Active {
                    let owner_id = owner.to_string();
                    let live = self.live_runner(&row, manifest)?.is_some();
                    if *probe == ProbeResult::Healthy {
                        if live {
                            alerts::resolve(tx, &owner_id, manifest, "health_failed", now).await?;
                        }
                    } else {
                        let observation = format!("{}:{}", row.seq, observed_at_ms);
                        alerts::observe(
                            tx,
                            &owner_id,
                            row.seq,
                            manifest,
                            alerts::Incident {
                                name: "health_failed",
                                id: &observation,
                                summary: if disabled {
                                    "Disabled after repeated health failures"
                                } else {
                                    "Health probe is not passing"
                                },
                                detail: "The latest health observation failed.",
                                urgent: disabled,
                            },
                            live,
                            now,
                        )
                        .await?;
                    }
                }
                if disabled {
                    runner::release(tx, row.seq, now).await?;
                }
                outcome
            }
            LifecycleAction::Activate
                if row.current_install
                    && matches!(
                        lifecycle,
                        CapabilityLifecycle::Installed | CapabilityLifecycle::Disabled
                    ) =>
            {
                if !healthy(row.status(manifest, now)?.health) {
                    return Err(ResourceError::Conflict("capability_health_gate"));
                }
                set_lifecycle(tx, row.seq, "active").await?;
                runner::release(tx, row.seq, now).await?;
                runner::register(tx, &row, &owner.to_string(), manifest, now, true).await?;
                "activated"
            }
            LifecycleAction::Disable
                if row.current_install
                    && matches!(
                        lifecycle,
                        CapabilityLifecycle::Installed | CapabilityLifecycle::Active
                    ) =>
            {
                set_lifecycle(tx, row.seq, "disabled").await?;
                runner::release(tx, row.seq, now).await?;
                "disabled"
            }
            LifecycleAction::NominateRetirement
                if row.current_install && lifecycle != CapabilityLifecycle::Retired =>
            {
                sqlx::query("UPDATE capability_versions SET retirement_reason='owner_nominated' WHERE seq=?")
                    .bind(row.seq)
                    .execute(&mut **tx).await.map_err(unavailable)?;
                "retirement_nominated"
            }
            LifecycleAction::Retire { evidence }
                if row.current_install && lifecycle == CapabilityLifecycle::Disabled =>
            {
                let (issuers, signed, receipt) =
                    authority.as_mut().ok_or(ResourceError::Unauthorized)?;
                if row.required_tier == ReviewTier::T2 as i64 || evidence.owner_approval.is_some() {
                    let signature = issuers.owner_approval(signed, evidence.owner_approval)?;
                    receipt.signatures.insert("owner", signature);
                }
                retire(tx, &row, manifest, evidence, now).await?;
                "retired"
            }
            LifecycleAction::Rollback { evidence }
                if !row.current_install && lifecycle == CapabilityLifecycle::Disabled =>
            {
                let current = current(tx, owner, id).await?.ok_or(TRANSITION)?;
                rollback(tx, &row, manifest, &current, evidence, now).await?;
                runner::release(tx, current.seq, now).await?;
                runner::release(tx, row.seq, now).await?;
                runner::register(tx, &row, &owner.to_string(), manifest, now, true).await?;
                "rollback_activated"
            }
            _ => return Err(TRANSITION),
        };
        if let Some((_, _, receipt)) = authority {
            sqlx::query(
                "INSERT INTO capability_audit(capability_seq,event,outcome,at_ms,train_receipt)
                         VALUES(?,?,'accepted',?,?)",
            )
            .bind(row.seq)
            .bind(event_name)
            .bind(now)
            .bind(json(&receipt)?)
            .execute(&mut **tx)
            .await
            .map_err(unavailable)?;
        } else {
            event(tx, row.seq, None, event_name).await?;
        }
        let updated = version(tx, owner, id, revision).await?;
        if self.capability_runner_enabled()
            && matches!(
                event_name,
                "installed"
                    | "activated"
                    | "disabled"
                    | "retired"
                    | "rollback_activated"
                    | "disabled_after_failed_health"
            )
        {
            runner::publish_state_changed(
                tx,
                owner,
                manifest,
                updated.audit_sequence,
                event_name,
                now,
            )
            .await?;
        }
        updated.registered(now)
    }
}

/// Whether any other version of this capability ID, in any lifecycle state, declares a
/// different kind. Every version of an ID shares its state directory, and a retired
/// version's state stays on disk, so a kind change could hand one kind's state (for
/// example a confined watcher's copy of host evidence) to a chat-invoked tool.
async fn kind_changes(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &str,
    manifest: &ManifestV1,
) -> Result<bool> {
    let others: Vec<String> = sqlx::query_scalar(
        "SELECT manifest FROM capability_versions WHERE owner_id=? AND capability_id=? AND version<>?",
    )
    .bind(owner)
    .bind(manifest.id.as_str())
    .bind(manifest.version.as_str())
    .fetch_all(&mut **tx)
    .await
    .map_err(unavailable)?;
    for raw in others {
        let other: CapabilityManifest = serde_json::from_str(&raw).map_err(unavailable)?;
        if std::mem::discriminant(&other.v1().kind) != std::mem::discriminant(&manifest.kind) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn tier(
    manifest: &ManifestV1,
    proposing_chat: Option<&str>,
    previous: Option<&VersionRow>,
    kind_change: bool,
) -> Result<ReviewTier> {
    let previous = previous.map(VersionRow::manifest).transpose()?;
    let new_secret = manifest.secrets.iter().any(|name| {
        previous
            .as_ref()
            .is_none_or(|installed| !installed.v1().secrets.contains(name))
    });
    // A watcher that holds only reads and owner or operator effects gets exact pinned
    // files (the runner refuses directory areas for watchers), and whatever it reads
    // leaves only toward the owner, the operator or its own state.
    let confined_watcher = matches!(manifest.kind, CapabilityKind::Watcher { .. })
        && manifest
            .permissions
            .iter()
            .all(|permission| dispatch::watcher_permission(permission.as_str()));
    let declared_tier = manifest
        .permissions
        .iter()
        .map(|permission| match permission.as_str() {
            p if p.starts_with("core:read:all-") || p == "core:read:operator-posts" => {
                ReviewTier::T1
            }
            dispatch::OPERATOR_ALERT_PERMISSION => ReviewTier::T1,
            p if p.starts_with("core:read:") => ReviewTier::T0,
            p if p.starts_with("net:egress:") || p.starts_with("credential:read:") => {
                ReviewTier::T1
            }
            // Host-named read-only evidence, only for a confined watcher. A host tool or
            // skill could mount a directory area or pair the read with egress: T2.
            p if p.starts_with("fs:read:") && confined_watcher => ReviewTier::T1,
            // A notice to the owner through the Root ingress, which picks the recipient.
            p if p == dispatch::OWNER_NOTICE_PERMISSION => ReviewTier::T1,
            // Unknown privileges cannot be assumed harmless.
            _ => ReviewTier::T2,
        })
        .max()
        .unwrap_or(ReviewTier::T0);
    // A kind change between versions of one ID always needs the owner.
    if new_secret || kind_change || declared_tier == ReviewTier::T2 {
        return Ok(ReviewTier::T2);
    }
    let proposing_scope = proposing_chat.map(|chat| format!("chat:{chat}"));
    let proposer_only = manifest.grants.chats.len() == 1
        && proposing_scope.as_deref() == Some(manifest.grants.chats[0].as_str());
    let reviewed_thread = proposing_chat.map(|chat| format!("thread:{chat}"));
    let watcher_for_proposer = matches!(manifest.kind, CapabilityKind::Watcher { .. })
        && proposer_only
        && reviewed_thread.as_deref() == Some(manifest.owner.thread.as_str());
    let local_skill = matches!(manifest.kind, CapabilityKind::Skill { .. })
        && (manifest.grants.chats.is_empty() || proposer_only);
    let owner_alerts = !matches!(
        manifest.alert_route.default,
        orkestr_v2_contracts::operator_alerts::Severity::Info
    );
    if (local_skill || watcher_for_proposer) && !owner_alerts {
        Ok(declared_tier)
    } else {
        Ok(ReviewTier::T1)
    }
}

/// Core's canonical digest of what an owner approval covers.
///
/// Compact JSON with sorted keys and sorted unique values: `{"grants":[chat
/// scopes],"kind":kind,"operations":{name:[permissions]},"owner":thread,
/// "permissions":[...],"secrets":[...],"state":null|{"backup":bool},
/// "subscribes":[hook events]}`.
pub(super) fn approved_permissions(manifest: &ManifestV1) -> Result<EvidenceDigest> {
    use std::collections::{BTreeMap, BTreeSet};

    #[derive(serde::Serialize)]
    struct State {
        backup: bool,
    }

    #[derive(serde::Serialize)]
    struct Scope<'a> {
        grants: BTreeSet<&'a str>,
        kind: &'static str,
        operations: BTreeMap<&'a str, BTreeSet<&'a str>>,
        owner: &'a str,
        permissions: BTreeSet<&'a str>,
        secrets: BTreeSet<&'a str>,
        state: Option<State>,
        subscribes: BTreeSet<&'a str>,
    }

    let mut operations = BTreeMap::new();
    let mut subscribes = BTreeSet::new();
    let kind = match &manifest.kind {
        CapabilityKind::Skill { .. } => "skill",
        CapabilityKind::Watcher { .. } => "watcher",
        CapabilityKind::Hook {
            subscribes: events, ..
        } => {
            subscribes.extend(events.iter().map(|event| event.as_str()));
            "hook"
        }
        CapabilityKind::HostTool {
            operations: tools, ..
        } => {
            for operation in tools {
                let permissions = operation.permissions.iter().map(|p| p.as_str()).collect();
                operations.insert(operation.name.as_str(), permissions);
            }
            "host_tool"
        }
    };
    let scope = Scope {
        grants: manifest
            .grants
            .chats
            .iter()
            .map(|chat| chat.as_str())
            .collect(),
        kind,
        operations,
        owner: manifest.owner.thread.as_str(),
        permissions: manifest.permissions.iter().map(|p| p.as_str()).collect(),
        secrets: manifest
            .secrets
            .iter()
            .map(|secret| secret.as_str())
            .collect(),
        state: manifest.state.as_ref().map(|state| State {
            backup: state.backup,
        }),
        subscribes,
    };
    crate::digest(&json(&scope)?)
        .try_into()
        .map_err(unavailable)
}

/// The digest of the packaged manifest that install evidence must name.
///
/// When the train proposes the packaged `orkestr.json` with the approved grant
/// scope added, Core applies that scope to the packaged file itself and
/// requires the result to be exactly the proposed manifest.
fn package_manifest(
    row: &VersionRow,
    manifest: &ManifestV1,
    evidence: &ReviewEvidence,
) -> Result<EvidenceDigest> {
    let Some(packaged) = &evidence.package_manifest else {
        return row.manifest_sha256.clone().try_into().map_err(unavailable);
    };
    if packaged.len() > REGISTRY_BODY_MAX {
        return Err(EVIDENCE);
    }
    // Refuse a repeated key up front, as the broker does, instead of keeping its last value.
    let orkestr_v2_contracts::capability::UniqueJson(mut overlaid) =
        serde_json::from_str(packaged).map_err(|_| EVIDENCE)?;
    serde_json::from_value::<CapabilityManifest>(overlaid.clone()).map_err(|_| EVIDENCE)?;
    overlaid["grants"] = serde_json::to_value(&manifest.grants).map_err(unavailable)?;
    let overlaid: CapabilityManifest = serde_json::from_value(overlaid).map_err(|_| EVIDENCE)?;
    if crate::digest(&json(&overlaid)?) != row.manifest_sha256 {
        return Err(EVIDENCE);
    }
    crate::digest(packaged).try_into().map_err(unavailable)
}

/// The running predecessor's owner approval and its origin, when it covers
/// exactly this scope and the current owner key signed the original review.
async fn carried_approval(
    tx: &mut Transaction<'_, Sqlite>,
    previous: Option<&VersionRow>,
    tier: ReviewTier,
    evidence: &ReviewEvidence,
    scope: &EvidenceDigest,
    issuers: &CapabilityIssuers,
) -> Result<Option<(uuid::Uuid, CarriedApproval)>> {
    let Some(previous) = previous else {
        return Ok(None);
    };
    // An owner disable or retirement nomination stops the carry.
    if tier != ReviewTier::T2
        || evidence.owner_approval.is_some()
        || !matches!(
            previous.lifecycle()?,
            CapabilityLifecycle::Installed | CapabilityLifecycle::Active
        )
        || previous.retirement_reason.is_some()
    {
        return Ok(None);
    }
    let Some(review) = previous.review.as_deref() else {
        return Ok(None);
    };
    let review: ReviewEvidence = parse_json(review)?;
    let Some(approval) = review
        .owner_approval
        .filter(|_| review.approved_permissions_sha256.as_ref() == Some(scope))
    else {
        return Ok(None);
    };
    let origin = match (
        review.owner_approval_carried_from,
        review.owner_approval_key_id,
    ) {
        (Some(origin), _) => origin,
        (None, Some(owner_key_id)) => {
            let audit_sequence: Option<i64> = sqlx::query_scalar(
                "SELECT max(seq) FROM capability_audit
                 WHERE capability_seq=? AND event='reviewed' AND outcome='accepted'",
            )
            .bind(previous.seq)
            .fetch_one(&mut **tx)
            .await
            .map_err(unavailable)?;
            CarriedApproval {
                audit_sequence: audit_sequence.ok_or(EVIDENCE)?,
                owner_key_id,
            }
        }
        (None, None) => return Ok(None),
    };
    if !issuers.current_owner_key(origin.owner_key_id.as_str()) {
        return Ok(None);
    }
    Ok(Some((approval, origin)))
}

fn matches_review(evidence: &ReviewEvidence, row: &VersionRow, tier: ReviewTier) -> bool {
    evidence.manifest_sha256.as_str() == row.manifest_sha256
        && (tier == ReviewTier::T0 || evidence.coordinator_review.is_some())
        && (tier != ReviewTier::T2 || evidence.owner_approval.is_some())
}

async fn review(
    tx: &mut Transaction<'_, Sqlite>,
    row: &VersionRow,
    evidence: &ReviewEvidence,
    tier: ReviewTier,
) -> Result<()> {
    if !matches_review(evidence, row, tier) {
        return Err(EVIDENCE);
    }
    sqlx::query("UPDATE capability_versions SET review=?, required_tier=?, lifecycle='reviewed' WHERE seq=?")
        .bind(json(evidence)?)
        .bind(tier as i64)
        .bind(row.seq)
        .execute(&mut **tx).await.map_err(unavailable)?;
    Ok(())
}

async fn install(
    tx: &mut Transaction<'_, Sqlite>,
    row: &VersionRow,
    manifest: &ManifestV1,
    evidence: &PackageEvidence,
    previous: Option<&VersionRow>,
    now: i64,
) -> Result<()> {
    let review: ReviewEvidence = parse_json(row.review.as_deref().ok_or(EVIDENCE)?)?;
    let owner: String = sqlx::query_scalar("SELECT owner_id FROM capability_versions WHERE seq=?")
        .bind(row.seq)
        .fetch_one(&mut **tx)
        .await
        .map_err(unavailable)?;
    let kind_change = kind_changes(tx, &owner, manifest).await?;
    let tier = tier(
        manifest,
        row.proposing_conversation_id.as_deref(),
        previous,
        kind_change,
    )?;
    if row.required_tier < tier as i64
        || !matches_review(&review, row, tier)
        || evidence.version != manifest.version
        || evidence.source_commit != review.source_commit
        || evidence.manifest_sha256
            != *review
                .package_manifest_sha256
                .as_ref()
                .unwrap_or(&review.manifest_sha256)
        || review
            .release_statement
            .as_ref()
            .is_some_and(|release| release.release_lock_sha256 != evidence.release_lock_sha256)
    {
        return Err(EVIDENCE);
    }
    if let Some(installed) = row.package()? {
        if !same_package(&installed, evidence) {
            return Err(EVIDENCE);
        }
    }
    let previous_install_seq = previous.map(|row| row.seq);
    if let Some(previous) = previous {
        let old_manifest = previous.manifest()?;
        let old =
            semver::Version::parse(old_manifest.v1().version.as_str()).map_err(unavailable)?;
        let new = semver::Version::parse(manifest.version.as_str()).map_err(unavailable)?;
        if !new.cmp_precedence(&old).is_gt() {
            return Err(ResourceError::Conflict("capability_version_downgrade"));
        }
        let old_lifecycle = previous.lifecycle()?;
        // A release installs its package over the running predecessor, which
        // stays disabled so a later rollback can restore it.
        let running = matches!(
            old_lifecycle,
            CapabilityLifecycle::Installed | CapabilityLifecycle::Active
        );
        if !running
            && !matches!(
                old_lifecycle,
                CapabilityLifecycle::Disabled | CapabilityLifecycle::Retired
            )
        {
            return Err(TRANSITION);
        }
        if old_lifecycle != CapabilityLifecycle::Retired
            && old_manifest.v1().state.as_ref().map(|s| &s.path)
                != manifest.state.as_ref().map(|s| &s.path)
        {
            return Err(ResourceError::Conflict("capability_state_custody"));
        }
        drained(tx, previous.seq).await?;
        sqlx::query(if running {
            "UPDATE capability_versions SET current_install=0, lifecycle='disabled' WHERE seq=?"
        } else {
            "UPDATE capability_versions SET current_install=0 WHERE seq=?"
        })
        .bind(previous.seq)
        .execute(&mut **tx)
        .await
        .map_err(unavailable)?;
        event(tx, previous.seq, None, "superseded").await?;
    }
    sqlx::query("UPDATE capability_versions SET package=?, current_install=1, installed_at_ms=?, previous_install_seq=?, lifecycle='installed', rolled_back=0, health_observed_at_ms=NULL,
        health_valid_until_ms=NULL, health_ok=NULL, health_failures=0, retirement_reason=NULL,
        last_run_at_ms=NULL WHERE seq=?")
        .bind(json(evidence)?)
        .bind(now)
        .bind(previous_install_seq)
        .bind(row.seq)
        .execute(&mut **tx).await.map_err(unavailable)?;
    Ok(())
}

fn same_package(stored: &PackageEvidence, claimed: &PackageEvidence) -> bool {
    stored.version == claimed.version
        && stored.manifest_sha256 == claimed.manifest_sha256
        && stored.source_commit == claimed.source_commit
        && stored.package_sha256 == claimed.package_sha256
}

async fn rollback(
    tx: &mut Transaction<'_, Sqlite>,
    prior: &VersionRow,
    manifest: &ManifestV1,
    replaced: &VersionRow,
    evidence: &PackageRollbackEvidence,
    now: i64,
) -> Result<()> {
    let stored = prior.package()?.ok_or(EVIDENCE)?;
    if replaced.previous_install_seq != Some(prior.seq)
        || replaced.lifecycle()? != CapabilityLifecycle::Disabled
        || evidence.restored_package.release_lock_sha256 == evidence.replacing_lock_sha256
        || !same_package(&stored, &evidence.restored_package)
        || manifest.state.is_some() != evidence.restored_state.is_some()
    {
        return Err(EVIDENCE);
    }
    let health_valid_until = match (health_probe(manifest), evidence.healthy_at_ms) {
        (None, None) => None,
        (Some(probe), Some(at))
            if at <= now
                && at >= replaced.installed_at_ms.ok_or(EVIDENCE)?
                && now - at < millis(probe.stale_after.as_str()) =>
        {
            Some(at + millis(probe.stale_after.as_str()))
        }
        _ => return Err(ResourceError::Conflict("capability_health_gate")),
    };
    drained(tx, replaced.seq).await?;
    drained(tx, prior.seq).await?;
    // The rollback's reviewed grant policy is default deny. Explicit grants
    // are issued again against the restored version and its reviewed scope.
    sqlx::query(
        "UPDATE capability_chat_grants SET enabled=0 WHERE capability_seq IN (?,?) AND enabled=1",
    )
    .bind(prior.seq)
    .bind(replaced.seq)
    .execute(&mut **tx)
    .await
    .map_err(unavailable)?;
    sqlx::query("UPDATE capability_versions SET current_install=0, rolled_back=1 WHERE seq=?")
        .bind(replaced.seq)
        .execute(&mut **tx)
        .await
        .map_err(unavailable)?;
    sqlx::query(
        "UPDATE capability_versions SET package=?, current_install=1, lifecycle='active', rolled_back=0,
          installed_at_ms=?, health_observed_at_ms=?, health_valid_until_ms=?, health_ok=?, health_failures=0,
          retirement_reason=NULL WHERE seq=?",
    )
    .bind(json(&evidence.restored_package)?)
    .bind(evidence.healthy_at_ms.unwrap_or(now))
    .bind(evidence.healthy_at_ms)
    .bind(health_valid_until)
    .bind(evidence.healthy_at_ms.map(|_| true))
    .bind(prior.seq)
    .execute(&mut **tx).await.map_err(unavailable)?;
    event(tx, replaced.seq, None, "rollback_replaced").await?;
    Ok(())
}

fn health_probe(manifest: &ManifestV1) -> Option<&HealthProbe> {
    match &manifest.kind {
        CapabilityKind::Skill { .. } => None,
        CapabilityKind::Watcher { health, .. }
        | CapabilityKind::Hook { health, .. }
        | CapabilityKind::HostTool { health, .. } => Some(health),
    }
}

pub(super) fn healthy(health: CapabilityHealth) -> bool {
    matches!(
        health,
        CapabilityHealth::Healthy | CapabilityHealth::NotRequired
    )
}

async fn report_health(
    tx: &mut Transaction<'_, Sqlite>,
    row: &VersionRow,
    manifest: &ManifestV1,
    package: &PackageEvidence,
    probe: ProbeResult,
    observed: i64,
    now: i64,
) -> Result<&'static str> {
    let health = health_probe(manifest).ok_or(TRANSITION)?;
    if row.package()?.as_ref() != Some(package) {
        return Err(EVIDENCE);
    }
    if observed > now
        || observed < row.installed_at_ms.ok_or(TRANSITION)?
        || now - observed >= millis(health.stale_after.as_str())
        || row
            .health_observed_at_ms
            .is_some_and(|last| observed <= last)
    {
        return Err(ResourceError::Conflict("capability_health_observation"));
    }
    let ok = probe == ProbeResult::Healthy;
    let failures = if ok {
        0
    } else {
        (row.health_failures + 1).min(REPEATED_FAILURES)
    };
    let persistent = failures >= REPEATED_FAILURES;
    let disable = persistent && row.lifecycle()? == CapabilityLifecycle::Active;
    sqlx::query(
        "UPDATE capability_versions SET health_observed_at_ms=?, health_valid_until_ms=?, health_ok=?, health_failures=?,
           lifecycle=CASE WHEN ? THEN 'disabled' ELSE lifecycle END,
           retirement_reason=CASE WHEN retirement_reason='owner_nominated' THEN retirement_reason
             WHEN ? THEN 'persistent_failure' WHEN ? THEN NULL ELSE retirement_reason END
         WHERE seq=?",
    )
    .bind(observed)
    .bind(observed + millis(health.stale_after.as_str()))
    .bind(ok)
    .bind(failures)
    .bind(disable)
    .bind(persistent)
    .bind(ok)
    .bind(row.seq)
    .execute(&mut **tx)
    .await
    .map_err(unavailable)?;
    Ok(match (ok, disable) {
        (true, _) => "health_passed",
        (false, true) => "disabled_after_failed_health",
        (false, false) => "health_failed",
    })
}

async fn set_lifecycle(
    tx: &mut Transaction<'_, Sqlite>,
    seq: i64,
    state: &'static str,
) -> Result<()> {
    sqlx::query("UPDATE capability_versions SET lifecycle=? WHERE seq=?")
        .bind(state)
        .bind(seq)
        .execute(&mut **tx)
        .await
        .map_err(unavailable)?;
    Ok(())
}

async fn drained(tx: &mut Transaction<'_, Sqlite>, seq: i64) -> Result<()> {
    let running: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM capability_audit WHERE capability_seq=? AND outcome='running')")
        .bind(seq).fetch_one(&mut **tx).await.map_err(unavailable)?;
    if running {
        return Err(ResourceError::Conflict("capability_invocations_pending"));
    }
    Ok(())
}

async fn retire(
    tx: &mut Transaction<'_, Sqlite>,
    row: &VersionRow,
    manifest: &ManifestV1,
    evidence: &RetirementEvidence,
    now: i64,
) -> Result<()> {
    let version = row.registered(now)?;
    if version.retirement_candidate.is_none() {
        return Err(TRANSITION);
    }
    if version.package.as_ref() != Some(&evidence.package)
        || (version.required_tier == ReviewTier::T2 && evidence.owner_approval.is_none())
        || manifest.state.is_some() != evidence.archive.is_some()
    {
        return Err(EVIDENCE);
    }
    drained(tx, row.seq).await?;
    sqlx::query("UPDATE capability_chat_grants SET enabled=0 WHERE capability_seq=?")
        .bind(row.seq)
        .execute(&mut **tx)
        .await
        .map_err(unavailable)?;
    sqlx::query("UPDATE capability_versions SET lifecycle='retired', finalizer=? WHERE seq=?")
        .bind(json(evidence)?)
        .bind(row.seq)
        .execute(&mut **tx)
        .await
        .map_err(unavailable)?;
    Ok(())
}
