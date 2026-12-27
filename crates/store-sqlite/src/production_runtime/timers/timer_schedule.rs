//! Supervisor-side work for calendar timers: due digests and event triggers.
//! Same trust boundary as `timer_window`: only the authenticated supervisor
//! context can call these; browsers can only record events and read results.
use super::timer_issuer::timer_context_error;
use super::*;
use crate::timers::{
    access::{unavailable, HistoryError},
    authority, digest,
    input::TimerInputReceipt,
    trigger,
};

impl Store {
    /// Create the digests that are due now (store clock). Returns how many had content.
    pub async fn generate_timer_digests(&self) -> crate::timers::access::Result<u32> {
        let context = self.context().map_err(|_| HistoryError::Unauthorized)?;
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(unavailable)?;
        context
            .validate(&mut tx)
            .await
            .map_err(timer_context_error)?;
        let now = authority::store_clock(&mut tx).await?;
        let created = digest::generate_in_transaction(&mut tx, &context.owner, now).await?;
        tx.commit().await.map_err(unavailable)?;
        Ok(created)
    }

    /// Write this week's goals overview into its chat when it is due. True
    /// when this call wrote it; a second call or a restart adds nothing.
    pub async fn post_weekly_overview(
        &self,
        setting: &crate::ledger::WeeklyOverview,
        list_link: &str,
    ) -> Result<bool> {
        use crate::{conversation_resources::ResourceError, ledger};
        // A wrong setting or an unknown chat is a conflict.
        let refused = |error| match error {
            ResourceError::Unavailable => RuntimeStoreError::Unavailable,
            _ => RuntimeStoreError::Conflict,
        };
        let context = self.context()?;
        let owner = &context.owner;
        let now = crate::conversation_resources::now_ms();
        // Read before taking the writer lock; the write checks the week again.
        let mut read = self.pool.begin().await.map_err(db)?;
        let draft = ledger::draft_weekly_overview(&mut read, owner, setting, list_link, now)
            .await
            .map_err(refused)?;
        drop(read);
        let Some(draft) = draft else {
            return Ok(false);
        };
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        context.validate(&mut tx).await?;
        let chat = &setting.conversation;
        let written = ledger::write_weekly_overview(&mut tx, owner, chat, &draft, now)
            .await
            .map_err(refused)?;
        tx.commit().await.map_err(db)?;
        Ok(written)
    }

    /// Timers that have recorded trigger events waiting to run.
    pub async fn pending_timer_trigger_namespaces(
        &self,
        limit: u16,
    ) -> crate::timers::access::Result<Vec<Uuid>> {
        if !(1..=32).contains(&limit) {
            return Err(HistoryError::Invalid);
        }
        let context = self.context().map_err(|_| HistoryError::Unauthorized)?;
        let mut tx = self.pool.begin().await.map_err(unavailable)?;
        context
            .validate(&mut tx)
            .await
            .map_err(timer_context_error)?;
        let result = trigger::pending_in(&mut tx, &context.owner, limit).await?;
        tx.commit().await.map_err(unavailable)?;
        Ok(result)
    }

    /// Admit the run for a timer's pending trigger events, queueing the Deep
    /// window intent in the same transaction like a clock occurrence.
    pub async fn admit_authorized_trigger_turn(
        &self,
        issuer: &crate::TimerSchedulerIssuer,
        namespace: Uuid,
        queue_window: bool,
    ) -> crate::timers::access::Result<Option<TimerInputReceipt>> {
        let (mut tx, owner) = self.timer_scheduler_transaction(issuer, namespace).await?;
        let now_ms = authority::store_clock(&mut tx).await?;
        let result =
            trigger::admit_pending_in_transaction(&mut tx, &owner, namespace, now_ms).await?;
        if let (Some(admitted), true) = (&result, queue_window) {
            execution_window::enqueue_timer_intent(
                &mut tx,
                &owner,
                &admitted.claim.conversation_id,
                admitted.input.message_id.clone(),
                admitted.input.event_id.clone(),
                &format!("timer:{}", admitted.claim.claim_id),
            )
            .await
            .map_err(|error| match error {
                RuntimeStoreError::Unavailable => HistoryError::Unavailable,
                _ => HistoryError::Conflict,
            })?;
        }
        tx.commit().await.map_err(unavailable)?;
        if let Some(admitted) = &result {
            crate::timers::input::report_system_stop_crossing(admitted);
        }
        Ok(result)
    }
}

#[cfg(test)]
#[path = "timer_schedule_tests.rs"]
mod tests;
