//! The host's handover, as carried by the route file.
//!
//! It names the cut generation (the cut's start in milliseconds), the
//! reviewed scope digest of the manifest, and for every manifest binding its
//! previous public thread and that sender's last export sequence. Core opens
//! the export cut from it in the transaction that takes the account, and
//! every later start re-checks the stored cut against it.
use super::{wire_id, RouteManifest};
use orkestr_v2_application::{Result, StoreError};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// One manifest binding at the cut.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HandoverBinding {
    /// The public thread of the previous sender.
    pub legacy_thread: String,
    /// That sender's last export sequence at the cut.
    pub legacy_outbox: i64,
}

/// The route file's `handover`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Handover {
    pub cut_generation: i64,
    pub manifest_scope_sha256: String,
    pub bindings: BTreeMap<String, HandoverBinding>,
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
