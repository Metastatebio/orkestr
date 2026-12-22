//! Model evidence reported by the provider for one native turn.
use orkestr_v2_contracts::{ExecutionModelObservation, ExecutionModelSource};
use std::collections::VecDeque;

#[derive(Default)]
pub(super) struct Models {
    initial: Option<String>,
    effort: Option<String>,
    reroutes: Vec<String>,
    answered: Option<ExecutionModelObservation>,
    answer_attempt: Option<usize>,
    pending: VecDeque<ExecutionModelObservation>,
}

impl Models {
    pub(super) fn confirm(&mut self, model: &str, effort: Option<&str>) {
        if !self.reroutes.is_empty() || !orkestr_v2_contracts::valid_observed_model(model) {
            return;
        }
        if self.initial.is_none() {
            self.pending.push_back(ExecutionModelObservation {
                source: ExecutionModelSource::Resolved,
                model: model.to_owned(),
                reasoning_effort: None,
            });
        }
        if self.initial.as_deref() != Some(model) {
            self.initial = Some(model.to_owned());
            self.effort = None;
        }
        if let Some(effort) =
            effort.filter(|effort| orkestr_v2_contracts::CODEX_EFFORTS.contains(effort))
        {
            self.effort = Some(effort.to_owned());
        }
        self.publish_answer();
    }

    pub(super) fn attempt(&self) -> usize {
        self.reroutes.len()
    }

    pub(super) fn reroute(&mut self, model: &str) -> Result<(), crate::ports::Blocker> {
        if self.reroutes.len() >= 64 || !orkestr_v2_contracts::valid_observed_model(model) {
            return Err(crate::ports::Blocker::Protocol);
        }
        self.reroutes.push(model.to_owned());
        Ok(())
    }

    pub(super) fn answered(&mut self, attempt: Option<usize>, completed: bool) {
        self.answer_attempt = attempt;
        // An earlier item with an unreported model could still supply the reply.
        if completed || self.reroutes.is_empty() || self.initial.is_some() {
            self.publish_answer();
        }
    }

    fn publish_answer(&mut self) {
        let (model, effort) = match self.answer_attempt {
            Some(0) => (self.initial.as_ref(), self.effort.clone()),
            Some(attempt) => (self.reroutes.get(attempt - 1), None),
            None => return,
        };
        let Some(model) = model else {
            return;
        };
        let answer = ExecutionModelObservation {
            source: ExecutionModelSource::Answer,
            model: model.clone(),
            reasoning_effort: effort,
        };
        if self.answered.as_ref() != Some(&answer) {
            self.answered = Some(answer.clone());
            self.pending.push_back(answer);
        }
    }

    /// The model whose answer the provider's moderation withheld (the
    /// current one, after any native reroute or fallback): the policy notice
    /// names it.
    pub(super) fn refused(&mut self) {
        if let Some(model) = self.current().map(str::to_owned) {
            self.record_refused(model);
        }
    }

    pub(super) fn record_refused(&mut self, model: String) {
        self.pending.push_back(ExecutionModelObservation {
            source: ExecutionModelSource::Refused,
            model,
            reasoning_effort: None,
        });
    }

    pub(super) fn current(&self) -> Option<&str> {
        self.reroutes
            .last()
            .or(self.initial.as_ref())
            .map(String::as_str)
    }
    pub(super) fn take(&mut self) -> Option<ExecutionModelObservation> {
        self.pending.pop_front()
    }
}
