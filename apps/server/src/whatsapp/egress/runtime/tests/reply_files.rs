//! 2026-12-25: no file of an answer reached any chat after the switch. The
//! stored egress policy has no word on files, and Core read that as "no".
use super::host_results::deep;
use super::queued::receive;
use super::*;
use crate::message_attachments::{export, ExportDir};
use orkestr_v2_contracts::{
    agent_attachment_marker, AttachmentBundle, AttachmentContent, AttachmentImportRequest,
    AttachmentManifest, AttachmentReference, AttachmentReferenceMapping, AttachmentState,
    ConversationId, OwnerId, AGENT_ATTACHMENT_REQUEST_PREFIX,
};
use sha2::{Digest, Sha256};

/// Store `files` like the agent upload does, with their delivery copies, and
/// return the marker lines for the answer.
async fn attach(
    h: &Harness,
    owner: &OwnerId,
    conversation: &ConversationId,
    files: &[(&str, &str, Vec<u8>)],
) -> String {
    let source: Vec<AttachmentReference> = files
        .iter()
        .map(|(filename, media_type, bytes)| AttachmentReference {
            reference_id: Uuid::new_v4(),
            message_id: None,
            filename: (*filename).into(),
            media_type: (*media_type).into(),
            byte_length: bytes.len() as u64,
            sha256: format!("{:x}", Sha256::digest(bytes)),
            state: AttachmentState::Available,
        })
        .collect();
    let target: Vec<AttachmentReference> = source
        .iter()
        .map(|reference| AttachmentReference {
            reference_id: Uuid::new_v4(),
            ..reference.clone()
        })
        .collect();
    let manifest =
        |conversation: &ConversationId, references: &[AttachmentReference]| AttachmentManifest {
            schema_version: 1,
            manifest_id: Uuid::new_v4(),
            owner_id: owner.clone(),
            conversation_id: conversation.clone(),
            references: references.to_vec(),
        };
    let request = AttachmentImportRequest {
        request_key: format!("{AGENT_ATTACHMENT_REQUEST_PREFIX}{}", Uuid::new_v4()),
        source: AttachmentBundle {
            manifest: manifest(&ConversationId(Uuid::new_v4()), &source),
            contents: source
                .iter()
                .zip(files)
                .map(|(reference, (_, _, bytes))| AttachmentContent {
                    reference_id: reference.reference_id,
                    bytes: bytes.clone(),
                })
                .collect(),
        },
        target_manifest: manifest(conversation, &target),
        mapping: source
            .iter()
            .zip(&target)
            .map(|(source, target)| AttachmentReferenceMapping {
                source_reference_id: source.reference_id,
                target_reference_id: target.reference_id,
            })
            .collect(),
    };
    h.store
        .import_attachment_bundle_authenticated(&h.token, owner, conversation, &request)
        .await
        .unwrap();
    let copies = ExportDir {
        dir: h.pki.path("exports"),
        gid: None,
    };
    let mut markers = Vec::new();
    for (reference, (filename, media_type, bytes)) in target.iter().zip(files) {
        let digest = &reference.sha256;
        export(&copies, conversation, digest, media_type, filename, bytes).unwrap();
        markers.push(agent_attachment_marker(
            request.target_manifest.manifest_id,
            reference.reference_id,
            filename,
        ));
    }
    markers.join("\n")
}

/// Ask Core for the bytes of a file send, as the leaf does before it sends.
async fn read_file(leaf: &mut Leaf, send: &Value) -> Vec<u8> {
    let request = serde_json::to_vec(&json!({
        "kind": "request", "id": Uuid::new_v4().to_string(), "method": "read_attachment",
        "value": {
            "scope": send["scope"], "session_epoch": send["session_epoch"],
            "attempt_id": send["attempt_id"], "attachment": send["action"]["attachment"],
        }
    }))
    .unwrap();
    leaf.write_u32(request.len() as u32).await.unwrap();
    leaf.write_u32(0).await.unwrap();
    leaf.write_all(&request).await.unwrap();
    leaf.flush().await.unwrap();
    let mut control = vec![0; leaf.read_u32().await.unwrap() as usize];
    let mut bytes = vec![0; leaf.read_u32().await.unwrap() as usize];
    leaf.read_exact(&mut control).await.unwrap();
    leaf.read_exact(&mut bytes).await.unwrap();
    let control: Value = serde_json::from_slice(&control).unwrap();
    assert_eq!(control["ok"], true, "{control}");
    assert_eq!(
        control["value"],
        send["action"]["attachment"]["content_ref"]
    );
    bytes
}

/// The policy is the one the switch enrolls in production. The files follow
/// the answer's text in order, and the leaf gets their exact bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_files_of_an_answer_reach_the_chat() {
    let h = Harness::with_manifest_policy(true).await;
    let route = h.start().await;
    wait_authority(&route).await;
    receive(&h, "files-event-1", "Please send me the report.").await;
    let deep = deep(&h).await;
    let files = [
        (
            "Prüfbericht für Größe R18.pdf",
            "application/pdf",
            "document",
            vec![7; 3 * 1024 * 1024],
        ),
        ("report.zip", "application/zip", "document", vec![8; 2_000]),
        ("chart 1.png", "image/png", "image", vec![9; 1_000]),
    ];
    let stored = files
        .clone()
        .map(|(filename, media_type, _, bytes)| (filename, media_type, bytes));
    let markers = attach(&h, &deep.owner, &deep.conversation, &stored).await;
    deep.answer(&format!("Here is the report.\n{markers}"))
        .await;

    let (mut leaf, _) = h.connect().await;
    let answer = loop {
        let send = next_send(&mut leaf).await;
        report(
            &mut leaf,
            accepted(&send, send["send_id"].as_str().unwrap()),
        )
        .await;
        let text = send["action"]["text"].as_str().unwrap();
        if text.contains("Here is the report.") {
            break text.to_owned();
        }
    };
    assert!(!answer.contains("Not sent on WhatsApp"), "{answer}");
    assert!(!answer.contains("orkestr-attachment"), "{answer}");
    for (filename, media_type, kind, bytes) in files {
        let send = next_send(&mut leaf).await;
        let file = &send["action"]["attachment"];
        assert_eq!(file["filename"], filename);
        assert_eq!(file["media_type"], media_type);
        assert_eq!(file["media_kind"], kind);
        assert!(read_file(&mut leaf, &send).await == bytes, "{filename}");
        report(
            &mut leaf,
            accepted(&send, send["send_id"].as_str().unwrap()),
        )
        .await;
    }
    route.shutdown().await;
}
