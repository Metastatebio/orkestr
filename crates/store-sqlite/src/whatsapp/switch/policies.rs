//! Per-chat egress policies from the reviewed manifest.
//!
//! A manifest binding carries the reviewed audience bits and presentation of
//! its adapter binding and relay group. Core enrolls them in the transaction
//! that gives it the account, and fixes the switch point there: the
//! conversation's latest message sequence and the current time. Observers
//! adopt nothing at or before it, so nothing the adapter route answered is
//! answered again.
//!
//! - No policy for the binding's generation: enroll it.
//! - A new move to Core with a stored policy: the stored switch point
//!   belongs to an earlier cut, so the reviewed policy is enrolled again
//!   under the next revision with a fresh switch point.
//! - A restart while Core already owns the account keeps the stored policy.
//!   A policy enrollment wrote that differs from the manifest is kept and
//!   reported as drift, never overwritten.
//! - An owner's own edit (`update_whatsapp_egress_policy`) wins over the
//!   manifest. A restart keeps it and does not call it drift. A re-cut keeps
//!   its settings and only advances the switch point, and alerts when the
//!   manifest's policy differs from the owner's. Core keeps no record of the
//!   manifest policy an edit replaced (that needs a column), so a manifest
//!   change under an owner edit is reported at the next re-cut, not at each
//!   restart. A changed manifest also changes the handover fence, which
//!   refuses the binding's carried sends.
//! - A manifest policy that contradicts its own binding is refused before
//!   any write (see `ManifestEgressPolicy::consistent_with`).
//! - A manifest binding without a policy is reported; the egress runtime
//!   refuses to send for it.
use super::{db, ManifestBinding, ManifestChatKind, ManifestRole, RouteManifest};
use crate::conversation::archive::archived_links_in;
use crate::whatsapp::egress::{
    enroll_whatsapp_egress_policy_in, restart_whatsapp_egress_policy_in, reviewed_policy_digest,
    whatsapp_egress_policy_in, EgressPresentation, EgressSettings, SendScope, StoredPolicy,
};
use orkestr_v2_application::{runtime::RuntimeStoreError, StoreError};
use serde::{Deserialize, Serialize};
use sqlx::SqliteConnection;

/// The reviewed egress policy of one manifest binding.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ManifestEgressPolicy {
    /// Lowercase SHA-256 of the reviewed adapter binding selector.
    pub selector_sha256: String,
    pub owner_only_verified: bool,
    /// The adapter binding lists participants (any role).
    pub has_listed_participants: bool,
    pub progress_updates: bool,
    pub deep_heartbeat: bool,
    pub work_notices: bool,
    pub deep_updates: Option<bool>,
    pub local_reply_mirror: bool,
    pub connected_assistant_label: Option<String>,
    pub goal_footer_default: bool,
    pub reply_prefix: Option<String>,
    pub max_reply_chars: Option<i64>,
    pub append_debug_footer: bool,
    pub footer_suppressed: bool,
    pub acknowledgement: Option<serde_json::Value>,
}

impl ManifestEgressPolicy {
    /// The stored settings for a switch point.
    pub fn settings(&self, switched_sequence: i64, switched_ms: i64) -> EgressSettings {
        EgressSettings {
            owner_only_verified: self.owner_only_verified,
            has_listed_participants: self.has_listed_participants,
            progress_updates: self.progress_updates,
            deep_heartbeat: self.deep_heartbeat,
            work_notices: self.work_notices,
            presentation: EgressPresentation {
                deep_updates: self.deep_updates,
                local_reply_mirror: self.local_reply_mirror,
                connected_assistant_label: self.connected_assistant_label.clone(),
                goal_footer_default: self.goal_footer_default,
                reply_prefix: self.reply_prefix.clone(),
                max_reply_chars: self.max_reply_chars,
                append_debug_footer: self.append_debug_footer,
                footer_suppressed: self.footer_suppressed,
                acknowledgement: self.acknowledgement.clone(),
                switched_sequence,
                switched_ms,
            },
        }
    }

    /// Whether the audience bits agree with the facts the same manifest
    /// binding states. Core cannot read the leaf's membership at the switch,
    /// so it refuses what the manifest itself contradicts:
    /// - `has_listed_participants=false` while the binding lists a member
    ///   alias or keeps the owner's label for denied participants;
    /// - `owner_only_verified=true` for a direct chat, because an owner-only
    ///   attestation comes from a group membership check.
    pub(super) fn consistent_with(&self, binding: &ManifestBinding) -> bool {
        let lists_participants = binding.label_owner
            || binding
                .aliases
                .iter()
                .any(|alias| alias.role == ManifestRole::Member);
        (self.has_listed_participants || !lists_participants)
            && (!self.owner_only_verified || binding.chat_kind == ManifestChatKind::Group)
    }

    pub(super) fn valid(&self) -> bool {
        self.selector_sha256.len() == 64
            && self
                .selector_sha256
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            && self.settings(0, 0).presentation.valid()
    }
}

/// What the switch did with the manifest's policies. Binding IDs are kept
/// for alerts only; callers log at most their first eight characters.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PolicyEnrollment {
    pub created: usize,
    pub restarted: usize,
    pub kept: usize,
    /// Owner edits that stand (kept at a restart or across a re-cut).
    pub owner_edited: usize,
    /// Enrolled policies the manifest no longer matches (kept, alerted).
    pub drifted: Vec<String>,
    /// A re-cut kept the owner's edit although the manifest's policy differs.
    pub overridden: Vec<String>,
    pub missing: Vec<String>,
}

/// Why enrollment stopped.
pub(super) enum EnrollFailure {
    /// The Store or the binding refused the policy: the move must not commit.
    Refused(&'static str),
    Store(StoreError),
}

impl From<StoreError> for EnrollFailure {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

fn route(manifest: &RouteManifest, binding: &ManifestBinding) -> SendScope {
    SendScope {
        binding_id: binding.binding_id.clone(),
        account_id: manifest.account_id.clone(),
        chat_id: binding.chat_id.clone(),
        chat_kind: binding.chat_kind.as_str().into(),
    }
}

fn store_error(error: RuntimeStoreError) -> EnrollFailure {
    match error {
        RuntimeStoreError::InvalidInput => EnrollFailure::Refused("policy_invalid"),
        RuntimeStoreError::Fenced | RuntimeStoreError::Conflict => {
            EnrollFailure::Refused("policy_conflict")
        }
        _ => EnrollFailure::Store(StoreError::Unavailable),
    }
}

/// Enroll every manifest policy in the switch's writer transaction. `moved`
/// is true when this transaction moved the account from Legacy to Core.
pub(super) async fn enroll_manifest_policies_in(
    tx: &mut SqliteConnection,
    manifest: &RouteManifest,
    moved: bool,
) -> std::result::Result<PolicyEnrollment, EnrollFailure> {
    let mut receipt = PolicyEnrollment::default();
    let switched_ms: i64 =
        sqlx::query_scalar("SELECT CAST((julianday('now')-2440587.5)*86400000 AS INTEGER)")
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
    let archived = archived_links_in(&mut *tx, &manifest.account_id)
        .await
        .map_err(db)?;
    for binding in &manifest.bindings {
        // Nothing is sent for an archived chat; taking it back moves its
        // switch point.
        if archived.contains(&binding.binding_id) {
            receipt.kept += 1;
            continue;
        }
        let Some(policy) = &binding.egress_policy else {
            receipt.missing.push(binding.binding_id.clone());
            continue;
        };
        let route = route(manifest, binding);
        let StoredPolicy {
            policy: stored,
            reviewed,
            owner_edited,
        } = whatsapp_egress_policy_in(tx, &route)
            .await
            .map_err(store_error)?;
        let presentation = &stored.settings.presentation;
        // The manifest's policy at the stored switch point.
        let same = policy.settings(presentation.switched_sequence, presentation.switched_ms);
        if stored.revision > 0 && !moved {
            if owner_edited {
                // The owner's edit wins; it is not drift.
                receipt.owner_edited += 1;
                continue;
            }
            let digest =
                reviewed_policy_digest(&policy.selector_sha256, &same).map_err(store_error)?;
            if stored.settings == same && reviewed.as_deref() == Some(digest.as_str()) {
                receipt.kept += 1;
            } else {
                receipt.drifted.push(binding.binding_id.clone());
            }
            continue;
        }
        let sequence: i64 = sqlx::query_scalar(
            "SELECT coalesce(max(sequence),0) FROM messages WHERE conversation_id=?",
        )
        .bind(&binding.conversation_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        if stored.revision > 0 && owner_edited {
            // A re-cut needs a fresh switch point but keeps the owner's edit.
            let mut settings = stored.settings.clone();
            settings.presentation.switched_sequence = sequence;
            settings.presentation.switched_ms = switched_ms;
            restart_whatsapp_egress_policy_in(tx, &route, &settings, None)
                .await
                .map_err(store_error)?;
            receipt.owner_edited += 1;
            if stored.settings != same {
                receipt.overridden.push(binding.binding_id.clone());
            }
            continue;
        }
        let settings = policy.settings(sequence, switched_ms);
        if stored.revision > 0 {
            restart_whatsapp_egress_policy_in(tx, &route, &settings, Some(&policy.selector_sha256))
                .await
                .map_err(store_error)?;
            receipt.restarted += 1;
        } else {
            let generation: i64 = sqlx::query_scalar(
                "SELECT grant_generation FROM whatsapp_ingress_bindings WHERE binding_id=?",
            )
            .bind(&binding.binding_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
            enroll_whatsapp_egress_policy_in(
                tx,
                &route,
                generation,
                &settings,
                &policy.selector_sha256,
            )
            .await
            .map_err(store_error)?;
            receipt.created += 1;
        }
    }
    Ok(receipt)
}

#[cfg(test)]
mod tests;

/// Enroll the manifest template's default policy for a chat created while
/// Core owns the account, in the enrollment's transaction.
pub(super) async fn enroll_default_policy_in(
    tx: &mut SqliteConnection,
    route: &SendScope,
    conversation: &str,
    template: &ManifestEgressPolicy,
) -> std::result::Result<(), EnrollFailure> {
    let switched_ms: i64 =
        sqlx::query_scalar("SELECT CAST((julianday('now')-2440587.5)*86400000 AS INTEGER)")
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
    let sequence: i64 = sqlx::query_scalar(
        "SELECT coalesce(max(sequence),0) FROM messages WHERE conversation_id=?",
    )
    .bind(conversation)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    let generation: i64 = sqlx::query_scalar(
        "SELECT grant_generation FROM whatsapp_ingress_bindings WHERE binding_id=?",
    )
    .bind(&route.binding_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    let settings = template.settings(sequence, switched_ms);
    enroll_whatsapp_egress_policy_in(tx, route, generation, &settings, &template.selector_sha256)
        .await
        .map(|_| ())
        .map_err(store_error)
}
