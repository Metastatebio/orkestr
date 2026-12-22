//! Bounded, replay-stable model metadata, separate from canonical provider events.
use orkestr_v2_application::runtime::{ProviderAdmission, RuntimeStoreError};
use orkestr_v2_contracts::{ExecutionModelObservation, ExecutionModelSource, ExecutionModels};
use orkestr_v2_store_sqlite::Store;
use std::collections::VecDeque;

#[derive(Default)]
pub(super) struct ModelEvidence {
    latest: ExecutionModels,
    issued: u8,
    last_observation: Option<u8>,
    pending: VecDeque<(u8, Update)>,
}

enum Update {
    ClearAttempt,
    Observation(ExecutionModelObservation),
}

impl ModelEvidence {
    pub(super) fn observe(
        &mut self,
        value: ExecutionModelObservation,
    ) -> Result<(), crate::ports::Blocker> {
        if !value.is_valid() {
            return Err(crate::ports::Blocker::Protocol);
        }
        let last = match value.source {
            ExecutionModelSource::Resolved => &mut self.latest.resolved_model,
            ExecutionModelSource::Answer => &mut self.latest.actual_model,
            ExecutionModelSource::Refused => &mut self.latest.refused_model,
        };
        if last.as_ref() == Some(&value.model)
            && (value.source != ExecutionModelSource::Answer
                || self.latest.actual_reasoning_effort == value.reasoning_effort)
        {
            return Ok(());
        }
        if self.issued >= 64 {
            return Err(crate::ports::Blocker::Protocol);
        }
        self.issued += 1;
        self.last_observation = Some(self.issued);
        *last = Some(value.model.clone());
        if value.source == ExecutionModelSource::Answer {
            self.latest.actual_reasoning_effort = value.reasoning_effort.clone();
        }
        self.pending
            .push_back((self.issued, Update::Observation(value)));
        Ok(())
    }

    pub(super) fn pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub(super) fn start_attempt(&mut self) {
        if let Some(through) = self.last_observation.take() {
            self.pending.push_back((through, Update::ClearAttempt));
        }
        self.latest = ExecutionModels::default();
    }

    pub(super) fn clearing_attempt(&self) -> bool {
        matches!(self.pending.front(), Some((_, Update::ClearAttempt)))
    }

    pub(super) async fn flush(
        &mut self,
        store: &Store,
        admission: &ProviderAdmission,
    ) -> Result<bool, RuntimeStoreError> {
        let Some((sequence, update)) = self.pending.front() else {
            return Ok(false);
        };
        let key = format!("native-model:{sequence}");
        match update {
            Update::ClearAttempt => store.clear_provider_model_evidence(admission, &key).await?,
            Update::Observation(value) => {
                store.observe_provider_model(admission, value, &key).await?
            }
        }
        self.pending.pop_front();
        Ok(true)
    }
}
