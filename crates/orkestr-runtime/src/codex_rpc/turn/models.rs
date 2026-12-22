//! Model evidence reported by the provider for one native turn.
use orkestr_v2_contracts::{ExecutionModelObservation, ExecutionModelSource};
use std::collections::VecDeque;

#[derive(Default)]
pub(super) struct Models {
    current: Option<String>,
    effort: Option<String>,
    rerouted: bool,
    answered: Option<ExecutionModelObservation>,
    answers_current_model: bool,
    pending: VecDeque<ExecutionModelObservation>,
}

impl Models {
    pub(super) fn confirm(&mut self, model: &str, effort: Option<&str>) {
        if self.rerouted || !orkestr_v2_contracts::valid_observed_model(model) {
            return;
        }
        if self.current.as_deref() != Some(model) {
            self.current = Some(model.to_owned());
            self.effort = None;
            self.pending.push_back(ExecutionModelObservation {
                source: ExecutionModelSource::Resolved,
                model: model.to_owned(),
                reasoning_effort: None,
            });
        }
        if let Some(effort) =
            effort.filter(|effort| orkestr_v2_contracts::CODEX_EFFORTS.contains(effort))
        {
            self.effort = Some(effort.to_owned());
        }
        self.finish_answer();
    }
    pub(super) fn reroute(&mut self, model: &str) -> Result<(), crate::ports::Blocker> {
        if !orkestr_v2_contracts::valid_observed_model(model) {
            return Err(crate::ports::Blocker::Protocol);
        }
        self.current = Some(model.to_owned());
        self.effort = None;
        self.rerouted = true;
        self.answers_current_model = false;
        Ok(())
    }
    pub(super) fn answered(&mut self) {
        self.answers_current_model = true;
        let Some(model) = self.current.clone() else {
            return;
        };
        let answer = ExecutionModelObservation {
            source: ExecutionModelSource::Answer,
            model,
            reasoning_effort: self.effort.clone(),
        };
        if self.answered.as_ref() != Some(&answer) {
            self.answered = Some(answer.clone());
            self.pending.push_back(answer);
        }
    }
    pub(super) fn finish_answer(&mut self) {
        if self.answers_current_model {
            self.answered();
        }
    }
    /// The model whose answer the provider's moderation withheld (the
    /// current one, after any native reroute or fallback): the policy notice
    /// names it.
    pub(super) fn refused(&mut self) {
        if let Some(model) = self.current.clone() {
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
        self.current.as_deref()
    }
    pub(super) fn take(&mut self) -> Option<ExecutionModelObservation> {
        self.pending.pop_front()
    }
}
