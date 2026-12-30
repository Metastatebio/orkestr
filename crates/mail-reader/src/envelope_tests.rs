use super::*;

const RAW: &[u8] = b"From: \"LinkedIn\" <Jobs-NoReply@LinkedIn.com>\r\n\
Subject: =?UTF-8?Q?Alex,_your_application_was_sent_to_Acme?=\r\n\
Date: Tue, 20 Oct 2026 09:00:00 +0000\r\n\
Message-ID: <a1@linkedin.com>\r\n\
List-Unsubscribe: <https://www.linkedin.com/unsub>\r\n\r\n\
View: https://www.linkedin.com/comm/jobs/view/4012345678/?trk=x.\r\n";

#[test]
fn envelope_fields_are_normalised() {
    let e = parse(RAW);
    assert_eq!(e.message_ref, message_ref("<a1@linkedin.com>"));
    assert_eq!(e.message_ref.len(), 24);
    assert_eq!(e.date_ms, Some(1_792_486_800_000));
    assert_eq!(e.from_name, "LinkedIn");
    assert_eq!(e.from_addr, "jobs-noreply@linkedin.com");
    assert_eq!(e.sender_domain, "linkedin.com");
    assert_eq!(e.subject, "Alex, your application was sent to Acme");
    assert_eq!(
        e.links,
        vec!["https://www.linkedin.com/comm/jobs/view/4012345678/?trk=x"]
    );
    assert!(e.list_unsubscribe);
}

#[test]
fn missing_message_id_distinguishes_body_and_recipient_but_ignores_local_flags() {
    let a = parse(b"From: a@example.com\r\nSubject: s\r\nDate: x\r\n\r\nbody");
    let b = parse(b"From: a@example.com\r\nSubject: s\r\nDate: x\r\n\r\nother body");
    assert_ne!(a.message_ref, b.message_ref);
    assert_eq!(a.date_ms, None);
    let to_a =
        parse(b"From: a@example.com\r\nTo: one@example.org\r\nSubject: s\r\nDate: x\r\n\r\nbody");
    let to_b =
        parse(b"From: a@example.com\r\nTo: two@example.org\r\nSubject: s\r\nDate: x\r\n\r\nbody");
    assert_ne!(to_a.message_ref, to_b.message_ref);
    let flagged = parse(b"X-Mozilla-Status: 0001\r\nFrom: a@example.com\r\nTo: one@example.org\r\nSubject: s\r\nDate: x\r\n\r\nbody");
    assert_eq!(to_a.message_ref, flagged.message_ref);
}

#[test]
fn addresses_parse_with_and_without_names() {
    assert_eq!(
        parse_address("Riley Recruiter via LinkedIn <inmail-hit-reply@linkedin.com>"),
        (
            "Riley Recruiter via LinkedIn".into(),
            "inmail-hit-reply@linkedin.com".into()
        )
    );
    assert_eq!(
        parse_address("plain@Example.com"),
        (String::new(), "plain@example.com".into())
    );
}

#[test]
fn recipients_reply_references_and_bulk_markers() {
    let e = parse(b"From: Alex <alex@example.com>\r\nTo: \"Example Agency, Recruiting\" <Projekte@agency-a.example>, b@example.org\r\n\
In-Reply-To: <r2@agency-a.example>\r\nReferences: <r1@agency-a.example> <r2@agency-a.example>\r\n\r\n");
    assert_eq!(
        e.to,
        vec![
            (
                "Example Agency, Recruiting".into(),
                "projekte@agency-a.example".into()
            ),
            (String::new(), "b@example.org".into())
        ]
    );
    assert_eq!(
        e.reply_refs,
        vec![
            message_ref("<r2@agency-a.example>"),
            message_ref("<r1@agency-a.example>")
        ]
    );
    assert!(!e.bulk);
    assert!(parse(b"Precedence: bulk\r\n\r\n").bulk);
    assert!(parse(b"List-Id: <news.example.org>\r\n\r\n").bulk);
    assert!(parse(b"X-Campaign-Id: 42\r\n\r\n").bulk);
}
