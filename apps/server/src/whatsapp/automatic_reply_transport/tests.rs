use super::*;
use orkestr_v2_contracts::agent_attachment_marker;
use orkestr_v2_contracts::whatsapp_transport::{Attachment, SendAction};
use orkestr_v2_store_sqlite::whatsapp_egress::FileCustody;
use serde_json::Value;
use sha2::{Digest, Sha256};

#[test]
fn send_and_media_frames_follow_frozen_exchange() {
    let fixture: Vec<Value> = serde_json::from_str(include_str!(
        "../../../../../checks/tests/contracts/whatsapp/v1/exchange.json"
    ))
    .unwrap();
    let mut sends = 0;
    for value in fixture.iter().filter(|value| value["kind"] == "send") {
        let EnvelopeV1::Send {
            scope,
            session_epoch,
            send_id,
            attempt_id,
            sequence,
            action,
            ..
        } = serde_json::from_value(value.clone()).unwrap()
        else {
            panic!("frozen send");
        };
        let row = Dispatch {
            scope: store_scope(&scope),
            sender_epoch: number(&session_epoch).unwrap(),
            send_id: send_id.into(),
            attempt_id: attempt_id.into(),
            sequence: number(&sequence).unwrap(),
            action_json: serde_json::to_string(&action).unwrap(),
        };
        let rebuilt = wire_send(&row).unwrap();
        assert_eq!(&serde_json::to_value(&rebuilt).unwrap(), value);
        let bytes = frame(&rebuilt, &[]).unwrap();
        let json_len = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
        assert_eq!(&bytes[4..8], &[0; 4]);
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes[8..8 + json_len]).unwrap(),
            *value
        );
        assert_eq!(bytes.len(), 8 + json_len);
        if matches!(
            action,
            SendAction::Message {
                attachment: Some(_),
                ..
            }
        ) {
            sends += 1;
        }
    }
    assert!(sends > 0);
    let media = b"fixture";
    let response = serde_json::json!({"kind":"response","id":"c39dbcb1-ebc4-4328-80e9-b46fdd02480f",
        "ok":true,"value":"file:fixture"});
    let bytes = frame(&response, media).unwrap();
    let json_len = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
    assert_eq!(
        u32::from_be_bytes(bytes[4..8].try_into().unwrap()) as usize,
        media.len()
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes[8..8 + json_len]).unwrap(),
        response
    );
    assert_eq!(&bytes[8 + json_len..], media);
}

#[test]
fn strict_provider_ack_and_attachment_request_decode() {
    use orkestr_v2_contracts::whatsapp_transport::ProviderAckObservation;
    let mut value = serde_json::json!({
        "kind":"provider_ack", "account_id":"fixture", "chat_id":"123@g.us", "session_epoch":"7",
        "provider_message_id":"true_123@g.us_TEST", "observed_at_ms":"1797600000000", "ack":3
    });
    let parsed = serde_json::from_value::<ProviderAckObservation>(value.clone()).unwrap();
    assert_eq!(parsed.ack, 3);
    value["body"] = serde_json::json!("unneeded");
    assert!(serde_json::from_value::<ProviderAckObservation>(value).is_err());
    let request = serde_json::json!({
        "kind":"request","id":"c39dbcb1-ebc4-4328-80e9-b46fdd02480f","method":"read_attachment",
        "value":{
            "scope":{"binding_id":"fixture","account_id":"fixture","chat_id":"123@g.us","chat_kind":"group"},
            "session_epoch":"7","attempt_id":"attempt:fixture",
            "attachment":{
                "attachment_id":"doc","content_ref":"file","filename":"fixture.txt",
                "media_type":"text/plain","media_kind":"document","size_bytes":"7","sha256":"a".repeat(64)
            }
        }
    });
    assert!(serde_json::from_value::<AttachmentReadRequest>(request).is_ok());
}

#[test]
fn markers_and_custody_preserve_exact_scoped_bytes() {
    let uuid = Uuid::new_v4();
    let attachment_id = Uuid::new_v4();
    let first = agent_attachment_marker(uuid, attachment_id, "fixture.txt");
    let text = format!("Grüße\n{first}\n📎\n{first}");
    let (rendered, markers) = reply_files::markers(&text).unwrap();
    assert_eq!(rendered, "Grüße\n📎\n");
    assert_eq!(markers, vec![(uuid, attachment_id)]);
    let root = std::env::temp_dir().join(format!("whatsapp-egress-files-{}", Uuid::new_v4()));
    std::fs::create_dir_all(root.join(uuid.to_string())).unwrap();
    let bytes = b"fixture";
    let digest = format!("{:x}", Sha256::digest(bytes));
    let mut file = FileCustody {
        source_reference_id: attachment_id.to_string(),
        object_key: format!("{uuid}/{digest}.txt"),
        content_ref: "file:fixture".into(),
        byte_length: bytes.len() as i64,
        sha256: digest.clone(),
    };
    let attachment = Attachment {
        attachment_id: wire_id(&file.source_reference_id).unwrap(),
        content_ref: wire_id(&file.content_ref).unwrap(),
        filename: "fixture.txt".into(),
        media_type: "text/plain".into(),
        media_kind: orkestr_v2_contracts::whatsapp_transport::MediaKind::Document,
        size_bytes: decimal(file.byte_length).unwrap(),
        sha256: digest.try_into().unwrap(),
    };
    let path = root.join(&file.object_key);
    std::fs::write(&path, bytes).unwrap();
    assert_eq!(
        reply_files::verified_export(&root, &file, &attachment, true).unwrap(),
        bytes
    );
    std::fs::write(&path, b"changed").unwrap();
    assert_eq!(
        reply_files::verified_export(&root, &file, &attachment, false),
        Err(RuntimeStoreError::Fenced)
    );
    file.object_key = format!("../{}", file.object_key);
    assert_eq!(
        reply_files::verified_export(&root, &file, &attachment, false),
        Err(RuntimeStoreError::Fenced)
    );
    std::fs::remove_dir_all(root).unwrap();
}
