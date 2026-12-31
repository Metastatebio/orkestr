//! The goals footer line under a final: `goals_footer.compose` of the
//! adapter, from the ledger's goals summary.
//!
//! `Goal <n>: <title> · +<k> goal(s) · Open: <t> task(s) · <d> decision(s)`,
//! each part only when it is non-zero, the title one line of at most 55
//! characters after the caller's text scrub, the line at most 180 characters.
//! The routine footer setting decides whether an output carries it; see
//! [`super::sources::Binding::goals_line`].

use super::commands::compact;
use orkestr_v2_contracts::ledger::whatsapp_goals::WhatsappGoalsFooter;
use serde::Deserialize;

/// `TITLE_CHARS`.
pub const TITLE_CHARS: usize = 55;
/// `MAX_FOOTER_CHARS`.
pub const MAX_FOOTER_CHARS: usize = 180;

/// The summary fields the line reads (the adapter's `summary` document).
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct GoalsSummary {
    pub main_goal: Option<MainGoal>,
    pub extra_goals: u64,
    pub open_tasks: u64,
    pub open_decisions: u64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct MainGoal {
    pub n: u64,
    pub title: String,
}

impl From<&WhatsappGoalsFooter> for GoalsSummary {
    fn from(footer: &WhatsappGoalsFooter) -> Self {
        Self {
            main_goal: footer.main_goal.as_ref().map(|goal| MainGoal {
                n: u64::from(goal.n),
                title: goal.title.clone(),
            }),
            extra_goals: footer.extra_goals as u64,
            open_tasks: footer.open_tasks,
            open_decisions: footer.open_decisions as u64,
        }
    }
}

/// `goals_footer.compose`; empty when every part is zero or blank.
/// `rewrite` is the export scrub applied to the title.
pub fn compose(summary: &GoalsSummary, rewrite: &dyn Fn(&str) -> String) -> String {
    let mut parts = Vec::new();
    if let Some(main) = &summary.main_goal {
        let title = compact(&main.title, TITLE_CHARS, rewrite);
        if !title.is_empty() {
            parts.push(format!("Goal {}: {title}", main.n));
        }
    }
    if summary.extra_goals != 0 {
        let plural = if summary.extra_goals == 1 { "" } else { "s" };
        parts.push(format!("+{} goal{plural}", summary.extra_goals));
    }
    let mut opened = Vec::new();
    for (count, singular, plural) in [
        (summary.open_tasks, "task", "tasks"),
        (summary.open_decisions, "decision", "decisions"),
    ] {
        if count != 0 {
            opened.push(format!(
                "{count} {}",
                if count == 1 { singular } else { plural }
            ));
        }
    }
    if !opened.is_empty() {
        parts.push(format!("Open: {}", opened.join(" · ")));
    }
    parts.join(" · ").chars().take(MAX_FOOTER_CHARS).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::whatsapp::egress::adapter_exports::{scrub, Audience};
    use serde_json::Value;

    const FIXTURE: &str = include_str!(
        "../../../../../../checks/tests/contracts/whatsapp/v1/egress/goals_footer.json"
    );

    /// Every line the adapter's composer produced, byte for byte, with the
    /// ledger scrub of an owner-only and of a shared chat.
    #[test]
    fn compose_matches_the_adapter_byte_for_byte() {
        let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
        assert_eq!(fixture["title_chars"], TITLE_CHARS);
        assert_eq!(fixture["max_footer_chars"], MAX_FOOTER_CHARS);
        let cases = fixture["cases"].as_array().unwrap();
        assert!(cases.len() >= 40, "{}", cases.len());
        for case in cases {
            let summary: GoalsSummary = serde_json::from_value(case["summary"].clone()).unwrap();
            let audience = Audience {
                scrub_paths: case["scrub_paths"].as_bool().unwrap(),
            };
            let line = compose(&summary, &|text: &str| scrub(text, audience));
            assert_eq!(
                line.as_bytes(),
                case["line"].as_str().unwrap().as_bytes(),
                "{} scrub_paths={}",
                case["name"],
                audience.scrub_paths
            );
        }
    }

    #[test]
    fn core_footer_maps_to_the_summary_fields() {
        let footer = WhatsappGoalsFooter {
            main_goal: Some(
                orkestr_v2_contracts::ledger::whatsapp_goals::WhatsappMainGoal {
                    n: 2,
                    title: "Hire".into(),
                    progress_text: Some("1 of 3".into()),
                },
            ),
            extra_goals: 0,
            open_decisions: 2,
            decision_refs: vec!["R-1".into(), "R-2".into()],
            open_tasks: 0,
        };
        assert_eq!(
            compose(&GoalsSummary::from(&footer), &|text: &str| text.to_owned()),
            "Goal 2: Hire · Open: 2 decisions"
        );
    }
}
