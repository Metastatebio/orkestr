//! Provider session metadata derived from effective grants.
use super::{CapabilityKind, CapabilityManifest, PackageVersion};
#[cfg(test)]
use schemars::JsonSchema;
use serde::Serialize;
use std::collections::BTreeSet;

#[derive(Serialize)]
#[cfg_attr(test, derive(JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ProviderSession {
    pub skills: Vec<Skill>,
    pub host_tools: Vec<HostTool>,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Skill {
    pub id: String,
    pub path: String,
    pub version: PackageVersion,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct HostTool {
    pub id: String,
    pub gateway: Gateway,
    pub operations: Vec<String>,
    pub version: PackageVersion,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Gateway {
    pub list: &'static str,
    pub describe: &'static str,
    pub call: &'static str,
}

/// Expose the skills and host tools that Core granted to `chat`.
///
/// `effective` holds the capability IDs in the chat's current effective grant set. A
/// capability appears only when its manifest also lists the chat as eligible, so
/// revoking a grant or narrowing the manifest removes it on the next generation.
pub fn provider_session(
    provider: &str,
    manifests: &[CapabilityManifest],
    chat: &str,
    effective: &BTreeSet<String>,
) -> ProviderSession {
    let mut session = ProviderSession {
        skills: Vec::new(),
        host_tools: Vec::new(),
    };
    for manifest in manifests {
        let manifest = manifest.v1();
        let id = manifest.id.as_str();
        if !effective.contains(id) || !manifest.grants.chats.iter().any(|c| c.as_str() == chat) {
            continue;
        }
        match &manifest.kind {
            CapabilityKind::Skill { .. } => session.skills.push(Skill {
                id: id.into(),
                path: format!(".{provider}/skills/{id}/SKILL.md"),
                version: manifest.version.clone(),
            }),
            CapabilityKind::HostTool { operations, .. } => session.host_tools.push(HostTool {
                id: id.into(),
                operations: operations
                    .iter()
                    .map(|op| op.name.as_str().into())
                    .collect(),
                version: manifest.version.clone(),
                gateway: Gateway {
                    list: "orkestr_capability.list",
                    describe: "orkestr_capability.describe",
                    call: "orkestr_capability.call",
                },
            }),
            CapabilityKind::Watcher { .. } | CapabilityKind::Hook { .. } => {}
        }
    }
    session
}
