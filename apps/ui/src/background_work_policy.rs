//! Which goals of a chat are worked on by themselves, one switch per goal.
use crate::{task_center_client, task_center_controller::TaskCenterAccess};
use dioxus::prelude::*;
use orkestr_v2_contracts::{
    ledger::{
        ContinuousGoalPolicy, GoalPage, GoalStatus, LedgerCommand, LedgerGoal,
        CONTINUOUS_SESSIONS_PER_DAY,
    },
    ConversationId,
};

#[component]
pub fn ContinuousPolicies(conversation: ConversationId, enabled: bool) -> Element {
    let access = use_context::<TaskCenterAccess>();
    let mut refresh = use_signal(|| 0_u64);
    let target = conversation.clone();
    let policies = use_resource(move || {
        let _ = refresh();
        let _ = (access.revision)();
        let _ = (access.ledger.write_revision)();
        let path = format!("/api/v2/task-center/goals?conversation={target}");
        let session = access.session();
        async move {
            let result = task_center_client::get::<GoalPage>(&path).await;
            if !access.current(session) {
                return Err("Sign in again to view goal sessions.".to_owned());
            }
            result.map_err(|error| {
                access
                    .read_error(error)
                    .unwrap_or_else(|| "Sign in again to view goal sessions.".into())
            })
        }
    });
    let read = policies.read();
    rsx! {
        section { class: "background-policies", "aria-label": "Goal sessions",
            h4 { "Goal sessions" }
            p { class: "field-help", "The chat works on its open goals between 07:00 and 22:00, once a day, and up to {CONTINUOUS_SESSIONS_PER_DAY} times while it makes progress." }
            match read.as_ref() {
                None => rsx! { p { role: "status", "Loading goals…" } },
                Some(Err(message)) => rsx! { p { role: "alert", "{message}" } },
                Some(Ok(page)) => rsx! {
                    if !page.goals.iter().any(shown) {
                        p { class: "field-help", "No goal of this chat is worked on." }
                    }
                    for goal in page.goals.iter().filter(|goal| shown(goal)) {
                        GoalSwitch { key: "{goal.id}:{goal.revision}:{goal.continuous.as_ref().map_or(0, |p| p.policy_revision)}",
                            goal: goal.clone(), conversation: conversation.clone(), enabled }
                    }
                },
            }
            button { r#type: "button", onclick: move |_| refresh += 1, "Refresh goal sessions" }
        }
    }
}

fn shown(goal: &LedgerGoal) -> bool {
    goal.continuous.is_some() || goal.state.status == GoalStatus::Active
}

#[component]
fn GoalSwitch(goal: LedgerGoal, conversation: ConversationId, enabled: bool) -> Element {
    let access = use_context::<TaskCenterAccess>();
    let key = format!("continuous:{}", goal.id);
    let busy = access.ledger.busy.read().contains(&key);
    let policy = goal.continuous.as_ref();
    let on = policy.is_some_and(|policy| policy.max_wakes > 0);
    let send = policy.map(|policy| ContinuousGoalPolicy {
        goal_id: goal.id,
        task_id: policy.task_id,
        expected_goal_revision: goal.revision,
        expected_policy_revision: policy.policy_revision,
        max_wakes: if on { 0 } else { CONTINUOUS_SESSIONS_PER_DAY },
    });
    let can = on || enabled && goal.state.status == GoalStatus::Active;
    rsx! {
        section { class: "background-policy", "data-goal": "{goal.id}",
            h5 { "{goal.state.title}" }
            p { class: "field-help",
                match policy {
                    None => "The first session is planned in a minute.".to_owned(),
                    Some(policy) if on => format!("On · {} of {} sessions today", policy.wakes_used, policy.max_wakes),
                    Some(_) => "Off".to_owned(),
                }
            }
            if let Some(policy) = send {
                button { r#type: "button", disabled: busy || !can, "data-goal-sessions": "{on}",
                    onclick: move |_| access.ledger.send.call((
                        Some(conversation.to_string()),
                        (key.clone(), "Goal sessions".into(), LedgerCommand::ContinuousGoalPolicy(policy.clone())),
                    )),
                    if on { "Stop working on this goal" } else { "Work on this goal" }
                }
            }
        }
    }
}
