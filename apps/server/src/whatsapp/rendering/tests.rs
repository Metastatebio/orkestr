use super::*;
use orkestr_v2_contracts::ConversationId;
use serde_json::{json, Value};

fn fixture() -> Value {
    serde_json::from_str(include_str!(
        "../../../../../checks/tests/contracts/whatsapp/v1/rendering-baseline.json"
    ))
    .unwrap()
}

fn destination(group: Option<u64>) -> Destination {
    let (chat, kind, audience, debug) = match group {
        Some(0) => ("owner-fixture@g.us", ChatKind::Group, Audience::Owner, true),
        Some(1) => (
            "shared-fixture@g.us",
            ChatKind::Group,
            Audience::Participants,
            true,
        ),
        Some(2) => (
            "quiet-fixture@g.us",
            ChatKind::Group,
            Audience::Owner,
            false,
        ),
        None => (
            "direct-fixture@c.us",
            ChatKind::Direct,
            Audience::Owner,
            true,
        ),
        _ => panic!("missing synthetic binding"),
    };
    Destination {
        scope: Scope {
            binding_id: "binding-fixture".to_owned().try_into().unwrap(),
            account_id: "account-fixture".to_owned().try_into().unwrap(),
            chat_id: chat.to_owned().try_into().unwrap(),
            chat_kind: kind,
        },
        audience,
        owner_only_verified: audience == Audience::Owner,
        debug_footer_enabled: debug,
        tenant_isolated: false,
    }
}

fn settings() -> ConversationSettings {
    let mut settings = ConversationSettings::defaults(ConversationId(uuid::Uuid::new_v4()));
    settings.revision = 42;
    settings
}

fn debug(fixture: &Value, queue_depth: u64) -> DebugFooter {
    DebugFooter {
        configured: ConfiguredAgent::default(),
        codex: ProviderQuota {
            weekly: QuotaWindow {
                remaining_pct: fixture["quota"]["codex"]["weeklyRemainingPct"].as_f64(),
                ..Default::default()
            },
            ..Default::default()
        },
        claude: ProviderQuota {
            five_hour: QuotaWindow {
                remaining_pct: fixture["quota"]["claude"]["fiveHourRemainingPct"].as_f64(),
                resets_at_ms: Some(5_400_000),
                ..Default::default()
            },
            weekly: QuotaWindow {
                remaining_pct: fixture["quota"]["claude"]["weeklyRemainingPct"].as_f64(),
                ..Default::default()
            },
            ..Default::default()
        },
        now_ms: 0,
        queue_depth,
        load_pct: 25,
        process_cpu_pct: 0,
    }
}

fn ledger(ledger: &Value) -> WhatsappLedgerFooter {
    WhatsappLedgerFooter {
        text: ledger["text"].as_str().unwrap().into(),
        work: ledger["work"].as_str().map(str::to_owned),
        items: serde_json::from_value(ledger["items"].clone()).unwrap(),
    }
}

fn all_work_enabled() -> WorkNoticeSettings {
    WorkNoticeSettings {
        relay_enabled: true,
        binding_enabled: true,
        owner_only_verified: true,
        progress_updates: true,
        deep_heartbeat: true,
    }
}

fn started() -> WorkNotice<'static> {
    WorkNotice::Started {
        title: "Sample verification",
    }
}

fn assert_delivery(outcome: RenderOutcome, row: &Value, items: Value) {
    let actual = serde_json::to_value(outcome).unwrap();
    assert_eq!(actual["outcome"], "deliver", "{}", row["name"]);
    assert_eq!(
        actual["scope"]["chat_id"], row["recipient"],
        "{}",
        row["name"]
    );
    assert_eq!(actual["audience"], row["audience"], "{}", row["name"]);
    assert_eq!(
        actual["text"].as_str().unwrap().as_bytes(),
        row["text"].as_str().unwrap().as_bytes(),
        "{}",
        row["name"]
    );
    assert_eq!(actual["needs_you"], items, "{}", row["name"]);
}

#[test]
fn whatsapp_rendering_matches_group_and_operator_bytes_and_audience() {
    let fixture = fixture();
    let adapter = &fixture["adapter"];
    let mut goal_summary = adapter["goal_summary"].clone();
    goal_summary["decision_refs"] = json!([]);
    let goals = serde_json::from_value(goal_summary).unwrap();
    let routine_ledger = ledger(&adapter["ledger_footer"]);
    let path_ledger = ledger(&adapter["path_ledger_footer"]);
    let path_goals = serde_json::from_value(adapter["path_goal_summary"].clone()).unwrap();
    for row in fixture["group"].as_array().unwrap() {
        let mut settings = settings();
        let path_footer = row["path_footer"] == true;
        settings.goal_footer = Some(path_footer || row["input"] == "routine");
        let mut destination = destination(row["group"].as_u64());
        destination.tenant_isolated = row["isolated"] == true;
        if let Some(verified) = row["owner_only_verified"].as_bool() {
            destination.owner_only_verified = verified;
        }
        let (message, items) = if row["work_notice"] == true {
            (
                Message::Work {
                    notice: started(),
                    visibility: all_work_enabled(),
                },
                json!([]),
            )
        } else if row["system_notice"] == true {
            (
                Message::System(adapter["system"].as_str().unwrap()),
                json!([]),
            )
        } else if let Some(post_label) = row["coordinator_post"]["label"].as_str() {
            (
                Message::Final {
                    text: adapter["coordinator_body"].as_str().unwrap(),
                    agent: ObservedAgent {
                        coordinator: true,
                        observed_on_post: row["coordinator_post"]["verified"] == true,
                        post_label: Some(post_label),
                        ..Default::default()
                    },
                    binding_goal_footer: false,
                    ledger: None,
                    goals: None,
                },
                json!([]),
            )
        } else {
            let (ledger, goals) = if path_footer {
                (&path_ledger, &path_goals)
            } else {
                (&routine_ledger, &goals)
            };
            (
                Message::Final {
                    text: adapter["body"].as_str().unwrap(),
                    agent: ObservedAgent {
                        provider: Some("codex"),
                        model: Some("fixture-model"),
                        effort: Some("high"),
                        ..Default::default()
                    },
                    binding_goal_footer: false,
                    ledger: Some(ledger),
                    goals: Some(goals),
                },
                adapter["ledger_footer"]["items"].clone(),
            )
        };
        assert_delivery(
            render(destination, &settings, message, &debug(&fixture, 1)),
            row,
            items,
        );
    }
    for row in fixture["operator"].as_array().unwrap() {
        let input = if row["stacked"] == true {
            "operator_stacked"
        } else {
            "operator_body"
        };
        let outcome = render(
            destination(row["group"].as_u64()),
            &settings(),
            Message::Operator(fixture[input].as_str().unwrap()),
            &debug(&fixture, 0),
        );
        assert_delivery(outcome, row, json!([]));
    }
}

#[test]
fn whatsapp_rendering_rewrites_decorated_final_body_paths() {
    let fixture = fixture();
    let paths = &fixture["adapter"]["final_body_paths"];
    let mut settings = settings();
    settings.reply_footer = paths["reply_footer"].as_str().map(str::to_owned);
    for row in paths["cases"].as_array().unwrap() {
        let mut destination = destination(row["group"].as_u64());
        destination.owner_only_verified = row["owner_only_verified"].as_bool().unwrap();
        destination.debug_footer_enabled = false;
        let outcome = render(
            destination,
            &settings,
            Message::Final {
                text: paths["body"].as_str().unwrap(),
                agent: ObservedAgent::default(),
                binding_goal_footer: false,
                ledger: None,
                goals: None,
            },
            &DebugFooter::default(),
        );
        assert_delivery(outcome, row, json!([]));
    }
}

#[test]
fn whatsapp_rendering_enforces_routine_and_work_visibility() {
    let fixture = fixture();
    let adapter = &fixture["adapter"];
    let ledger = ledger(&fixture["adapter"]["ledger_footer"]);
    let mut goal_summary = adapter["goal_summary"].clone();
    goal_summary["decision_refs"] = json!([]);
    let goals = serde_json::from_value(goal_summary).unwrap();
    for row in adapter["routine_settings"].as_array().unwrap() {
        let mut settings = settings();
        settings.goal_footer = row["shared_override"].as_bool();
        let actual = render(
            destination(Some(2)),
            &settings,
            Message::Final {
                text: adapter["body"].as_str().unwrap(),
                agent: ObservedAgent::default(),
                binding_goal_footer: row["binding_default"].as_bool().unwrap(),
                ledger: Some(&ledger),
                goals: Some(&goals),
            },
            &DebugFooter::default(),
        );
        let expected = adapter[row["expected"].as_str().unwrap()].as_str().unwrap();
        assert!(
            matches!(actual, RenderOutcome::Deliver { text, needs_you, .. }
            if text.as_bytes() == expected.as_bytes() && needs_you.len() == 1),
            "{}",
            row["name"]
        );
    }
    for row in adapter["work_audience"].as_array().unwrap() {
        let no_participants = row["participants"].as_array().unwrap().is_empty();
        let actual = render(
            destination(Some(if no_participants { 0 } else { 1 })),
            &settings(),
            Message::Work {
                notice: started(),
                visibility: WorkNoticeSettings {
                    relay_enabled: row["relay_enabled"].as_bool().unwrap(),
                    binding_enabled: row["enabled"].as_bool().unwrap(),
                    owner_only_verified: row["owner_only_verified"].as_bool().unwrap(),
                    progress_updates: row["progress_updates"].as_bool().unwrap(),
                    deep_heartbeat: row["deep_heartbeat"].as_bool().unwrap(),
                },
            },
            &debug(&fixture, 1),
        );
        assert_eq!(
            matches!(actual, RenderOutcome::Deliver { .. }),
            row["eligible"].as_bool().unwrap(),
            "{}",
            row["name"]
        );
        if row["eligible"] == false {
            assert!(matches!(
                actual,
                RenderOutcome::Silent {
                    receipt: RenderReceipt {
                        reason: SilentReason::WorkNoticeDisabled,
                        ..
                    }
                }
            ));
        }
    }
}

#[test]
fn whatsapp_rendering_silent_receipt_precedes_decoration_for_every_audience() {
    let fixture = fixture();
    let ledger = ledger(&fixture["adapter"]["ledger_footer"]);
    for row in fixture["no_reply"].as_array().unwrap() {
        let mut settings = settings();
        settings.honor_no_reply = row["honor_no_reply"].as_bool().unwrap();
        settings.reply_prefix = row["reply_prefix"].as_str().map(str::to_owned);
        settings.reply_footer = row["reply_footer"].as_str().map(str::to_owned);
        let mut destination = destination(row["group"].as_u64());
        let mut expected = row["render"].clone();
        let is_silent = expected["outcome"] == "silent";
        if !is_silent {
            expected["scope"] = serde_json::to_value(&destination.scope).unwrap();
            destination.debug_footer_enabled = false;
        }
        let actual = render(
            destination,
            &settings,
            Message::Final {
                text: row["input"].as_str().unwrap(),
                agent: ObservedAgent::default(),
                binding_goal_footer: is_silent,
                ledger: is_silent.then_some(&ledger),
                goals: None,
            },
            &DebugFooter::default(),
        );
        assert_eq!(
            serde_json::to_value(actual).unwrap(),
            expected,
            "{}",
            row["name"]
        );
    }
}

/// A relay fixture text: a literal, a list of parts, or `{"repeat": spec, "times": n}`.
fn expand(spec: &Value) -> String {
    match spec {
        Value::String(text) => text.clone(),
        Value::Array(items) => items.iter().map(expand).collect(),
        Value::Object(rule) => {
            expand(&rule["repeat"]).repeat(rule["times"].as_u64().unwrap() as usize)
        }
        other => panic!("bad text spec {other}"),
    }
}

/// Every footer-strip case of the relay fixture (the pinned
/// `stripWhatsAppDebugFooter`) through each render path that strips.
#[test]
fn whatsapp_rendering_strips_debug_footers_like_the_relay() {
    let relay: Value = serde_json::from_str(include_str!(
        "../../../../../checks/tests/contracts/whatsapp/v1/egress/relay.json"
    ))
    .unwrap();
    let fixture = fixture();
    let footer = debug(&fixture, 0);
    let notice_footer = footer.block(None);
    let delivered = |outcome: RenderOutcome| match outcome {
        RenderOutcome::Deliver { text, .. } => Some(text),
        RenderOutcome::Silent {
            receipt:
                RenderReceipt {
                    reason: SilentReason::Empty,
                    ..
                },
        } => None,
        other => panic!("unexpected outcome {other:?}"),
    };
    let mut checked = 0;
    for case in relay["cases"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|case| case["fn"] == "strip")
    {
        let name = &case["name"];
        let text = expand(&case["text"]);
        let stripped = case["expect"].as_str().expect("short strip result");
        let kept = (!trim_js(stripped).is_empty()).then(|| stripped.to_owned());
        let mut quiet = destination(Some(0));
        quiet.debug_footer_enabled = false;
        let system = render(quiet, &settings(), Message::System(&text), &footer);
        assert_eq!(delivered(system), kept, "system {name}");

        let mut quiet = destination(Some(0));
        quiet.debug_footer_enabled = false;
        let final_text = render(
            quiet,
            &settings(),
            Message::Final {
                text: &text,
                agent: ObservedAgent::default(),
                binding_goal_footer: false,
                ledger: None,
                goals: None,
            },
            &footer,
        );
        // Core's reply settings run first and treat Rust whitespace as blank.
        let expected = if text.trim().is_empty() {
            None
        } else {
            kept.clone()
        };
        assert_eq!(delivered(final_text), expected, "final {name}");

        let operator = render(
            destination(Some(0)),
            &settings(),
            Message::Operator(&text),
            &footer,
        );
        let expected =
            (!trim_js(&text).is_empty()).then(|| format!("{stripped}\n\n{notice_footer}"));
        assert_eq!(delivered(operator), expected, "operator {name}");
        checked += 1;
    }
    assert!(checked >= 80, "{checked} strip cases");
}

#[test]
fn only_an_update_falls_back_to_the_chat_configuration_and_no_line_shows_a_question_mark() {
    let line = |agent: ObservedAgent<'_>, configured: ConfiguredAgent, delivery| {
        let footer = DebugFooter {
            configured,
            ..DebugFooter::default()
        };
        let block = footer.block(Some((agent, delivery)));
        block.lines().next().unwrap().to_owned()
    };
    let configured = |model: Option<&str>| ConfiguredAgent {
        provider: Some("codex".into()),
        model: model.map(str::to_owned),
        effort: Some("high".into()),
    };
    let run = |provider, model, effort| ObservedAgent {
        provider: Some(provider),
        model,
        effort,
        deep_run: true,
        ..ObservedAgent::default()
    };
    let unreported = Some("unreported");
    for (agent, configured, expected) in [
        // The run's own facts win, and an unreported effort stays out.
        (
            run("codex", Some("gpt-run"), Some("low")),
            configured(Some("gpt-chat")),
            "codex gpt-run/low",
        ),
        (
            run("codex", Some("gpt-run"), None),
            configured(Some("gpt-chat")),
            "codex gpt-run",
        ),
        // Not known yet: the chat's configured model and effort.
        (
            run("codex", unreported, None),
            configured(Some("gpt-chat")),
            "codex gpt-chat/high",
        ),
        // Neither is known: the provider alone.
        (run("codex", unreported, None), configured(None), "codex"),
        (
            run("codex", unreported, None),
            ConfiguredAgent::default(),
            "codex",
        ),
        // Another provider's run, a Fast reply or a digest: not the configured model.
        (
            run("claude", unreported, None),
            configured(Some("gpt-chat")),
            "claude",
        ),
        (
            ObservedAgent {
                deep_run: false,
                ..run("codex", unreported, None)
            },
            configured(Some("gpt-chat")),
            "codex",
        ),
    ] {
        assert_eq!(
            line(agent, configured, FooterDelivery::Update),
            format!("🤖 {expected} · Agent · msg:*update*")
        );
    }
    // The chat may have changed its model during the run: a final whose run
    // named none does not credit the chat's current one.
    for (model, expected) in [(unreported, "codex"), (Some("gpt-run"), "codex gpt-run")] {
        assert_eq!(
            line(
                run("codex", model, None),
                configured(Some("gpt-changed")),
                FooterDelivery::Final
            ),
            format!("🤖 {expected} · Agent · msg:*final*")
        );
    }
}
