use super::*;
use serde_json::{json, Value};

const ADAPTER: &str =
    include_str!("../../../../../../checks/tests/contracts/whatsapp/v1/egress/reply_files.json");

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
    let mut output = Output {
        kind: crate::whatsapp::egress::kinds::kind("reply_files_not_sent").unwrap(),
        export_id: Uuid::from_u128(1),
        parts: vec!["text".into()],
        quote: None,
        document: None,
    };
    assert_eq!(fit(&output, &files), (output.clone(), files.clone()));
    output.document = Some(crate::whatsapp::egress::producer::Document {
        filename: "reply.md".into(),
        text: "x".into(),
    });
    let (fitted, kept) = fit(&output, &files);
    assert_eq!(kept, files[..3]);
    assert_eq!(fitted.parts, ["text", &not_sent_line("d", TOO_LARGE)]);
}
