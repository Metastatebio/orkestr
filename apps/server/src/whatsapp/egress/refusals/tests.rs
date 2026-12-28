use super::*;
use orkestr_v2_contracts::whatsapp_transport::ingress::RefusalReason;

fn settings() -> RelaySettings {
    RelaySettings {
        reply_prefix: "assistant:".into(),
        limit: relay::DEFAULT_REPLY_CHARS,
        append_debug_footer: true,
        footer_suppressed: false,
    }
}

#[test]
fn input_age_limit_accepts_only_numbers_from_one_minute() {
    for (env, ms) in [
        (None, DEFAULT_MAX_AGE_MS),
        (Some(""), DEFAULT_MAX_AGE_MS),
        (Some("0"), DEFAULT_MAX_AGE_MS),
        (Some("59999"), DEFAULT_MAX_AGE_MS),
        (Some("60000"), 60_000.0),
        (Some(" 60000 "), 60_000.0),
        (Some("0x1d4c0"), 120_000.0),
        (Some("6e4"), 60_000.0),
        (Some("1e9"), 1_000_000_000.0),
        (Some("abc"), DEFAULT_MAX_AGE_MS),
        (Some("Infinity"), DEFAULT_MAX_AGE_MS),
        (Some("-60000"), DEFAULT_MAX_AGE_MS),
        (Some("120000.5"), 120_000.5),
        (Some("\t90000\n"), 90_000.0),
        (Some("0b1111010100110000000"), 502_144.0),
    ] {
        assert_eq!(max_age_ms(env), ms, "{env:?}");
    }
}

#[test]
fn definite_refusals_close_at_any_age() {
    for status in [400, 404, 409, 410, 413, 422, 451, 499] {
        for age in [Some(0.0), Some(86_400_000.0), None] {
            assert_eq!(
                forward(status, "input_scope", age, DEFAULT_MAX_AGE_MS),
                Forward::Refused("input_scope".into()),
                "{status} {age:?}"
            );
        }
    }
}

#[test]
fn transient_failures_retry_until_the_input_expires() {
    for status in [0, 401, 403, 408, 425, 429, 500, 502, 503] {
        let decide = |age| forward(status, "input_scope", age, DEFAULT_MAX_AGE_MS);
        for age in [Some(0.0), Some(DEFAULT_MAX_AGE_MS), None] {
            assert_eq!(decide(age), Forward::Retry, "{status} {age:?}");
        }
        let shown = match status {
            0 => "unavailable".to_owned(),
            status => status.to_string(),
        };
        assert_eq!(
            decide(Some(DEFAULT_MAX_AGE_MS + 1.0)),
            Forward::Refused(format!("remote_runtime_input_expired:{shown}"))
        );
    }
    let limit = max_age_ms(Some("60000"));
    assert_eq!(forward(503, "x", Some(60_000.0), limit), Forward::Retry);
    assert_eq!(
        forward(503, "x", Some(90_001.0), limit),
        Forward::Refused("remote_runtime_input_expired:503".into())
    );
}

#[test]
fn only_plain_codes_are_shown_as_the_reason() {
    let longest = "a".repeat(120);
    for code in ["remote_runtime_request_failed:503", "A-Z_09:-", &longest] {
        assert_eq!(reason(code), code);
    }
    let too_long = "a".repeat(121);
    for message in [
        "",
        "Bad request",
        &too_long,
        "\u{17f}_long_s",
        "tab\there",
        "line\nbreak",
        "\u{fc}n\u{ef}code",
    ] {
        assert_eq!(reason(message), REQUEST_FAILED, "{message:?}");
    }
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
        assert_eq!(super::reason(code), code);
    }
}

#[test]
fn refusal_is_a_prefixed_final_without_footer_or_quote() {
    let output = output(
        "binding-a",
        "provider-a",
        &CoreRefusal::MemberAccessChange.reason(),
        &settings(),
    )
    .unwrap();
    assert_eq!(
        output.parts,
        vec!["assistant: The Rust runtime did not accept this message (member_not_permitted). It was not run.".to_owned()]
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
