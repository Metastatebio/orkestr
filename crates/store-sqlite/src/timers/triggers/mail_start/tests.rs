use super::*;

fn filter(from: Option<&str>, subject: &[&str]) -> MailFilter {
    MailFilter {
        account: "Synthetic".into(),
        from: from.map(str::to_owned),
        subject: subject.iter().map(|word| (*word).to_owned()).collect(),
        since_ms: 0,
    }
}

fn mail(from: &str, subject: &str, at: i64) -> AlertEvent {
    AlertEvent {
        source: "inbox:Synthetic".into(),
        name: "message".into(),
        event_id: "message".into(),
        severity: Severity::Info,
        action_item: false,
        case_id: None,
        title: subject.into(),
        what: Some(from.into()),
        impact: None,
        action: None,
        link: None,
        occurred_at: Some(at),
        first_seen: None,
        chat: None,
        name_only: false,
    }
}

#[test]
fn a_filter_fits_by_account_address_domain_and_every_subject_word() {
    let fits = |filter: &MailFilter, from: &str| filter.fits(&mail(from, "Your Loan Offer", 100));
    let by_domain = filter(Some("bank.example"), &[]);
    for from in ["Bank <info@bank.example>", "info@mail.bank.example"] {
        assert!(fits(&by_domain, from), "{from}");
    }
    // A name that looks like an address, and a domain that only ends alike.
    for from in [
        "info@bank.example <x@other.example>",
        "x@notbank.example",
        "bank.example",
    ] {
        assert!(!fits(&by_domain, from), "{from}");
    }
    let by_address = filter(Some("info@bank.example"), &["loan", "offer"]);
    assert!(fits(&by_address, "Bank <INFO@bank.example>"));
    assert!(!fits(&by_address, "Bank <other@bank.example>"));
    assert!(!fits(&filter(None, &["loan", "refused"]), "x@y.example"));
    let mut other = mail("info@bank.example", "Your Loan Offer", 100);
    other.source = "inbox:Another".into();
    assert!(!by_domain.fits(&other));
    // Without the time of arrival it can be an old mail.
    let mut undated = mail("info@bank.example", "Your Loan Offer", 100);
    undated.occurred_at = None;
    assert!(!by_domain.fits(&undated));
    // Sent by the mailbox itself.
    let mut own = mail("Me <Me@bank.example>", "Your Loan Offer", 100);
    own.link = Some("https://mail.example.test/?authuser=me%40bank.example#all/1".into());
    assert!(!by_domain.fits(&own));
    own.what = Some("some.me@bank.example".into());
    assert!(by_domain.fits(&own));
}

#[test]
fn a_filter_for_every_mail_is_refused_and_a_change_starts_anew() {
    for mut bad in [
        filter(None, &[]),
        filter(None, &["a"]),
        filter(Some("example"), &[]),
        filter(Some("@bank.example"), &[]),
        filter(Some("two words.example"), &[]),
    ] {
        assert_eq!(bad.normalize(None, 5), Err(HistoryError::Invalid));
    }
    let mut first = filter(Some(" Info@Bank.example "), &[]);
    first.since_ms = 1;
    first.normalize(None, 100).unwrap();
    assert_eq!(first.from.as_deref(), Some("info@bank.example"));
    assert_eq!(first.since_ms, 100);
    let mut same = filter(Some("info@bank.example"), &[]);
    same.normalize(Some(&first), 200).unwrap();
    assert_eq!(same, first);
    let mut changed = filter(Some("bank.example"), &[]);
    changed.normalize(Some(&first), 200).unwrap();
    assert_eq!(changed.since_ms, 200);
    let before = mail("info@bank.example", "Offer", 199);
    assert!(first.fits(&before) && !changed.fits(&before));
}

/// What the version before mail starts reads: it ignores unknown fields.
#[test]
fn going_back_keeps_the_rest_of_the_timer_and_starts_on_no_mail() {
    #[derive(serde::Deserialize)]
    struct Before {
        sources: Vec<String>,
        min_interval_s: u32,
    }
    let stored = serde_json::to_string(&TriggerConfig {
        sources: vec![TriggerSource::Email, TriggerSource::Other],
        min_interval_s: 600,
        mail: Some(filter(Some("bank.example"), &[])),
        other: Default::default(),
    })
    .unwrap();
    let before: Before = serde_json::from_str(&stored).unwrap();
    assert_eq!(before.sources, ["email", "other"]);
    assert_eq!(before.min_interval_s, 600);
    // And this version reads what a newer one adds.
    let newer = stored.replacen('{', "{\"later\":1,", 1);
    let mut read = serde_json::from_str::<TriggerConfig>(&newer).unwrap();
    assert!(read.mail.is_some());
    assert_eq!(read.other.keys().collect::<Vec<_>>(), ["later"]);
    // Only the unknown field is carried on; the mail filter can be taken away.
    read.mail = None;
    let kept = serde_json::to_value(&read).unwrap();
    assert_eq!(kept["later"], 1);
    assert!(kept.get("mail").is_none());
}
