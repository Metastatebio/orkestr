use super::*;
use ring::signature::{UnparsedPublicKey, ED25519};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

const MAX_VALIDITY_MS: i64 = 5 * 60 * 1000;
const ACTION_DOMAIN: &str = "orkestr-capability-action-v1";
const RELEASE_DOMAIN: &str = "orkestr-capability-release-v1";
/// A release statement is valid for at most one day after signing.
const MAX_RELEASE_VALIDITY_MS: i64 = 24 * 60 * 60 * 1000;
/// Accepted clock difference between the signer and Core.
const RELEASE_CLOCK_SKEW_MS: i64 = 60 * 1000;

#[derive(Clone, Eq, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapabilityIssuers {
    revision: u64,
    audience: String,
    repository: String,
    train: String,
    independent: String,
    coordinator: String,
    owner: String,
    revoked_key_ids: Vec<EvidenceDigest>,
}

#[derive(Serialize)]
pub(super) struct VerifiedReceipt<'a> {
    pub(super) action: &'a CapabilityTrainAction,
    pub(super) payload_sha256: String,
    pub(super) signatures: BTreeMap<&'static str, VerifiedSignature<'a>>,
}

#[derive(Serialize)]
pub(super) struct VerifiedSignature<'a> {
    key_id: String,
    signature: &'a str,
}

pub(super) fn hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != 2 * N || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let mut bytes = [0; N];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[2 * index..2 * index + 2], 16).ok()?;
    }
    Some(bytes)
}

impl VerifiedSignature<'_> {
    pub(super) fn key_id(&self) -> &str {
        &self.key_id
    }
}

impl CapabilityIssuers {
    /// Whether this key ID is the current owner key and not revoked.
    pub(super) fn current_owner_key(&self, key_id: &str) -> bool {
        crate::digest(&self.owner.to_ascii_lowercase()) == key_id
            && !self.revoked_key_ids.iter().any(|id| id.as_str() == key_id)
    }

    pub fn from_config(text: &str) -> std::result::Result<Self, &'static str> {
        let config: Self = serde_json::from_str(text).map_err(|_| "invalid capability issuers")?;
        let keys = [
            &config.train,
            &config.independent,
            &config.coordinator,
            &config.owner,
        ];
        let keys: Option<BTreeSet<_>> = keys.iter().map(|key| hex::<32>(key)).collect();
        if config.revision == 0
            || config.audience.is_empty()
            || config.repository.is_empty()
            || keys.is_none_or(|keys| keys.len() != 4 || keys.contains(&[0; 32]))
        {
            return Err("invalid capability issuers");
        }
        Ok(config)
    }

    fn verify<'a>(
        &self,
        key: &str,
        role: &'static str,
        payload: &str,
        signature: &'a str,
    ) -> Result<VerifiedSignature<'a>> {
        self.verify_in(ACTION_DOMAIN, key, role, payload, signature)
    }

    fn verify_in<'a>(
        &self,
        domain: &str,
        key: &str,
        role: &'static str,
        payload: &str,
        signature: &'a str,
    ) -> Result<VerifiedSignature<'a>> {
        let key_id = crate::digest(&key.to_ascii_lowercase());
        if self.revoked_key_ids.iter().any(|id| id.as_str() == key_id) {
            return Err(EVIDENCE);
        }
        let key = hex::<32>(key).ok_or(EVIDENCE)?;
        let bytes = hex::<64>(signature).ok_or(EVIDENCE)?;
        let message = format!("{domain}/{role}\n{payload}");
        UnparsedPublicKey::new(&ED25519, key)
            .verify(message.as_bytes(), &bytes)
            .map_err(|_| EVIDENCE)?;
        Ok(VerifiedSignature { key_id, signature })
    }

    pub(super) fn authenticate<'a>(
        &self,
        signed: &'a SignedCapabilityAction,
    ) -> Result<(CapabilityTrainAction, VerifiedSignature<'a>)> {
        let train = self
            .verify(
                &self.train,
                "train",
                &signed.payload,
                &signed.train_signature,
            )
            .map_err(|_| ResourceError::Unauthorized)?;
        let request: CapabilityTrainAction =
            parse_json(&signed.payload).map_err(|_| ResourceError::Invalid)?;
        let now = now_ms();
        if request.audience != self.audience
            || request.issuer_policy_revision != self.revision
            || request.expected_audit_sequence <= 0
            || request.expires_at_ms <= now
            || request.expires_at_ms > now + MAX_VALIDITY_MS
        {
            return Err(EVIDENCE);
        }
        Ok((request, train))
    }

    pub(super) fn review_source<'a>(
        &self,
        signed: &'a SignedCapabilityAction,
        evidence: &ReviewEvidence,
    ) -> Result<VerifiedSignature<'a>> {
        if evidence.repository != self.repository
            || evidence.merged_pull_request == 0
            || evidence.successful_ci_run == 0
            || evidence.independent_review == 0
        {
            return Err(EVIDENCE);
        }
        if let Some(release) = &signed.release_statement {
            return self.verify_in(
                RELEASE_DOMAIN,
                &self.independent,
                "independent",
                &release.statement,
                &release.independent_signature,
            );
        }
        self.verify(
            &self.independent,
            "independent",
            &signed.payload,
            signed.independent_signature.as_deref().ok_or(EVIDENCE)?,
        )
    }

    /// The release statement co-signed by the independent reviewer and the
    /// coordinator, after checking its audience, policy revision and validity.
    pub(super) fn release_statement(
        &self,
        signed: &SignedCapabilityAction,
    ) -> Result<Option<(ReleaseStatement, EvidenceDigest)>> {
        let Some(release) = &signed.release_statement else {
            return Ok(None);
        };
        for (key, role, signature) in [
            (
                &self.independent,
                "independent",
                &release.independent_signature,
            ),
            (
                &self.coordinator,
                "coordinator",
                &release.coordinator_signature,
            ),
        ] {
            self.verify_in(RELEASE_DOMAIN, key, role, &release.statement, signature)?;
        }
        let statement: ReleaseStatement = parse_json(&release.statement).map_err(|_| EVIDENCE)?;
        let now = now_ms();
        let validity = statement.expires_at_ms.checked_sub(statement.signed_at_ms);
        if statement.audience != self.audience
            || statement.issuer_policy_revision != self.revision
            || statement.signed_at_ms > now + RELEASE_CLOCK_SKEW_MS
            || statement.signed_at_ms < now - MAX_RELEASE_VALIDITY_MS
            || statement.expires_at_ms <= now
            || validity.is_none_or(|validity| validity > MAX_RELEASE_VALIDITY_MS)
        {
            return Err(EVIDENCE);
        }
        let digest = crate::digest(&release.statement)
            .try_into()
            .map_err(unavailable)?;
        Ok(Some((statement, digest)))
    }

    pub(super) fn review<'a>(
        &self,
        signed: &'a SignedCapabilityAction,
        evidence: &ReviewEvidence,
        tier: ReviewTier,
        receipt: &mut VerifiedReceipt<'a>,
    ) -> Result<()> {
        if tier >= ReviewTier::T1 || evidence.coordinator_review.is_some() {
            if evidence
                .coordinator_review
                .is_none_or(|id| id == 0 || id == evidence.independent_review)
            {
                return Err(EVIDENCE);
            }
            let signature = match &signed.release_statement {
                Some(release) => self.verify_in(
                    RELEASE_DOMAIN,
                    &self.coordinator,
                    "coordinator",
                    &release.statement,
                    &release.coordinator_signature,
                )?,
                None => self.verify(
                    &self.coordinator,
                    "coordinator",
                    &signed.payload,
                    signed.coordinator_signature.as_deref().ok_or(EVIDENCE)?,
                )?,
            };
            receipt.signatures.insert("coordinator", signature);
        }
        if tier == ReviewTier::T2 || evidence.owner_approval.is_some() {
            let signature = self.owner_approval(signed, evidence.owner_approval)?;
            receipt.signatures.insert("owner", signature);
        }
        Ok(())
    }

    pub(super) fn owner_approval<'a>(
        &self,
        signed: &'a SignedCapabilityAction,
        approval: Option<uuid::Uuid>,
    ) -> Result<VerifiedSignature<'a>> {
        if approval.is_none_or(|id| id.is_nil()) {
            return Err(EVIDENCE);
        }
        self.verify(
            &self.owner,
            "owner",
            &signed.payload,
            signed.owner_signature.as_deref().ok_or(EVIDENCE)?,
        )
    }
}
