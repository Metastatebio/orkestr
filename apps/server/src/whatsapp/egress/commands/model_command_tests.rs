use super::*;

fn option(id: &str, efforts: &[&str]) -> CodexModelOption {
    CodexModelOption {
        id: id.into(),
        efforts: efforts.iter().map(|&e| e.into()).collect(),
    }
}

pub(crate) fn choices() -> Choices {
    Choices {
        provider: ConversationProvider::Codex,
        model: Some("gpt-6.2-sol".into()),
        effort: Some("xhigh".into()),
        codex_default: "gpt-6.2-sol".into(),
        codex: Some(vec![
            option("gpt-6.3-astra", &["low", "medium", "high"]),
            option("gpt-6.2-sol", &["low", "high", "xhigh"]),
            option("gpt-6-sol", &["low", "high"]),
        ]),
        claude: true,
        provider_fixed: true,
        settings_link: Some("https://core.example.test/#conversation/x/settings".into()),
    }
}

fn change(
    provider: ConversationProvider,
    model: Option<&str>,
    effort: Option<&str>,
) -> ModelChange {
    ModelChange {
        provider,
        model: model.map(Into::into),
        effort: effort.map(Into::into),
    }
}

#[test]
fn without_a_name_the_model_and_the_numbered_list_are_shown() {
    for text in ["/model", " /SWITCH  ".trim()] {
        assert_eq!(
            plan(text, &choices()).unwrap_err(),
            "This chat uses gpt-6.2-sol, xhigh.\n\n1. gpt-6.3-astra\n2. gpt-6.2-sol (now)\n\
             3. gpt-6-sol\n4. claude opus\n5. claude sonnet\n6. default (gpt-6.2-sol)\n\n\
             Write /model and the number or the name. An effort can follow.\n\
             A change between Codex and Claude works only in this chat's settings: \
             https://core.example.test/#conversation/x/settings"
        );
    }
    // The reply filter leaves the link alone.
    let list = plan("/model", &choices()).unwrap_err();
    let audience = super::super::adapter_exports::Audience { scrub_paths: true };
    assert_eq!(
        super::super::adapter_exports::scrub_twice(&list, audience),
        list
    );
    let mut fresh = choices();
    (fresh.model, fresh.effort) = (None, None);
    (fresh.provider_fixed, fresh.claude) = (false, false);
    let list = plan("/model", &fresh).unwrap_err();
    assert!(list.starts_with("This chat uses the default model (gpt-6.2-sol).\n"));
    assert!(list.contains("\n4. default (gpt-6.2-sol) (now)\n") && !list.contains("laude"));
}

#[test]
fn a_number_a_name_or_a_part_of_it_picks_the_model() {
    use ConversationProvider::{Claude, Codex};
    let mut open = choices();
    open.provider_fixed = false;
    for (text, model, effort) in [
        ("/model 1", "gpt-6.3-astra", None),
        ("/model astra", "gpt-6.3-astra", None),
        ("/MODEL   Astra\n HIGH", "gpt-6.3-astra", Some("high")),
        ("/switch GPT 6.3 astra", "gpt-6.3-astra", None),
        ("/model gpt-6.3-astra low", "gpt-6.3-astra", Some("low")),
        // The whole name is no part of another one. The effort stays where it exists.
        ("/model gpt-6-sol", "gpt-6-sol", None),
        ("/model 2", "gpt-6.2-sol", Some("xhigh")),
        ("/model high", "gpt-6.2-sol", Some("high")),
        // A family name means its newest model.
        ("/model sol", "gpt-6.2-sol", Some("xhigh")),
        ("/MODEL  Sol low", "gpt-6.2-sol", Some("low")),
    ] {
        let expected = change(Codex, Some(model), effort);
        assert_eq!(plan(text, &choices()), Ok(expected), "{text}");
    }
    assert_eq!(
        plan("/model default low", &choices()),
        Ok(change(Codex, None, Some("low")))
    );
    for text in ["/model opus", "/model claude opus", "/model 4"] {
        assert_eq!(plan(text, &open), Ok(change(Claude, Some("opus"), None)));
    }
}

#[test]
fn what_is_unclear_or_not_allowed_changes_nothing() {
    let refused = |text: &str| plan(text, &choices()).unwrap_err();
    for part in ["gpt-6", "gpt"] {
        let several = refused(&format!("/model {part}"));
        assert!(several.starts_with(&format!(
            "Several models fit \"{part}\".\n\n1. gpt-6.3-astra\n2. gpt-6.2-sol (now)\n"
        )));
        assert!(!several.contains("Claude"), "{several}");
    }
    assert!(refused("/model claude").contains("\n\n4. claude opus\n5. claude sonnet\n\n"));
    assert!(refused("/model codex").contains("\n\n1. gpt-6.3-astra\n"));
    assert!(refused("/model banana").starts_with("No model fits \"banana\".\n\n1. "));
    for part in ["???", "op", "o p"] {
        assert!(refused(&format!("/model {part}")).starts_with("No model fits"));
    }
    // An installation without Claude offers none.
    let mut codex_only = choices();
    (codex_only.claude, codex_only.provider_fixed) = (false, false);
    let refused_there = plan("/model opus", &codex_only).unwrap_err();
    assert!(refused_there.starts_with("No model fits \"opus\"."));
    for number in ["0", "7", "99999999999999999999999"] {
        let text = refused(&format!("/model {number}"));
        assert!(text.starts_with(&format!("There is no number {number}.")));
    }
    for name in ["fable", "claude FABLE high", "fable-5"] {
        let text = refused(&format!("/model {name}"));
        assert_eq!(text, "This model is not allowed here. Nothing was changed.");
    }
    assert_eq!(
        refused("/model astra ultra"),
        "Nothing was changed: gpt-6.3-astra has no effort \"ultra\". It has low, medium, high."
    );
    assert_eq!(
        refused("/model opus"),
        "This chat works with Codex. WhatsApp can't move it to Claude yet. You can do that in \
         this chat's settings: https://core.example.test/#conversation/x/settings"
    );
}

#[test]
fn without_the_catalog_no_number_is_taken() {
    let mut blind = choices();
    blind.codex = None;
    blind.provider_fixed = false;
    for text in ["/model 1", "/model astra"] {
        assert_eq!(plan(text, &blind), Err(CATALOG_MISSING.into()), "{text}");
    }
    assert!(plan("/model", &blind)
        .unwrap_err()
        .contains(CATALOG_MISSING));
    let opus = change(ConversationProvider::Claude, Some("opus"), None);
    assert_eq!(plan("/model opus", &blind), Ok(opus));
}

#[test]
fn the_reply_names_the_model_and_when_it_counts() {
    use ConversationProvider::{Claude, Codex};
    for (change, text) in [
        (
            change(Codex, Some("gpt-6.3-astra"), Some("high")),
            "This chat now uses gpt-6.3-astra, high. It counts from your next message.",
        ),
        (
            change(Claude, Some("opus"), None),
            "This chat now uses claude opus with its default effort. It counts from your next message.",
        ),
        (
            change(Codex, None, Some("low")),
            "This chat now uses the default model (gpt-6.2-sol), low. It counts from your next message.",
        ),
    ] {
        assert_eq!(changed(&change, "gpt-6.2-sol"), text);
    }
}

#[test]
fn a_family_name_takes_its_newest_model() {
    let mut offered = choices();
    let ids = [
        "gpt-6.3-astra",
        "gpt-6.2-astra",
        "gpt-6.9-sol",
        "gpt-6.10-sol",
        "gpt-6-astra",
        "gpt-6.1-terra",
        "gpt-5.6-terra",
        "gpt-6-luna",
        "gpt-7-sol-mini",
        "gpt-5.3-codex",
    ];
    offered.codex = Some(ids.iter().map(|id| option(id, &["low", "high"])).collect());
    for (text, model, effort) in [
        ("/MODEL  astra high", "gpt-6.3-astra", Some("high")),
        ("/model Astra", "gpt-6.3-astra", None),
        ("/model sol", "gpt-6.10-sol", None),
        ("/model terra low", "gpt-6.1-terra", Some("low")),
        ("/model luna", "gpt-6-luna", None),
    ] {
        let expected = change(ConversationProvider::Codex, Some(model), effort);
        assert_eq!(plan(text, &offered), Ok(expected), "{text}");
    }
    // A provider, a version or a part of a name is no family.
    for part in ["codex", "gpt-6", "6.1", "ast"] {
        let asked = plan(&format!("/model {part}"), &offered).unwrap_err();
        assert!(asked.starts_with("Several models fit"), "{asked}");
    }
}
