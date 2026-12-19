#[path = "../../examples/capability_contract/yaml.rs"]
mod yaml_fixture;

use super::{generator, CapabilityKind, CapabilityManifest, PackageVersion};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn yaml(id: &str) -> String {
    std::fs::read_to_string(
        repo()
            .join(generator::FIXTURE_DIR)
            .join(id)
            .join("orkestr.yaml"),
    )
    .expect("fixture manifest")
}

fn manifest(id: &str) -> CapabilityManifest {
    yaml_fixture::parse_yaml(&yaml(id)).expect("valid capability fixture")
}

fn document(id: &str) -> Value {
    serde_json::to_value(manifest(id)).unwrap()
}

fn rejects(document: Value) {
    assert!(serde_json::from_value::<CapabilityManifest>(document).is_err());
}

#[test]
fn accepts_all_four_kinds_and_round_trips() {
    let skill = manifest("example.guide");
    assert!(matches!(skill.v1().kind, CapabilityKind::Skill { .. }));
    let watcher = manifest("example.health");
    assert!(matches!(watcher.v1().kind, CapabilityKind::Watcher { .. }));
    let hook = manifest("example.run");
    assert!(matches!(hook.v1().kind, CapabilityKind::Hook { .. }));
    let host_tool = manifest("example.lookup");
    assert!(matches!(
        host_tool.v1().kind,
        CapabilityKind::HostTool { .. }
    ));

    for fixture in generator::FIXTURES {
        let wire = document(fixture);
        let parsed = serde_json::from_value::<CapabilityManifest>(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), wire);
    }
}

#[test]
fn lifecycle_defaults_to_reviewed_and_rejects_unknown_stages() {
    let fixture = yaml("example.guide");
    for stage in [
        "proposed",
        "reviewed",
        "installed",
        "active",
        "disabled",
        "retired",
    ] {
        let input = format!("{fixture}\nlifecycle: {stage}\n");
        let manifest = yaml_fixture::parse_yaml(&input).expect("valid lifecycle stage");
        assert_eq!(serde_json::to_value(manifest).unwrap()["lifecycle"], stage);
    }
    assert_eq!(document("example.guide")["lifecycle"], "reviewed");
    for invalid in ["unknown", "null", "true"] {
        let input = format!("{fixture}\nlifecycle: {invalid}\n");
        assert!(yaml_fixture::parse_yaml(&input).is_none());
    }
}

#[test]
fn new_manifests_require_an_explicit_top_level_lifecycle() {
    let fixture = yaml("example.guide");
    for field in [
        "",
        "# lifecycle: proposed",
        "lifecycle: null",
        "lifecycle: unknown",
    ] {
        let input = format!("{fixture}\n{field}\n");
        assert!(yaml_fixture::parse_yaml_with_lifecycle(&input, true).is_none());
    }
    for field in ["lifecycle: proposed", "'lifecycle': reviewed"] {
        let input = format!("{fixture}\n{field}\n");
        assert!(yaml_fixture::parse_yaml_with_lifecycle(&input, true).is_some());
    }
}

#[test]
fn rejects_missing_or_invalid_identity_and_grants() {
    for version in [json!(0), json!(2), json!("1"), json!(null)] {
        let mut wire = document("example.guide");
        wire["schema_version"] = version;
        rejects(wire);
    }
    for field in ["owner", "schema_version", "grants"] {
        let mut wire = document("example.guide");
        wire.as_object_mut().unwrap().remove(field);
        rejects(wire);
    }
    for (field, invalid) in [
        ("owner", json!({"thread": "thread:"})),
        ("version", json!("1.2")),
        ("grants", json!({"default": "allow", "chats": []})),
        ("grants", json!({"default": "deny", "chats": ["chat:*"]})),
    ] {
        let mut wire = document("example.guide");
        wire[field] = invalid;
        rejects(wire);
    }

    let duplicate = format!("{}\nschema_version: 1\n", yaml("example.guide"));
    assert!(yaml_fixture::parse_yaml(&duplicate).is_none());
}

#[test]
fn rejects_cross_kind_fields() {
    let skill = document("example.guide");
    let watcher = document("example.health");
    let hook = document("example.run");
    let tool = document("example.lookup");
    for (mut wire, field, value) in [
        (skill.clone(), "trigger", watcher["trigger"].clone()),
        (skill.clone(), "health", watcher["health"].clone()),
        (skill, "operations", json!(null)),
        (watcher.clone(), "subscribes", hook["subscribes"].clone()),
        (watcher, "operations", tool["operations"].clone()),
        (hook.clone(), "trigger", json!({})),
        (hook, "subscribes", json!([])),
        (tool, "operations", json!([])),
    ] {
        wire[field] = value;
        rejects(wire);
    }
}

#[test]
fn rejects_unbound_operation_permissions_and_duplicate_names() {
    let tool = document("example.lookup");
    let mut missing = tool.clone();
    missing["operations"][0]
        .as_object_mut()
        .unwrap()
        .remove("permissions");
    rejects(missing);
    let mut empty = tool.clone();
    empty["operations"][0]["permissions"] = json!([]);
    rejects(empty);
    let mut undeclared = tool.clone();
    undeclared["operations"][0]["permissions"] = json!(["net:egress:example-service"]);
    rejects(undeclared);
    let mut duplicate = tool.clone();
    duplicate["operations"] = json!([tool["operations"][0], tool["operations"][0]]);
    rejects(duplicate);

    let mut watcher = document("example.health");
    watcher["permissions"] = json!([]);
    rejects(watcher);
}

#[test]
fn rejects_literal_secret_values_and_unscoped_paths() {
    let watcher = document("example.health");
    for (field, invalid) in [
        (
            "secrets",
            json!({"example-service-token": "fixture secret value"}),
        ),
        ("secrets", json!(["example-service-token=fixture-value"])),
        (
            "secrets",
            json!([format!("{}{}", "xoxb-", "synthetic-fixture")]),
        ),
        ("config", json!({"fixture_secret": "fixture-value"})),
        ("config_schema", json!({"default": "fixture-value"})),
        ("config_schema", json!("../schemas/config.json")),
        (
            "state",
            json!({"path": "/var/lib/orkestr/cap/example.other", "backup": true}),
        ),
    ] {
        let mut wire = watcher.clone();
        wire[field] = invalid;
        rejects(wire);
    }
    let mut inline_credential = watcher;
    inline_credential["grants"]["chats"] = json!([format!("chat:{}{}", "ghp_", "fixture")]);
    rejects(inline_credential);
}

#[test]
fn generates_stable_schemas_and_scoped_samples() {
    let manifests: Vec<_> = generator::FIXTURES.map(manifest).into();
    let artifacts = generator::artifacts(&manifests).unwrap();
    assert_eq!(artifacts, generator::artifacts(&manifests).unwrap());
    let output_root = std::env::var_os("ORKESTR_CAPABILITY_OUTPUT_ROOT").map(PathBuf::from);
    for (path, expected) in &artifacts {
        let output = output_root
            .as_ref()
            .map_or_else(|| repo().join(path), |root| root.join(path));
        if output_root.is_some() {
            std::fs::create_dir_all(output.parent().unwrap()).unwrap();
            std::fs::write(&output, expected).unwrap();
        }
        let on_disk = std::fs::read_to_string(output).unwrap();
        assert!(on_disk == *expected, "regenerate {path}");
    }

    let sample: Value = serde_json::from_str(&artifacts[2].1).unwrap();
    for provider in ["codex", "claude"] {
        let session = &sample[provider];
        assert_eq!(session["skills"].as_array().unwrap().len(), 1);
        assert_eq!(session["host_tools"].as_array().unwrap().len(), 1);
        assert_eq!(session["skills"][0]["id"], "example.guide");
        assert_eq!(session["host_tools"][0]["id"], "example.lookup");
    }
    for private in [
        "thread:example-owner",
        "chat:example",
        "example-service-token",
        "core:read:fixture",
    ] {
        assert!(!artifacts[2].1.contains(private));
    }

    let mut out_of_scope = document("example.guide");
    out_of_scope["grants"]["chats"] = json!(["chat:other"]);
    let mut manifests = manifests;
    manifests[0] = serde_json::from_value(out_of_scope).unwrap();
    let revoked = generator::artifacts(&manifests).unwrap();
    let sample: Value = serde_json::from_str(&revoked[2].1).unwrap();
    assert_eq!(sample["codex"]["skills"], json!([]));
    assert_eq!(sample["claude"]["skills"], json!([]));
}

#[test]
fn package_versions_follow_semver() {
    for version in [
        "0.0.0",
        "1.2.3",
        "1.2.3-beta.1+fixture.01",
        "1.2.3--",
        "01.2.3",
        "1.02.3",
        "1.2.3-01",
        "1.2.3-rc..4",
        "1.2.3+tool+build",
        "1.2.3+",
        "1.2.3-",
        "1.2.3.4",
        "1.2",
        "v1.2.3",
        "1.2.3-α",
    ] {
        let accepted = serde_json::from_value::<PackageVersion>(json!(version)).is_ok();
        assert_eq!(
            accepted,
            semver::Version::parse(version).is_ok(),
            "{version}"
        );
    }
}

fn moved_capabilities() -> Vec<(&'static str, Value)> {
    // The W1-06 rows that passed the hygiene guard.
    const IDS: [&str; 6] = [
        "orkestr.chat-rules",
        "orkestr.git-tool",
        "orkestr.new-chat",
        "orkestr.peer-notes",
        "orkestr.sites",
        "orkestr.workspace-reader",
    ];
    let root = repo().join("capabilities");
    IDS.into_iter()
        .map(|id| {
            let path = root.join(id).join("orkestr.yaml");
            let yaml = std::fs::read_to_string(&path)
                .unwrap_or_else(|err| panic!("{}: {err}", path.display()));
            let parsed = yaml_fixture::parse_yaml(&yaml)
                .unwrap_or_else(|| panic!("invalid capability manifest: {}", path.display()));
            assert_eq!(parsed.v1().id.as_str(), id);
            (id, serde_json::to_value(&parsed).unwrap())
        })
        .collect()
}

#[test]
fn moved_host_tool_manifests_are_valid_default_deny_and_complete() {
    let rows = moved_capabilities();
    for (id, doc) in &rows {
        assert_eq!(doc["kind"], "host_tool", "{id}");
        assert_eq!(doc["grants"]["default"], "deny", "{id}");
        assert_eq!(
            doc["grants"]["chats"],
            json!([]),
            "{id} must not pre-grant a chat"
        );
        assert!(
            doc["owner"]["thread"]
                .as_str()
                .unwrap()
                .starts_with("thread:"),
            "{id}"
        );
        let dir = repo().join("capabilities").join(id);
        for op in doc["operations"].as_array().unwrap() {
            let schema = dir.join(op["input_schema"].as_str().unwrap());
            serde_json::from_str::<Value>(&std::fs::read_to_string(schema).unwrap()).unwrap();
        }
        assert!(
            dir.join(doc["health"]["probe"].as_str().unwrap()).is_file(),
            "{id}"
        );
        assert!(dir.join("PROVENANCE.json").is_file(), "{id}");
    }
}

#[test]
fn moved_host_tools_appear_for_a_granted_chat_and_vanish_after_revocation() {
    use std::collections::BTreeSet;
    let rows = moved_capabilities();
    let manifests: Vec<CapabilityManifest> = rows
        .iter()
        .map(|(_, doc)| {
            let mut eligible = doc.clone();
            eligible["grants"]["chats"] = json!(["chat:example"]);
            serde_json::from_value(eligible).unwrap()
        })
        .collect();
    let all: BTreeSet<String> = rows.iter().map(|(id, _)| id.to_string()).collect();
    for provider in ["codex", "claude"] {
        let granted = super::provider_session(provider, &manifests, "chat:example", &all);
        assert_eq!(granted.host_tools.len(), all.len(), "{provider}");
        let granted_ids: BTreeSet<_> = granted.host_tools.into_iter().map(|tool| tool.id).collect();
        assert_eq!(granted_ids, all, "{provider}");
        assert!(granted.skills.is_empty());
        let mut revoked_set = all.clone();
        revoked_set.remove("orkestr.git-tool");
        let revoked = super::provider_session(provider, &manifests, "chat:example", &revoked_set);
        assert_eq!(revoked.host_tools.len(), revoked_set.len(), "{provider}");
        let revoked_ids: BTreeSet<_> = revoked.host_tools.into_iter().map(|tool| tool.id).collect();
        assert_eq!(revoked_ids, revoked_set, "{provider}");
        let other_chat = super::provider_session(provider, &manifests, "chat:other", &all);
        assert!(other_chat.host_tools.is_empty());
        let none = super::provider_session(provider, &manifests, "chat:example", &BTreeSet::new());
        assert!(none.host_tools.is_empty());
    }
}

#[test]
fn skill_session_follows_effective_grants() {
    use std::collections::BTreeSet;
    let skill = manifest("example.guide");
    let manifests = [skill];
    let granted: BTreeSet<String> = ["example.guide".to_string()].into();
    for provider in ["codex", "claude"] {
        let on = super::provider_session(provider, &manifests, "chat:example", &granted);
        assert_eq!(on.skills.len(), 1);
        assert_eq!(
            on.skills[0].path,
            format!(".{provider}/skills/example.guide/SKILL.md")
        );
        let off = super::provider_session(provider, &manifests, "chat:example", &BTreeSet::new());
        assert!(off.skills.is_empty());
    }
}

#[test]
fn rejects_repeated_keys_instead_of_keeping_the_last() {
    let raw = serde_json::to_string(&document("example.health")).unwrap();
    assert!(serde_json::from_str::<CapabilityManifest>(&raw).is_ok());
    for repeated in [
        raw.replacen(
            "\"permissions\":[",
            "\"permissions\":[\"root:write:fixture\"],\"permissions\":[",
            1,
        ),
        raw.replacen(
            "\"owner\":{",
            "\"owner\":{\"thread\":\"thread:other\"},\"owner\":{",
            1,
        ),
        raw.replacen("\"thread\":", "\"thread\":\"thread:other\",\"thread\":", 1),
    ] {
        assert_ne!(repeated, raw);
        let refused = serde_json::from_str::<CapabilityManifest>(&repeated).unwrap_err();
        assert!(refused.to_string().contains("duplicate key"), "{refused}");
        // A proposal carrying the manifest is refused the same way.
        let proposal = format!("{{\"proposing_chat\":null,\"manifest\":{repeated}}}");
        assert!(serde_json::from_str::<super::registry::CapabilityProposal>(&proposal).is_err());
    }
}
