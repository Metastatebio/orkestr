use super::*;
use serde_json::{json, Value};

const ADAPTER: &str =
    include_str!("../../../../../../tests/contracts/whatsapp/v1/egress/reply_files.json");
const RELAY: &str =
    include_str!("../../../../../../tests/contracts/whatsapp/v1/egress/relay_reply_files.json");

/// The fixture's scripted Core: manifests by ID and the delivery copies.
struct Scripted<'a> {
    case: &'a Value,
    calls: Vec<String>,
}

impl Staging for Scripted<'_> {
    async fn manifest(&mut self, manifest: &str) -> Result<Option<AttachmentManifest>> {
        self.calls.push(manifest.to_owned());
        match &self.case["manifests"][manifest] {
            Value::Null => Ok(None),
            Value::String(kind) if kind == "not_found" => Ok(None),
            Value::String(kind) if kind == "transient" => Err(RuntimeStoreError::Unavailable),
            value => Ok(Some(serde_json::from_value(value.clone()).unwrap())),
        }
    }

    async fn exported(&mut self, file: &AttachmentReference) -> bool {
        self.case["exports"].as_array().unwrap().iter().any(|copy| {
            copy["reference_id"] == file.reference_id.to_string() && copy["valid"] == true
        })
    }
}

#[tokio::test]
async fn matches_the_pinned_adapter_reply_file_step() {
    let fixture: Value = serde_json::from_str(ADAPTER).unwrap();
    let conversation = ConversationId(fixture["conversation"].as_str().unwrap().parse().unwrap());
    let cases = fixture["cases"].as_array().unwrap();
    assert!(cases.len() >= 40);
    for case in cases {
        let name = &case["name"];
        let expect = &case["expect"];
        let text = case["text"].as_str().unwrap();
        let (split_text, found) = split(text);
        let found: Vec<Value> = found
            .iter()
            .map(|m| json!([m.manifest, m.reference, m.name]))
            .collect();
        assert_eq!(
            json!({"text": split_text, "found": found}),
            expect["split"],
            "split {name}"
        );
        let policy = FilePolicy {
            enabled: case["enabled"].as_bool().unwrap(),
            attachments: case["attachments"].as_bool().unwrap(),
            tables: false,
        };
        let mut staging = Scripted {
            case,
            calls: Vec::new(),
        };
        let result = prepare(text, &conversation, policy, &mut staging).await;
        let actual = match result {
            Ok(prepared) => json!({
                "raised": false,
                "text": prepared.text,
                "attachments": prepared.files.iter().map(|file| json!({
                    "id": file.reference.reference_id.to_string(),
                    "filename": file.reference.filename,
                    "mimetype": file.mimetype,
                    "size": file.reference.byte_length,
                    "sha256": file.reference.sha256,
                })).collect::<Vec<_>>(),
            }),
            Err(_) => json!({"raised": true}),
        };
        assert_eq!(actual["raised"], expect["raised"], "raised {name}");
        if actual["raised"] == false {
            assert_eq!(
                actual["text"].as_str().unwrap().as_bytes(),
                expect["text"].as_str().unwrap().as_bytes(),
                "text {name}"
            );
            assert_eq!(actual["attachments"], expect["attachments"], "files {name}");
        }
        assert_eq!(json!(staging.calls), expect["calls"], "reads {name}");
    }
}

/// The relay loop over Core evidence: each file is sent until confirmed or
/// [`relay_skip`] names it; a missing copy is named at once. Like the relay,
/// a failed attempt ends the poll and the line is attempted once.
fn relay_polls(case: &Value) -> Vec<Value> {
    let attachments = case["attachments"].as_array().unwrap();
    let snapshots: Vec<&str> = case["snapshots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| id.as_str().unwrap())
        .collect();
    let mut scripts: std::collections::HashMap<String, Vec<String>> = case["sends"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(role, steps)| {
            let steps = steps.as_array().unwrap().iter().rev();
            (
                role.clone(),
                steps.map(|s| s.as_str().unwrap().to_owned()).collect(),
            )
        })
        .collect();
    let mut step = |role: &str| {
        scripts
            .get_mut(role)
            .and_then(Vec::pop)
            .unwrap_or_else(|| "ok".into())
    };
    let line = |attachment: &Value, reason: &str| {
        let id = attachment["id"].as_str().unwrap();
        let output = not_sent_output(
            &format!("send-{id}"),
            attachment["filename"].as_str(),
            reason,
        );
        json!({"role": format!("not-sent:{id}"), "text": output.parts[0]})
    };
    let mut done = vec![false; attachments.len()];
    let mut attempts = vec![0u32; attachments.len()];
    let mut polls = Vec::new();
    for _ in 0..case["polls"].as_u64().unwrap() {
        let mut sends = Vec::new();
        let mut error = Value::Null;
        for (index, attachment) in attachments.iter().enumerate() {
            if case["mediaRoot"] == false || done[index] {
                continue;
            }
            let id = attachment["id"].as_str().unwrap();
            if !snapshots.contains(&id) {
                let size = attachment["size"].as_u64().unwrap_or(0);
                done[index] = true;
                step(&format!("not-sent:{id}"));
                sends.push(line(
                    attachment,
                    relay_skip(FileEvidence::Missing { size }).unwrap(),
                ));
                continue;
            }
            sends.push(json!({"role": format!("file:{id}"), "file": format!("{id}.bin")}));
            let outcome = step(&format!("file:{id}"));
            if outcome == "ok" {
                assert_eq!(relay_skip(FileEvidence::Sent), None);
                done[index] = true;
                continue;
            }
            attempts[index] += 1;
            if let Some(reason) = relay_skip(FileEvidence::Failed {
                attempts: attempts[index],
            }) {
                done[index] = true;
                step(&format!("not-sent:{id}"));
                sends.push(line(attachment, reason));
                continue;
            }
            error = json!(if outcome == "throw" {
                "transport failed"
            } else {
                "group_reply_unconfirmed"
            });
            break;
        }
        polls.push(json!({"sends": sends, "error": error}));
    }
    polls
}

#[test]
fn matches_the_pinned_relay_reply_file_ladder() {
    let fixture: Value = serde_json::from_str(RELAY).unwrap();
    assert_eq!(fixture["maxBytes"], MAX_BYTES);
    assert_eq!(
        fixture["notSentExample"],
        not_sent_line("file", UNAVAILABLE)
    );
    let cases = fixture["cases"].as_array().unwrap();
    assert!(cases.len() >= 18);
    for case in cases {
        assert_eq!(
            relay_polls(case),
            case["expect"].as_array().unwrap().clone(),
            "{}",
            case["name"]
        );
    }
}

#[test]
fn the_size_limit_counts_the_svg_archive() {
    let file = |filename: &str, byte_length| AttachmentReference {
        reference_id: Uuid::from_u128(1),
        message_id: None,
        filename: filename.into(),
        media_type: "application/octet-stream".into(),
        byte_length,
        sha256: "a".repeat(64),
        state: AttachmentState::Available,
    };
    assert!(descriptor(Some(&file("a.bin", MAX_BYTES))).is_ok());
    assert_eq!(
        descriptor(Some(&file("a.svg", MAX_BYTES))).unwrap_err(),
        TOO_LARGE
    );
    let largest = MAX_BYTES - (98 + 2 * "a.svg".len() as u64);
    assert!(descriptor(Some(&file("a.svg", largest))).is_ok());
    assert!(descriptor(Some(&file("a.svg", largest + 1))).is_err());
}

#[test]
fn not_sent_output_is_plain_and_keyed_by_the_file_send() {
    let output = not_sent_output("send-1", Some("a\r\nb.pdf"), SEND_FAILED);
    assert_eq!(output.kind.id, "reply_files_not_sent");
    assert_eq!(
        output.parts,
        vec!["Not sent on WhatsApp: a b.pdf (could not be sent). It is in the Orkestr app."]
    );
    assert_eq!(output.export_id, not_sent_identity("send-1"));
    assert_ne!(output.export_id, not_sent_identity("send-2"));
    assert!(output.document.is_none() && output.quote.is_none());
    assert_eq!(relay_skip(FileEvidence::Uncertain), None);
    assert_eq!(relay_skip(FileEvidence::Refused), Some(SEND_FAILED));
    assert_eq!(relay_skip(FileEvidence::Failed { attempts: 2 }), None);
}

#[test]
fn a_document_counts_into_the_size_and_the_places() {
    let file = |name: &str, byte_length| AttachmentReference {
        reference_id: Uuid::from_u128(1),
        message_id: None,
        filename: name.into(),
        media_type: "application/zip".into(),
        byte_length,
        sha256: "a".repeat(64),
        state: AttachmentState::Available,
    };
    let quarter = MAX_BYTES / 4;
    let files: Vec<_> = ["a", "b", "c", "d"].map(|name| file(name, quarter)).into();
    let mut output = not_sent_output("send", None, SEND_FAILED);
    output.parts = vec!["text".into()];
    assert_eq!(fit(&output, &files), (output.clone(), files.clone()));
    output.document = Some(crate::whatsapp::egress::producer::Document {
        filename: "reply.md".into(),
        text: "x".into(),
    });
    let (fitted, kept) = fit(&output, &files);
    assert_eq!(kept, files[..3]);
    assert_eq!(fitted.parts, ["text", &not_sent_line("d", TOO_LARGE)]);
}

#[test]
fn a_marker_inside_a_line_becomes_its_file_name() {
    let id = "6a0e0c1a-0000-4000-8000-000000000001";
    let marker = format!("[orkestr-attachment manifest={id} reference={id}");
    for (text, expected) in [
        ("plain [text]\n".to_owned(), "plain [text]\n"),
        (
            format!("- 07:00 See {marker} name=\"a b.pdf\"] now\n- 08:00 x"),
            "- 07:00 See a b.pdf now\n- 08:00 x",
        ),
        (
            format!("{marker}] and {}…\nend", &marker[..40]),
            "file and file\nend",
        ),
    ] {
        assert_eq!(name_inline_markers(&text), expected);
    }
}
