use super::*;
use orkestr_v2_contracts::whatsapp_transport::ingress::RefusalReason;
use serde_json::Value;

const FIXTURE: &str =
    include_str!("../../../../../../tests/contracts/whatsapp/v1/egress/relay_refusals.json");

fn settings() -> RelaySettings {
    RelaySettings {
        reply_prefix: "otcanclaw:".into(),
        limit: relay::DEFAULT_REPLY_CHARS,
        append_debug_footer: true,
        footer_suppressed: false,
    }
}

#[test]
fn forward_decisions_match_the_pinned_relay() {
    let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
    for case in fixture["max_age"].as_array().unwrap() {
        assert_eq!(
            max_age_ms(case["env"].as_str()),
            case["ms"].as_f64().unwrap(),
            "{case}"
        );
    }
    let cases = fixture["forward"].as_array().unwrap();
    assert!(cases.len() > 2000);
    let mut failures = Vec::new();
    for case in cases {
        let status = case["status"].as_u64().unwrap_or(0) as u16;
        let max_age = max_age_ms(case.get("env").and_then(Value::as_str));
        let got = forward(
            status,
            case["message"].as_str().unwrap(),
            case["age_ms"].as_f64(),
            max_age,
        );
        let outcome = &case["outcome"];
        let want = match outcome.get("reason") {
            Some(reason) => {
                let reason = reason.as_str().unwrap();
                assert_eq!(text(reason), outcome["text"].as_str().unwrap());
                Forward::Refused(reason.to_owned())
            }
            None => Forward::Retry,
        };
        if got != want {
            failures.push(format!("{case}: got {got:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn core_refusal_points_answer_the_adapter_codes() {
    let refusal = |reason, expects_media, attachments_enabled| IngressRefusal {
        sequence: 1,
        provider_message_id: "provider".into(),
        reason,
        expects_media,
        attachments_enabled,
    };
    let reason = |r: &IngressRefusal| CoreRefusal::from_receipt(r).map(CoreRefusal::reason);
    assert_eq!(
        reason(&refusal(RefusalReason::MemberAccessChange, false, true)).as_deref(),
        Some("member_not_permitted")
    );
    assert_eq!(
        reason(&refusal(RefusalReason::GrantChanged, false, true)).as_deref(),
        Some("participant_not_allowed")
    );
    assert_eq!(
        reason(&refusal(RefusalReason::UnsupportedInput, false, true)).as_deref(),
        Some("invalid_text")
    );
    assert_eq!(
        reason(&refusal(RefusalReason::UnsupportedInput, false, false)).as_deref(),
        Some("text_only_pilot")
    );
    assert_eq!(
        reason(&refusal(RefusalReason::UnsupportedInput, true, true)),
        None
    );
    assert_eq!(
        reason(&refusal(RefusalReason::MutationTarget, false, true)),
        None
    );
    assert_eq!(
        CoreRefusal::UnknownSender.reason(),
        "participant_not_allowed"
    );
    assert_eq!(CoreRefusal::AttachmentsOff.reason(), "text_only_binding");
    for point in [
        CoreRefusal::UnknownSender,
        CoreRefusal::RevokedSender,
        CoreRefusal::MemberAccessChange,
        CoreRefusal::AttachmentsOff,
        CoreRefusal::InvalidText {
            attachments_enabled: false,
        },
    ] {
        let (status, code) = point.adapter_error();
        assert!(definite(status), "{point:?}");
        assert_eq!(reason_of(code), code);
    }
}

fn reason_of(code: &str) -> &str {
    super::reason(code)
}

#[test]
fn refusal_is_a_prefixed_final_without_footer_or_quote() {
    let output = observed_output(
        "binding-a",
        "provider-a",
        CoreRefusal::MemberAccessChange,
        &settings(),
    )
    .unwrap();
    assert_eq!(
        output.parts,
        vec!["otcanclaw: The Rust runtime did not accept this message (member_not_permitted). It was not run.".to_owned()]
    );
    assert_eq!(output.kind.id, "relay_input_refusal");
    assert!(output.quote.is_none());
    assert_eq!(
        output.export_id,
        identity::uuid5(identity::NOTICE, "remote-refusal:binding-a:provider-a")
    );
    let again = output_for_reason("participant_not_allowed");
    assert_ne!(again.export_id, uuid::Uuid::nil());
}

fn output_for_reason(reason: &str) -> Output {
    output("binding-a", "provider-b", reason, &settings()).unwrap()
}
