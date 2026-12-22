use super::{provider_session, CapabilityManifest, ProviderSession, SchemaVersion};
use schemars::{schema_for, JsonSchema};
use serde::Serialize;
use std::collections::BTreeSet;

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

fn session(provider: &str, manifests: &[CapabilityManifest]) -> ProviderSession {
    // These are simulated Core grants for the sample session only.
    let effective: BTreeSet<String> = ["example.guide", "example.lookup"].map(String::from).into();
    provider_session(provider, manifests, "chat:example", &effective)
}

fn render(value: &impl Serialize) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(value).map(|mut rendered| {
        rendered.push('\n');
        rendered
    })
}
