use super::*;
use serde_json::{json, Value};
use std::path::Path;

const FIXTURE: &str =
    include_str!("../../../../../checks/tests/contracts/whatsapp/v1/exchange.json");

#[test]
fn schema_matches_rust() {
    let schema = format!(
        "{}\n",
        serde_json::to_string_pretty(&schemars::schema_for!(EnvelopeV1)).unwrap()
    );
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("schema/whatsapp-transport-v1.json");
    if std::env::var_os("ORKESTR_GENERATE_WHATSAPP_SCHEMA").is_some() {
        std::fs::write(&path, &schema).unwrap();
    }
    assert_eq!(std::fs::read_to_string(path).unwrap(), schema);
}

#[test]
fn exchange_round_trips_all_envelopes() {
    let fixture: Vec<Value> = serde_json::from_str(FIXTURE).unwrap();
    let mut envelopes = Vec::new();
    for wire in fixture {
        let envelope: EnvelopeV1 = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(&envelope).unwrap(), wire);
        let mut wrong_version = wire;
        wrong_version["schema_version"] = json!(2);
        assert!(serde_json::from_value::<EnvelopeV1>(wrong_version).is_err());
        envelopes.push(envelope);
    }
    let [EnvelopeV1::Session {
        session_epoch: epoch,
        ..
    }, EnvelopeV1::InboundEvent {
        event_id,
        scope,
        session_epoch,
        sequence,
        provider_message_id,
        change: InboundChange::Message { attachments, .. },
        ..
    }, replay, EnvelopeV1::InboundEvent {
        event_id: edit_id,
        sequence: edit_sequence,
        provider_message_id: edit_target,
        ..
    }, EnvelopeV1::Send {
        send_id,
        attempt_id,
        sequence: send_sequence,
        action:
            SendAction::Message {
                attachment: outgoing,
                quoted_provider_message_id,
                ..
            },
        ..
    }, EnvelopeV1::Receipt {
        send_id: received_send,
        attempt_id: received_attempt,
        result: Receipt::Accepted { .. },
        ..
    }, EnvelopeV1::Failure {
        failed:
            FailedOperation::Send {
                send_id: failed_send,
                dispatch: DispatchState::Unknown,
                ..
            },
        ..
    }, ..] = envelopes.as_slice()
    else {
        panic!("unexpected exchange")
    };
    assert_eq!(epoch, session_epoch);
    assert_eq!(replay, &envelopes[1]);
    assert_ne!(event_id, edit_id);
    assert_eq!(provider_message_id, edit_target);
    assert_eq!(sequence.as_str(), "9007199254740992");
    assert_eq!(edit_sequence.as_str(), "9007199254740993");
    assert_eq!(send_sequence.as_str(), "1");
    assert_eq!(scope.chat_kind, ChatKind::Group);
    assert_eq!(
        quoted_provider_message_id.as_ref(),
        Some(provider_message_id)
    );
    assert_eq!((send_id, attempt_id), (received_send, received_attempt));
    assert_ne!(send_id, failed_send);
    assert_eq!(attachments.first(), outgoing.as_ref());
    assert_eq!(attachments[0].size_bytes.as_str(), "14");
    assert_eq!(
        attachments[0].sha256.as_str(),
        "969a94d0653dcc33e9986033f35671af95e634a0ced99d09e502727e50df58e4"
    );
    assert_eq!(attachments[1].size_bytes.as_str(), "68");
    assert_eq!(
        attachments[1].sha256.as_str(),
        "431ced6916a2a21a156e38701afe55bbd7f88969fbbfc56d7fe099d47f265460"
    );
}

#[test]
fn rejects_bad_scope_shape_and_noncanonical_wire_fields() {
    let fixture: Vec<Value> = serde_json::from_str(FIXTURE).unwrap();
    let bad_fields = [
        (&["sequence"][..], json!(9007199254740992_u64)),
        (&["sequence"], json!("01")),
        (&["sequence"], json!("12345678901234567890")),
        (
            &["change", "attachments", "0", "sha256"],
            json!("not-a-checksum"),
        ),
        (&["change", "attachments", "0", "size_bytes"], json!("-5")),
        (&["scope", "account_id"], json!("empty\n")),
        (&["scope", "unknown"], json!(true)),
    ];
    for (path, replacement) in bad_fields {
        let mut wire = fixture[1].clone();
        let pointer = format!("/{}", path.join("/"));
        if let Some(value) = wire.pointer_mut(&pointer) {
            *value = replacement;
        } else {
            wire["scope"]["unknown"] = replacement;
        }
        assert!(
            serde_json::from_value::<EnvelopeV1>(wire).is_err(),
            "{pointer}"
        );
    }
}

#[test]
fn rejects_unknown_fields_on_empty_tagged_variants() {
    fn assert_rejected<T: serde::de::DeserializeOwned + std::fmt::Debug>(wire: &Value) {
        let error = T::deserialize(wire).expect_err("accepted unexpected field");
        assert!(
            error.to_string().contains("unknown field `unexpected`"),
            "{error}"
        );
    }

    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../../checks/tests/contracts/whatsapp/v1/unknown-fields.json"
    ))
    .unwrap();
    assert_rejected::<Quote>(&fixture["Quote"]);
    assert_rejected::<InboundChange>(&fixture["InboundChange"]);
    assert_rejected::<Receipt>(&fixture["Receipt"]);
    assert_rejected::<FailedOperation>(&fixture["FailedOperation"]);
}
