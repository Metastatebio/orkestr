use super::*;
use ring::signature::{UnparsedPublicKey, ED25519};

const MAX_VALIDITY_MS: i64 = 5 * 60 * 1000;

#[derive(Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapabilityIssuers {
    audience: String,
    repository: String,
    train: String,
    independent: String,
    coordinator: String,
    owner: String,
}

fn hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != 2 * N || !text.is_ascii() {
        return None;
    }
    let mut bytes = [0; N];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[2 * index..2 * index + 2], 16).ok()?;
    }
    Some(bytes)
}

impl CapabilityIssuers {
    pub fn from_config(text: &str) -> std::result::Result<Self, &'static str> {
        let config: Self = serde_json::from_str(text).map_err(|_| "invalid capability issuers")?;
        let keys = [
            &config.train,
            &config.independent,
            &config.coordinator,
            &config.owner,
        ];
        let keys: Option<std::collections::BTreeSet<_>> =
            keys.iter().map(|key| hex::<32>(key)).collect();
        if config.audience.is_empty()
            || config.repository.is_empty()
            || keys.is_none_or(|keys| keys.len() != 4 || keys.contains(&[0; 32]))
        {
            return Err("invalid capability issuers");
        }
        Ok(config)
    }

    fn verify(key: &str, role: &str, payload: &str, signature: &str) -> Result<()> {
        let key = hex::<32>(key).ok_or(EVIDENCE)?;
        let signature = hex::<64>(signature).ok_or(EVIDENCE)?;
        let message = format!("orkestr-capability-action-v1/{role}\n{payload}");
        UnparsedPublicKey::new(&ED25519, key)
            .verify(message.as_bytes(), &signature)
            .map_err(|_| EVIDENCE)
    }

    pub(super) fn authenticate(
        &self,
        signed: &SignedCapabilityAction,
    ) -> Result<CapabilityTrainAction> {
        Self::verify(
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
            || request.expected_audit_sequence <= 0
            || request.expires_at_ms <= now
            || request.expires_at_ms > now + MAX_VALIDITY_MS
        {
            return Err(EVIDENCE);
        }
        Ok(request)
    }

    pub(super) fn review_source(
        &self,
        signed: &SignedCapabilityAction,
        evidence: &ReviewEvidence,
    ) -> Result<()> {
        if evidence.repository != self.repository
            || evidence.merged_pull_request == 0
            || evidence.successful_ci_run == 0
            || evidence.independent_review == 0
        {
            return Err(EVIDENCE);
        }
        Self::verify(
            &self.independent,
            "independent",
            &signed.payload,
            signed.independent_signature.as_deref().ok_or(EVIDENCE)?,
        )
    }

    pub(super) fn review(
        &self,
        signed: &SignedCapabilityAction,
        evidence: &ReviewEvidence,
        tier: ReviewTier,
    ) -> Result<()> {
        if tier >= ReviewTier::T1 || evidence.coordinator_review.is_some() {
            if evidence
                .coordinator_review
                .is_none_or(|id| id == 0 || id == evidence.independent_review)
            {
                return Err(EVIDENCE);
            }
            Self::verify(
                &self.coordinator,
                "coordinator",
                &signed.payload,
                signed.coordinator_signature.as_deref().ok_or(EVIDENCE)?,
            )?;
        }
        if tier == ReviewTier::T2 || evidence.owner_approval.is_some() {
            self.owner_approval(signed, evidence.owner_approval)?;
        }
        Ok(())
    }

    pub(super) fn owner_approval(
        &self,
        signed: &SignedCapabilityAction,
        approval: Option<uuid::Uuid>,
    ) -> Result<()> {
        if approval.is_none_or(|id| id.is_nil()) {
            return Err(EVIDENCE);
        }
        Self::verify(
            &self.owner,
            "owner",
            &signed.payload,
            signed.owner_signature.as_deref().ok_or(EVIDENCE)?,
        )
    }
}
