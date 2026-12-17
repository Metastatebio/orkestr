//! Every capability manifest shipped under `capabilities/` must pass the v1 contract validator.
#[path = "../examples/capability_contract/yaml.rs"]
mod yaml;

use orkestr_v2_contracts::capability::CapabilityManifest;
use std::path::PathBuf;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../capabilities")
}

#[test]
fn every_shipped_manifest_is_valid() {
    let mut checked = 0;
    for entry in std::fs::read_dir(root()).expect("capabilities directory") {
        let path = entry.expect("directory entry").path().join("orkestr.yaml");
        if !path.is_file() {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("manifest text");
        assert!(
            yaml::parse_yaml(&text).is_some(),
            "invalid manifest: {}",
            path.display()
        );
        checked += 1;
    }
    assert!(
        checked >= 15,
        "expected the platform capabilities, found {checked}"
    );
}
