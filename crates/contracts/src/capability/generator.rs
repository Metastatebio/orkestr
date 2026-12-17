use super::{CapabilityKind, CapabilityManifest, PackageVersion, SchemaVersion};
use schemars::{schema_for, JsonSchema};
use serde::Serialize;

pub const FIXTURE_DIR: &str = "tests/contracts/capability/v1";
pub const FIXTURES: [&str; 4] = [
    "example.guide",
    "example.health",
    "example.lookup",
    "example.run",
];

#[derive(JsonSchema, Serialize)]
#[serde(deny_unknown_fields)]
struct ProviderMetadata {
    schema_version: SchemaVersion,
    codex: ProviderSession,
    claude: ProviderSession,
}

#[derive(JsonSchema, Serialize)]
#[serde(deny_unknown_fields)]
struct ProviderSession {
    skills: Vec<Skill>,
    host_tools: Vec<HostTool>,
}

#[derive(JsonSchema, Serialize)]
#[serde(deny_unknown_fields)]
struct Skill {
    id: String,
    path: String,
    version: PackageVersion,
}

#[derive(JsonSchema, Serialize)]
#[serde(deny_unknown_fields)]
struct HostTool {
    id: String,
    gateway: Gateway,
    operations: Vec<String>,
    version: PackageVersion,
}

#[derive(JsonSchema, Serialize)]
#[serde(deny_unknown_fields)]
struct Gateway {
    list: &'static str,
    describe: &'static str,
    call: &'static str,
}

fn session(provider: &str, manifests: &[CapabilityManifest]) -> ProviderSession {
    let mut session = ProviderSession {
        skills: Vec::new(),
        host_tools: Vec::new(),
    };
    for manifest in manifests {
        let manifest = manifest.v1();
        // These are simulated Core grants for the sample session only.
        if !matches!(manifest.id.as_str(), "example.guide" | "example.lookup")
            || !manifest
                .grants
                .chats
                .iter()
                .any(|chat| chat.as_str() == "chat:example")
        {
            continue;
        }
        let id = manifest.id.as_str();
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

pub fn artifacts(
    manifests: &[CapabilityManifest],
) -> Result<[(&'static str, String); 3], serde_json::Error> {
    Ok([
        (
            "capabilities/schema/manifest-v1.schema.json",
            render(&schema_for!(CapabilityManifest))?,
        ),
        (
            "capabilities/schema/provider-metadata-v1.schema.json",
            render(&schema_for!(ProviderMetadata))?,
        ),
        (
            "tests/contracts/capability/v1/provider-metadata.json",
            render(&ProviderMetadata {
                schema_version: SchemaVersion,
                codex: session("codex", manifests),
                claude: session("claude", manifests),
            })?,
        ),
    ])
}

fn render(value: &impl Serialize) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(value).map(|mut rendered| {
        rendered.push('\n');
        rendered
    })
}
