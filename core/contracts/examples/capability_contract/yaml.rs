use super::CapabilityManifest;

pub fn parse_yaml(input: &str) -> Option<CapabilityManifest> {
    parse_yaml_with_lifecycle(input, false)
}

pub fn parse_yaml_with_lifecycle(input: &str, required: bool) -> Option<CapabilityManifest> {
    // Parse scalar types before applying the contract and keep input text out of diagnostics.
    let yaml: yaml_serde::Value = yaml_serde::from_str(input).ok()?;
    if required {
        yaml.get("lifecycle")?;
    }
    serde_json::from_value(serde_json::to_value(yaml).ok()?).ok()
}
