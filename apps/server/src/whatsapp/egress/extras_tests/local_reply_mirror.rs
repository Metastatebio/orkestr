use super::*;
use serde_json::{json, Value};

const FIXTURE: &str = include_str!(
    "../../../../../../checks/tests/contracts/whatsapp/v1/egress/local_reply_mirror.json"
);

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value[key].as_str()
}

#[test]
fn matches_the_pinned_adapter_group_copy() {
    let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
    let cases = fixture["cases"].as_array().unwrap();
    assert!(cases.len() >= 31);
    let footer = NeedsYouFooter {
        text: text(&fixture["footer"], "text").map(str::to_owned),
        work: text(&fixture["footer"], "work").map(str::to_owned),
    };
    for case in cases {
        let name = &case["name"];
        let expected = &case["expect"]["copy"];
        let raw = &case["author"];
        let author = LocalAuthor {
            role: raw["role"].as_str().unwrap(),
            label: text(raw, "label"),
            source: text(raw, "source"),
            group_mirror: raw["group_mirror"] == true,
            connected_assistant_label: text(raw, "connected_assistant_label"),
        };
        let files: Vec<&str> = case["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|file| {
                text(file, "filename")
                    .filter(|n| !n.is_empty())
                    .or(text(file, "name"))
                    .unwrap_or("")
            })
            .collect();
        let identity = &case["identity"];
        let message = LocalFinal {
            id: fixture["reply"].as_str().unwrap(),
            text: case["expect"]["message_text"].as_str().unwrap(),
            notice: case["notice"] == true,
            no_reply: case["no_reply"] == true,
            files,
            identity: ExportIdentity {
                provider: text(identity, "provider").map(str::to_owned),
                model: text(identity, "model").map(str::to_owned),
                observed_reasoning_effort: None,
                layer: text(identity, "layer").map(str::to_owned),
                identity_source: text(identity, "identitySource").map(str::to_owned),
            },
        };
        // Core produces a copy only for an accepted final of a local input.
        let eligible = case["origin"].is_null() && case["kind"] == "final";
        if !eligible || !wanted(&author, &message) {
            assert!(expected.is_null(), "{name}: expected a copy");
            continue;
        }
        let mut recent = Vec::new();
        for line in case["history"].as_array().unwrap() {
            notices::remember(&mut recent, line.as_str().unwrap());
        }
        let request = case["request"].as_str().unwrap();
        let routine = case["routine"] == true;
        let export = copy(&GroupCopy {
            input: fixture["input"].as_str().unwrap(),
            request,
            author,
            message,
            lang: notices::language_for(Some(request), true, &recent),
            audience: Audience {
                scrub_paths: case["scrub_paths"] == true,
            },
            routine,
            footer: (case["footer"] == true).then_some(&footer),
            goals: routine.then(|| fixture["goals"].as_str().unwrap()),
        });
        let identity: serde_json::Map<String, Value> = [
            ("provider", &export.identity.provider),
            ("model", &export.identity.model),
            ("layer", &export.identity.layer),
            ("identitySource", &export.identity.identity_source),
        ]
        .into_iter()
        .filter_map(|(key, value)| value.clone().map(|value| (key.to_owned(), json!(value))))
        .collect();
        let actual = json!({
            "parent": {
                "remote_id": export.parent.remote_id.to_string(),
                "label": export.parent.label,
                "timer_source_id": export.parent.timer_source_id,
            },
            "id": export.id.to_string(),
            "text": export.text,
            "kind": export.notice.then_some("notice"),
            "source": export.source,
            "identity": identity,
        });
        assert_eq!(&actual, expected, "{name}");
    }
}

#[test]
fn pinning_and_roles() {
    assert!(group_mirror(true, true));
    assert!(!group_mirror(false, true) && !group_mirror(true, false));
    let author = LocalAuthor {
        role: "v1_agent",
        source: Some(CONNECTED_ASSISTANT_SOURCE),
        group_mirror: true,
        ..LocalAuthor::default()
    };
    assert!(is_connected_assistant(&author));
    assert_eq!(excerpt(" a \n b "), "a b");
}
