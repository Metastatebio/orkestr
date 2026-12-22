//! Every capability manifest shipped under `capabilities/` must pass the v1 contract validator.
#[path = "../examples/capability_contract/yaml.rs"]
mod yaml;

use orkestr_v2_contracts::capability::CapabilityManifest;
use std::collections::BTreeSet;
use std::path::PathBuf;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../capabilities")
}

#[test]
fn every_shipped_manifest_is_valid() {
    let mut missing_platform_ids = BTreeSet::from([
        "platform.codex-login-watch",
        "platform.coordinator-mirror-replies",
        "platform.manager-stall-sampler",
        "platform.service-control-watch",
        "platform.timer-change-trigger",
    ]);
    for entry in std::fs::read_dir(root()).expect("capabilities directory") {
        let path = entry.expect("directory entry").path().join("orkestr.yaml");
        if !path.is_file() {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("manifest text");
        let manifest = yaml::parse_yaml(&text)
            .unwrap_or_else(|| panic!("invalid manifest: {}", path.display()));
        missing_platform_ids.remove(manifest.v1().id.as_str());
    }
    assert!(
        missing_platform_ids.is_empty(),
        "missing W1-08 platform capabilities: {missing_platform_ids:?}"
    );
}
