#[path = "../capability_contract/yaml.rs"]
mod yaml;

use orkestr_v2_contracts::capability::{provider_session, CapabilityManifest};
use std::collections::{BTreeMap, BTreeSet};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [provider, chat, grants, manifests @ ..] = args.as_slice() else {
        return Err("usage: capability_session codex|claude CHAT GRANTS.json MANIFEST...".into());
    };
    if !matches!(provider.as_str(), "codex" | "claude") {
        return Err("unknown provider".into());
    }
    // GRANTS.json is Core's effective grant export: {"chat:id": ["capability.id", ...]}.
    let grants: BTreeMap<String, BTreeSet<String>> =
        serde_json::from_str(&std::fs::read_to_string(grants)?)?;
    let effective = grants.get(chat).cloned().unwrap_or_default();
    let mut loaded: Vec<CapabilityManifest> = Vec::new();
    for path in manifests {
        let manifest = yaml::parse_yaml(&std::fs::read_to_string(path)?)
            .ok_or("invalid capability manifest")?;
        loaded.push(manifest);
    }
    let session = provider_session(provider, &loaded, chat, &effective);
    println!("{}", serde_json::to_string_pretty(&session)?);
    Ok(())
}
