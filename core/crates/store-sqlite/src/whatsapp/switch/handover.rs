//! The host's cut handover and reversal handback, as carried by the route
//! file.
//!
//! The cut handover names the cut generation (the host's cut start in
//! milliseconds), the reviewed scope digest of the manifest, and for every
//! manifest binding its adapter public thread and the stopped adapter outbox's
//! last export sequence. Core opens the export cut from it in the transaction
//! that gives Core the account. The handback repeats the generation and the
//! outbox sequences read again from the stopped ledgers; Core seals the
//! reversal inventory against it.
use super::{wire_id, RouteManifest};
use orkestr_v2_application::{Result, StoreError};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// One manifest binding at the cut.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HandoverBinding {
    /// The Legacy public thread the binding's exports belong to.
    pub legacy_thread: String,
    /// The stopped Legacy outbox's last export sequence at the cut.
    pub legacy_outbox: i64,
}

/// The route file's `handover`, required when Core owns the account.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Handover {
    pub cut_generation: i64,
    pub manifest_scope_sha256: String,
    pub bindings: BTreeMap<String, HandoverBinding>,
}

/// One cohort binding at the reversal.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HandbackBinding {
    /// The stopped Legacy outbox's last export sequence, read again.
    pub legacy_outbox: i64,
}

/// The route file's `handback`, written with `mode=legacy` by a rollback.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Handback {
    pub cut_generation: i64,
    pub bindings: BTreeMap<String, HandbackBinding>,
}

fn digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

impl Handover {
    /// The handover must name exactly the manifest's bindings.
    pub fn validate(&self, manifest: &RouteManifest) -> Result<()> {
        if self.cut_generation <= 0
            || !digest(&self.manifest_scope_sha256)
            || self.bindings.len() != manifest.bindings.len()
            || manifest
                .bindings
                .iter()
                .any(|binding| !self.bindings.contains_key(&binding.binding_id))
            || self
                .bindings
                .values()
                .any(|binding| !wire_id(&binding.legacy_thread) || binding.legacy_outbox < 0)
        {
            return Err(StoreError::Invalid);
        }
        Ok(())
    }
}

impl Handback {
    pub fn valid(&self) -> bool {
        self.cut_generation > 0
            && self
                .bindings
                .iter()
                .all(|(binding, row)| wire_id(binding) && row.legacy_outbox >= 0)
    }
}

impl Handover {
    /// The handback a rollback writes while the Legacy units stayed stopped.
    pub fn unchanged_handback(&self) -> Handback {
        Handback {
            cut_generation: self.cut_generation,
            bindings: self
                .bindings
                .iter()
                .map(|(binding, row)| {
                    (
                        binding.clone(),
                        HandbackBinding {
                            legacy_outbox: row.legacy_outbox,
                        },
                    )
                })
                .collect(),
        }
    }
}

/// A synthetic handover for every manifest binding.
#[cfg(test)]
pub(crate) fn fixture_handover(manifest: &RouteManifest, generation: i64) -> Handover {
    Handover {
        cut_generation: generation,
        manifest_scope_sha256: "5".repeat(64),
        bindings: manifest
            .bindings
            .iter()
            .map(|binding| {
                (
                    binding.binding_id.clone(),
                    HandoverBinding {
                        legacy_thread: format!("thread-{}", binding.binding_id),
                        legacy_outbox: 3,
                    },
                )
            })
            .collect(),
    }
}
