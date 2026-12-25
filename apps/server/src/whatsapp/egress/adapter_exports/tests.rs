use super::*;
use serde_json::Value;

fn fixture() -> Value {
    serde_json::from_str(include_str!(
        "../../../../../../tests/contracts/whatsapp/v1/egress/adapter_exports.json"
    ))
    .unwrap()
}

fn s(value: &Value) -> Option<&str> {
    value.as_str()
}

fn audience(case: &Value) -> (Audience, bool) {
    let audience = &case["audience"];
    (
        Audience {
            scrub_paths: audience["scrub_paths"].as_bool().unwrap(),
        },
        audience["routine"].as_bool().unwrap(),
    )
}

fn identity_json(identity: &ExportIdentity) -> Value {
    let mut map = serde_json::Map::new();
    for (key, value) in [
        ("provider", &identity.provider),
        ("model", &identity.model),
        (
            "observedReasoningEffort",
            &identity.observed_reasoning_effort,
        ),
        ("layer", &identity.layer),
        ("identitySource", &identity.identity_source),
    ] {
        if let Some(value) = value {
            map.insert(key.to_owned(), Value::String(value.clone()));
        }
    }
    Value::Object(map)
}

fn agent(value: &Value) -> ExportIdentity {
    ExportIdentity {
        provider: value["provider"].as_str().map(str::to_owned),
        model: value["model"].as_str().map(str::to_owned),
        ..ExportIdentity::default()
    }
}

fn assert_export(name: &str, actual: &PseudoExport, expected: &Value) {
    let parent = &expected["parent"];
    assert_eq!(actual.id.to_string(), expected["id"], "{name}: id");
    assert_eq!(
        actual.parent.remote_id.to_string(),
        parent["remote_id"],
        "{name}: parent"
    );
    assert_eq!(
        actual.parent.public_message_id(),
        parent["public_message_id"],
        "{name}"
    );
    assert_eq!(
        actual.parent.label.as_bytes(),
        parent["label"].as_str().unwrap().as_bytes(),
        "{name}: label"
    );
    assert_eq!(
        actual.parent.timer_source_id, parent["timer_source_id"],
        "{name}: source id"
    );
    assert_eq!(
        actual.parent.post_author.as_deref(),
        s(&parent["post_author"]),
        "{name}: author"
    );
    assert_eq!(
        actual.text.as_bytes(),
        expected["text"].as_str().unwrap().as_bytes(),
        "{name}: text\n{}\n---\n{}",
        actual.text,
        expected["text"]
    );
    assert_eq!(actual.notice, expected["kind"] == "notice", "{name}: kind");
    assert_eq!(actual.source, expected["source"], "{name}: source");
    assert_eq!(
        identity_json(&actual.identity),
        expected["identity"],
        "{name}: identity"
    );
}

fn needs_you(value: &Value) -> NeedsYouFooter {
    NeedsYouFooter {
        text: value["text"].as_str().map(str::to_owned),
        work: value["work"].as_str().map(str::to_owned),
    }
}

#[test]
fn posts_match_the_pinned_adapter() {
    let fixture = fixture();
    let goals = fixture["goals_line"].as_str();
    for (index, case) in fixture["posts"].as_array().unwrap().iter().enumerate() {
        let (audience, routine) = audience(case);
        let post = &case["post"];
        let footer = post["needs_you_footer"]
            .as_object()
            .filter(|footer| footer.get("text").is_some_and(Value::is_string))
            .map(|_| needs_you(&post["needs_you_footer"]));
        let record = Post {
            id: post["id"].as_str().unwrap().parse().unwrap(),
            author: post["author"].as_str().unwrap(),
            label: post["label"].as_str(),
            text: post["text"].as_str().unwrap(),
            provider: post["provider"].as_str(),
            model: post["model"].as_str(),
            reasoning_effort: post["reasoning_effort"].as_str(),
            request_key: post["request_key"].as_str(),
            include_needs_you_footer: post["include_needs_you_footer"] == true,
            needs_you_footer: footer.as_ref(),
            thread_work: post["thread_work"].as_str(),
        };
        let exports = case["exports"].as_array().unwrap();
        assert_eq!(exports.len(), 1);
        assert_export(
            &format!("post {index}"),
            &super::post(&record, audience, routine, goals),
            &exports[0],
        );
    }
}

#[test]
fn digests_match_the_pinned_adapter() {
    let fixture = fixture();
    let goals = fixture["goals_line"].as_str();
    for (index, case) in fixture["digests"].as_array().unwrap().iter().enumerate() {
        let (audience, routine) = audience(case);
        let digest = &case["digest"];
        let export = super::digest(
            digest["id"].as_str().unwrap(),
            digest["rendered"].as_str(),
            audience,
            routine,
            goals,
            agent(&case["identity"]),
        )
        .unwrap();
        assert_export(&format!("digest {index}"), &export, &case["exports"][0]);
    }
}

#[test]
fn web_outputs_match_the_pinned_adapter() {
    let fixture = fixture();
    let goals = fixture["goals_line"].as_str();
    let footer = needs_you(&fixture["needs_you"]);
    for (index, case) in fixture["web"].as_array().unwrap().iter().enumerate() {
        let (audience, routine) = audience(case);
        let raw = case["raw"].as_str().unwrap();
        let attachments = case["attachments"].as_bool().unwrap();
        let text = web_text(raw, attachments);
        assert_eq!(text, case["web_text"], "web {index}: web_text");
        assert_eq!(web_excerpt(&text), case["excerpt"], "web {index}: excerpt");
        let message_id = case["message_id"].as_str().unwrap();
        let watch = Watch {
            message_id: message_id.to_owned(),
            excerpt: web_excerpt(&text),
            thread_name: None,
            thread_ask: false,
            internal_context: false,
        };
        let exports = case["exports"].as_array().unwrap();
        let mirror = web_mirror(
            message_id,
            &text,
            audience,
            agent(&serde_json::json!({"provider": "codex", "model": "gpt-6.1-sol"})),
        );
        assert_export(&format!("web {index} mirror"), &mirror, &exports[0]);
        let progress_text = format!(
            "Halfway there. {}",
            raw.chars().take(40).collect::<String>()
        );
        let progress = web_progress(
            &watch,
            "payload-1",
            &progress_text,
            audience,
            agent(&serde_json::json!({"provider": "codex"})),
        );
        assert_export(&format!("web {index} progress"), &progress, &exports[1]);
        let answer_text = format!("Answer to: {}", raw.chars().take(80).collect::<String>());
        let answer = web_answer(
            &watch,
            &answer_text,
            attachments.then_some(&footer),
            audience,
            routine,
            goals,
            agent(&serde_json::json!({"model": "gpt-6.1-sol"})),
        );
        assert_export(&format!("web {index} answer"), &answer, &exports[2]);
    }
}

#[test]
fn thread_ask_and_task_updates_match_the_pinned_adapter() {
    let fixture = fixture();
    let goals = fixture["goals_line"].as_str();
    for (index, case) in fixture["thread_asks"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
    {
        let message_id = case["message_id"].as_str().unwrap();
        let (watch, audience, answer) = match case["target_name"].as_str() {
            Some(name) => (
                Watch::thread_ask(message_id, name),
                Audience { scrub_paths: false },
                "The other thread answered.".to_owned(),
            ),
            None => (
                Watch {
                    message_id: message_id.to_owned(),
                    excerpt: case["internal_excerpt"].as_str().unwrap().to_owned(),
                    thread_name: None,
                    thread_ask: false,
                    internal_context: true,
                },
                Audience { scrub_paths: true },
                format!("Internal answer {}", fixture["paths"].as_str().unwrap()),
            ),
        };
        let progress_text = if watch.internal_context {
            "Internal progress."
        } else {
            "Progress from the other thread."
        };
        let exports = case["exports"].as_array().unwrap();
        let progress = web_progress(
            &watch,
            if watch.internal_context {
                "payload-3"
            } else {
                "payload-2"
            },
            progress_text,
            audience,
            ExportIdentity::default(),
        );
        assert_export(
            &format!("thread ask {index} progress"),
            &progress,
            &exports[0],
        );
        let answer = web_answer(
            &watch,
            &answer,
            None,
            audience,
            true,
            goals,
            ExportIdentity::default(),
        );
        assert_export(&format!("thread ask {index} answer"), &answer, &exports[1]);
    }
}
