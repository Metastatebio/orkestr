//! Versioned Core registry API. Evidence fields identify records held by
//! the review and release systems. They carry neither credentials nor paths.
use super::{CapabilityId, CapabilityManifest, OperationName, PackageVersion, ThreadRef};
use crate::{ConversationId, OwnerId};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const REGISTRY_PATH: &str = "/api/v2/capabilities";
pub const CHAT_REGISTRY_PATH: &str = "/api/v2/conversations/{id}/capabilities";
pub const REGISTRY_PAGE_SIZE: usize = 100;
pub const REGISTRY_BODY_MAX: usize = 64 * 1024;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct EvidenceDigest(String);

impl EvidenceDigest {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for EvidenceDigest {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.len() != 64
            || !value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err("invalid SHA-256 digest");
        }
        Ok(Self(value))
    }
}

impl From<EvidenceDigest> for String {
    fn from(value: EvidenceDigest) -> Self {
        value.0
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SourceCommit(String);

impl SourceCommit {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for SourceCommit {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.len() != 40
            || !value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err("invalid product source commit");
        }
        Ok(Self(value))
    }
}

impl From<SourceCommit> for String {
    fn from(value: SourceCommit) -> Self {
        value.0
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewTier {
    T0,
    T1,
    T2,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CapabilityProposal {
    pub proposing_chat: Option<ConversationId>,
    pub manifest: CapabilityManifest,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewEvidence {
    /// SHA-256 of Core's normalized JSON representation of the manifest.
    pub manifest_sha256: EvidenceDigest,
    pub source_commit: SourceCommit,
    pub repository: String,
    pub merged_pull_request: u64,
    pub successful_ci_run: u64,
    pub independent_review: u64,
    pub coordinator_review: Option<u64>,
    pub owner_approval: Option<Uuid>,
    /// Core's canonical digest of the scope that `owner_approval` covers:
    /// permissions, operation permissions, secrets, grant scopes, owner thread,
    /// kind, hook subscriptions and state presence. Core records it with the
    /// review; a later version with the same digest can keep the approval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_permissions_sha256: Option<EvidenceDigest>,
    /// Key ID of the owner signature Core verified for a fresh `owner_approval`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_approval_key_id: Option<EvidenceDigest>,
    /// The owner-signed review a carried `owner_approval` comes from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_approval_carried_from: Option<CarriedApproval>,
    /// The release statement that co-signed a carried upgrade review. Install
    /// then requires the statement's release lock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_statement: Option<ReleaseReview>,
    /// The packaged `orkestr.json` exactly as shipped, when the proposed
    /// manifest adds the approved grant scope to it. Core checks that the grant
    /// scope is the only difference and keeps only its digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_manifest: Option<String>,
    /// SHA-256 of the packaged `orkestr.json`, which install evidence must
    /// name. Core records it; without `package_manifest` it is `manifest_sha256`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_manifest_sha256: Option<EvidenceDigest>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CarriedApproval {
    /// Audit sequence of the review whose owner signature Core verified.
    pub audit_sequence: i64,
    /// Key ID of that owner signature. A rotated or revoked key ends the carry.
    pub owner_key_id: EvidenceDigest,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PackageEvidence {
    pub version: PackageVersion,
    pub manifest_sha256: EvidenceDigest,
    pub source_commit: SourceCommit,
    pub package_sha256: EvidenceDigest,
    pub release_lock_sha256: EvidenceDigest,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StateArchiveEvidence {
    pub archive_sha256: EvidenceDigest,
    pub verified_restore_sha256: EvidenceDigest,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RetirementEvidence {
    pub package: PackageEvidence,
    pub registration_release_sha256: EvidenceDigest,
    pub owner_approval: Option<Uuid>,
    pub archive: Option<StateArchiveEvidence>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum LifecycleAction {
    Review {
        evidence: ReviewEvidence,
    },
    Install {
        evidence: PackageEvidence,
    },
    ReportHealth {
        package: PackageEvidence,
        probe: ProbeResult,
        /// Time the probe actually ran, in UTC milliseconds.
        observed_at_ms: i64,
    },
    Activate,
    Disable,
    NominateRetirement,
    Rollback {
        evidence: PackageRollbackEvidence,
    },
    Retire {
        evidence: RetirementEvidence,
    },
}

/// The exact bytes of `payload` are signed by each required issuer. The
/// payload parses as CapabilityTrainAction and includes the target and expiry.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SignedCapabilityAction {
    pub payload: String,
    pub train_signature: String,
    pub independent_signature: Option<String>,
    pub coordinator_signature: Option<String>,
    pub owner_signature: Option<String>,
    /// Replaces the per-review independent and coordinator signatures for an
    /// upgrade review that keeps its predecessor's approved scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_statement: Option<SignedReleaseStatement>,
}

/// A release statement and its independent and coordinator signatures. Each
/// issuer signs the UTF-8 bytes of `orkestr-capability-release-v1/<role>\n<statement>`.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SignedReleaseStatement {
    /// JSON of a [`ReleaseStatement`], exactly as signed.
    pub statement: String,
    pub independent_signature: String,
    pub coordinator_signature: String,
}

/// The independent reviewer's and coordinator's sign-off for one release's
/// capability upgrades.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseStatement {
    pub audience: String,
    pub issuer_policy_revision: u64,
    /// Product release source commit.
    pub source_commit: SourceCommit,
    /// Host operations commit of the release.
    pub ops_head: SourceCommit,
    pub release_lock_sha256: EvidenceDigest,
    pub signed_at_ms: i64,
    pub expires_at_ms: i64,
    pub capabilities: Vec<ReleaseCapability>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseCapability {
    pub id: CapabilityId,
    pub version: PackageVersion,
    /// Core's SHA-256 of the full proposed manifest, with the grant overlay applied.
    pub manifest_sha256: EvidenceDigest,
    /// SHA-256 of the packaged `orkestr.json` file, before the overlay.
    pub package_manifest_sha256: EvidenceDigest,
    pub approved_permissions_sha256: EvidenceDigest,
}

/// The release statement Core accepted for a review.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseReview {
    pub statement_sha256: EvidenceDigest,
    pub ops_head: SourceCommit,
    pub release_lock_sha256: EvidenceDigest,
    /// The statement exactly as signed, so its co-signatures in the audit
    /// receipt can be verified again.
    pub statement: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CapabilityTrainAction {
    pub audience: String,
    pub issuer_policy_revision: u64,
    pub owner: OwnerId,
    pub id: CapabilityId,
    pub version: PackageVersion,
    pub expected_audit_sequence: i64,
    pub expires_at_ms: i64,
    pub action: LifecycleAction,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PackageRollbackEvidence {
    pub replacing_lock_sha256: EvidenceDigest,
    pub restored_package: PackageEvidence,
    pub restored_state: Option<StateArchiveEvidence>,
    pub healthy_at_ms: Option<i64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeResult {
    Healthy,
    Failed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityLifecycle {
    Proposed,
    Reviewed,
    Installed,
    Active,
    Disabled,
    Retired,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityHealth {
    NotRequired,
    Unknown,
    Healthy,
    Failed,
    Stale,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityKindName {
    Skill,
    Watcher,
    Hook,
    HostTool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetirementReason {
    OwnerNominated,
    PersistentFailure,
    Inactive,
}

/// Status visible to a chat with an effective grant for this exact version.
/// Deliberately excludes other chats, secrets, manifest paths and evidence.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CapabilityStatus {
    pub id: CapabilityId,
    pub version: PackageVersion,
    pub owner: ThreadRef,
    pub kind: CapabilityKindName,
    pub lifecycle: CapabilityLifecycle,
    pub health: CapabilityHealth,
    pub last_run_at_ms: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RegisteredCapability {
    pub status: CapabilityStatus,
    /// Revision required by a signed train action for this version.
    pub audit_sequence: i64,
    pub manifest_sha256: EvidenceDigest,
    pub required_tier: ReviewTier,
    /// Latest recorded install for this ID, including its retirement tombstone.
    pub current_install: bool,
    pub review: Option<ReviewEvidence>,
    pub package: Option<PackageEvidence>,
    pub retirement_candidate: Option<RetirementReason>,
    pub finalizer: Option<RetirementEvidence>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RegistryEntry {
    pub cursor: i64,
    pub capability: RegisteredCapability,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RegistryPage {
    pub entries: Vec<RegistryEntry>,
    pub next_after: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChatCapabilityPage {
    pub capabilities: Vec<CapabilityStatus>,
    pub next_after: Option<i64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CapabilityGrantChange {
    pub enabled: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CapabilityGrantStatus {
    pub conversation: ConversationId,
    pub enabled: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InvocationOutcome {
    Succeeded,
    Failed,
    TimedOut,
    Cancelled,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CapabilityAuditRecord {
    pub sequence: i64,
    pub at_ms: i64,
    pub conversation: Option<ConversationId>,
    pub event: String,
    pub operation: Option<OperationName>,
    pub argument_sha256: Option<EvidenceDigest>,
    pub result: String,
    pub duration_ms: Option<i64>,
    pub invocation: Option<Uuid>,
}
