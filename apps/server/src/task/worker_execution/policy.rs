//! Explicit local scheduling policy; never accepted by an HTTP endpoint.
use serde::Deserialize;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerPolicy {
    mode: String,
    lifetime_ms: u32,
    #[serde(default)]
    execution_budget: Option<super::budget::WorkerBudget>,
}

impl WorkerPolicy {
    /// Window Workers without command authority. The owner's explicit task
    /// budget (never this host cap alone) enables same-child lease renewal, so
    /// a longer task no longer stops at the 30 second initial lease.
    pub(crate) fn window_owner_tasks() -> Self {
        Self {
            mode: "owner-tasks-v1".into(),
            lifetime_ms: 30_000,
            execution_budget: Some(super::budget::WorkerBudget::owner_tasks()),
        }
    }

    pub(crate) fn window_workspace_tasks() -> Self {
        Self {
            execution_budget: Some(super::budget::WorkerBudget::workspace_commands()),
            ..Self::window_owner_tasks()
        }
    }
    /// Trusted command profile: Workers may poll detached jobs for longer.
    pub(crate) fn window_trusted_workspace_tasks(max_run_ms: u32) -> Self {
        Self {
            execution_budget: Some(super::budget::WorkerBudget::trusted_workspace_commands(
                max_run_ms,
            )),
            ..Self::window_owner_tasks()
        }
    }
    /// One independently bound Worker for the parent's immutable input. This
    /// policy cannot select an owner, parent, native session, prompt or privilege.
    pub fn validate(&self) -> Result<(), &'static str> {
        if !matches!(
            self.mode.as_str(),
            "parent-input-once-v1" | "owner-tasks-v1"
        ) || !(1..=30_000).contains(&self.lifetime_ms)
            || (self.owner_tasks() && self.lifetime_ms != 30_000)
        {
            return Err("unsupported bounded Worker scheduling policy");
        }
        if let Some(budget) = &self.execution_budget {
            if !self.owner_tasks() {
                return Err("extended Worker budgets require explicit owner tasks");
            }
            budget.validate()?;
        }
        Ok(())
    }

    /// The sealed owner selection narrows the existing scheduler ceiling.
    pub(crate) fn native_execution_budget(&self, owner_ms: u32) -> Option<u32> {
        self.execution_budget
            .as_ref()
            .filter(|_| self.owner_tasks())
            .map(|budget| owner_ms.min(budget.max_run_ms))
    }

    pub(crate) fn owner_tasks(&self) -> bool {
        self.mode == "owner-tasks-v1"
    }

    pub(super) fn lifetime_ms(&self) -> u32 {
        self.lifetime_ms
    }

    pub(super) fn execution_budget(&self) -> Option<&super::budget::WorkerBudget> {
        self.execution_budget.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn native_owner_budget_never_expands_the_host_policy() {
        assert_eq!(
            WorkerPolicy::window_owner_tasks().native_execution_budget(300_000),
            Some(300_000)
        );
        assert_eq!(
            WorkerPolicy::window_trusted_workspace_tasks(120_000).native_execution_budget(300_000),
            Some(120_000)
        );
        let legacy: WorkerPolicy =
            serde_json::from_value(json!({"mode":"owner-tasks-v1","lifetime_ms":30000})).unwrap();
        assert_eq!(legacy.native_execution_budget(300_000), None);
    }

    #[test]
    fn only_explicit_bounded_server_policy_is_accepted() {
        for lifetime_ms in [1, 30_000] {
            let policy: WorkerPolicy = serde_json::from_value(json!({
                "mode":"parent-input-once-v1", "lifetime_ms":lifetime_ms
            }))
            .unwrap();
            assert!(policy.validate().is_ok());
            assert_eq!(policy.lifetime_ms(), lifetime_ms);
        }
        for (mode, lifetime_ms) in [
            ("parent-input-once-v1", 0),
            ("parent-input-once-v1", 30_001),
            ("unbounded", 100),
            ("owner-tasks-v1", 1000),
        ] {
            let policy: WorkerPolicy = serde_json::from_value(json!({
                "mode":mode, "lifetime_ms":lifetime_ms
            }))
            .unwrap();
            assert!(policy.validate().is_err());
        }
        for field in [
            "owner_id",
            "prompt",
            "parent_run",
            "native_session",
            "capabilities",
            "offline_python",
        ] {
            let mut value = json!({"mode":"parent-input-once-v1", "lifetime_ms":1000});
            value[field] = json!("synthetic forged authority");
            assert!(serde_json::from_value::<WorkerPolicy>(value).is_err());
        }
        assert!(serde_json::from_value::<WorkerPolicy>(json!({})).is_err());
        let tasks: WorkerPolicy = serde_json::from_value(json!({
            "mode":"owner-tasks-v1", "lifetime_ms":30000
        }))
        .unwrap();
        assert!(tasks.validate().is_ok() && tasks.owner_tasks());
    }
}
