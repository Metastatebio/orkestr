//! The task ledger's system continuations, admitted by the timer supervisor with the standing
//! authority the conversation's durable timers have.

// Admission uses the same lease and machine session (`timer_supervisor.rs`), the same pass and
// drain pause (`durable.rs`), and, like a timer occurrence (`timer_window.rs`), the ordinary
// input and its Core-owned window intent in one transaction, or nothing.
//
// Each due continuation gets its own `BEGIN IMMEDIATE` transaction that validates the
// supervisor context again, rechecks the task, enrollment, restriction or archive, timer
// pause, agent grant, owner Stop cut and the conversation's caps (`ledger::system_admit::gate`),
// then admits an unattributed input `ledger-system:<id>` and, with a window dispatcher, queues
// `ledger-window:<event>`. Nothing seeds a credential: dispatch waits for the dispatcher's
// remembered credential, as timer intents do.
//
// While a release cut the server accepted still holds inputs of the conversation, its due
// continuations are deferred: admitted after the drain, such a turn would overtake the held
// inputs and count as the cut turn's resume (`cut_release.rs` `RESUMED`), releasing them before
// the real one.

use super::*;
use crate::ledger::system_admit::{self, Facts, Gate, SYSTEM_WINDOW_KEY};
use crate::ledger::{continuous::session, system_deadline, GoalSessions};
use crate::ResourceError;
use orkestr_v2_contracts::{ConversationId, EventId, MessageId, MAX_QUEUED_WINDOW_REQUESTS};

/// Due continuations per pass; each is one short transaction.
const PASS_LIMIT: i64 = 8;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct LedgerSystemTick {
    /// Missed completion facts reconciled during this pass.
    pub recovered: u32,
    /// Inputs admitted (with their window intent when a dispatcher runs).
    pub admitted: u32,
    /// Due but held back (paused, caps, unavailable); retried later.
    pub deferred: u32,
    /// Closed without admission (owner Stop, closed task).
    pub closed: u32,
    /// Item-local refusals, rolled back; retried on a later pass.
    pub skipped: u32,
}

fn runtime(error: ResourceError) -> RuntimeStoreError {
    match error {
        ResourceError::Unavailable => RuntimeStoreError::Unavailable,
        ResourceError::Unauthorized => RuntimeStoreError::Unauthorized,
        _ => RuntimeStoreError::Conflict,
    }
}

enum Step {
    Admitted,
    Deferred,
    Closed,
    Gone,
}

impl Store {
    /// One bounded pass. Only the timer supervisor may run it; anything
    /// else (a browser, adapter, worker or provider supervisor Store) is
    /// refused before any read. `release_cuts`: the Stop boundaries of the
    /// release cuts this process accepted and still works on (apps/server
    /// `CutReleases::accepted_cuts`); a conversation one of them still holds
    /// inputs of admits nothing meanwhile. `sessions`: the providers whose
    /// allowance has room for more than one goal session a day.
    pub async fn advance_ledger(
        &self,
        queue_window: bool,
        release_cuts: &[String],
        sessions: GoalSessions,
        now: i64,
    ) -> Result<LedgerSystemTick> {
        let context = self.context()?;
        context.require_timer_supervisor()?;
        let owner = context.owner.clone();
        let mut tick = LedgerSystemTick::default();
        if let Some(conversation) = self.goal_completion_pilot.as_deref() {
            match self
                .recover_ledger_goal_completion(&owner, conversation, release_cuts)
                .await
            {
                Ok(recovered) => tick.recovered = recovered,
                Err(error) => match error {
                    RuntimeStoreError::Unauthorized
                    | RuntimeStoreError::Fenced
                    | RuntimeStoreError::Expired => return Err(error),
                    _ => {
                        tick.skipped += 1;
                        eprintln!(
                            "{}",
                            serde_json::json!({"event":"ledger_goal_completion_sweep_failed","reason":format!("{error:?}")})
                        );
                    }
                },
            }
        }
        // What the recovery above just scheduled is due in this pass.
        let now = now.max(crate::conversation_resources::now_ms());
        match self.recover_continuous_goals(&owner, now).await {
            Ok(recovered) => tick.recovered += recovered,
            Err(
                error @ (RuntimeStoreError::Unauthorized
                | RuntimeStoreError::Fenced
                | RuntimeStoreError::Expired),
            ) => return Err(error),
            Err(error) => {
                tick.skipped += 1;
                eprintln!(
                    "{}",
                    serde_json::json!({"event":"ledger_continuous_goal_sweep_failed","reason":format!("{error:?}")})
                );
            }
        }
        match self.schedule_deadline_starts(&owner, now).await {
            Ok(()) => {}
            Err(
                error @ (RuntimeStoreError::Unauthorized
                | RuntimeStoreError::Fenced
                | RuntimeStoreError::Expired),
            ) => return Err(error),
            Err(error) => {
                tick.skipped += 1;
                eprintln!(
                    "{}",
                    serde_json::json!({"event":"ledger_deadline_sweep_failed","reason":format!("{error:?}")})
                );
            }
        }
        let mut tx = self.pool.begin().await.map_err(db)?;
        context.validate(&mut tx).await?;
        let due = system_admit::due(&mut tx, &owner, now, PASS_LIMIT)
            .await
            .map_err(runtime)?;
        tx.commit().await.map_err(db)?;
        for id in due {
            match self
                .admit_ledger_system(&owner, &id, queue_window, release_cuts, sessions, now)
                .await
            {
                Ok(Step::Admitted) => tick.admitted += 1,
                Ok(Step::Deferred) => tick.deferred += 1,
                Ok(Step::Closed) => tick.closed += 1,
                Ok(Step::Gone) => {}
                Err(RuntimeStoreError::Busy) => break,
                Err(
                    error @ (RuntimeStoreError::Unauthorized
                    | RuntimeStoreError::Unavailable
                    | RuntimeStoreError::Fenced
                    | RuntimeStoreError::Expired),
                ) => return Err(error),
                // Rolled back; retried after a minute, not on every pass.
                Err(_) => {
                    tick.skipped += 1;
                    // Best effort: a failed backoff write never ends the
                    // pass; the row is simply tried again next pass.
                    if let Err(error) = self.ledger_system_backoff(&owner, &id, now + 60_000).await
                    {
                        eprintln!(
                            "{}",
                            serde_json::json!({"event":"ledger_system_backoff_failed","continuation":id,"reason":format!("{error:?}")})
                        );
                    }
                }
            }
        }
        Ok(tick)
    }

    #[cfg(test)]
    pub(crate) async fn advance_ledger_system(
        &self,
        queue_window: bool,
        release_cuts: &[String],
    ) -> Result<LedgerSystemTick> {
        let now = crate::conversation_resources::now_ms();
        self.advance_ledger(queue_window, release_cuts, GoalSessions::default(), now)
            .await
    }

    async fn schedule_deadline_starts(&self, owner: &OwnerId, now: i64) -> Result<()> {
        let owner = owner.to_string();
        let context = self.context()?;
        let mut read = self.pool.begin().await.map_err(db)?;
        context.validate(&mut read).await?;
        let needed = system_deadline::needed(&mut read, &owner, now)
            .await
            .map_err(runtime)?;
        read.commit().await.map_err(db)?;
        if !needed {
            return Ok(());
        }
        let mut tx = self.begin_writer().await?;
        context.validate(&mut tx).await?;
        system_deadline::schedule_near(&mut tx, &owner, now)
            .await
            .map_err(runtime)?;
        tx.commit().await.map_err(db)
    }

    /// Give every open goal that does not rest its next start. Only the timer supervisor may.
    pub async fn schedule_goal_sessions(&self, now: i64) -> Result<()> {
        let context = self.context()?;
        context.require_timer_supervisor()?;
        let owner = context.owner.to_string();
        let mut read = self.pool.begin().await.map_err(db)?;
        context.validate(&mut read).await?;
        let needed = session::needed(&mut read, &owner, now)
            .await
            .map_err(runtime)?;
        read.commit().await.map_err(db)?;
        if !needed {
            return Ok(());
        }
        let mut tx = self.begin_writer().await?;
        context.validate(&mut tx).await?;
        session::schedule_starts(&mut tx, &owner, now)
            .await
            .map_err(runtime)?;
        tx.commit().await.map_err(db)
    }

    async fn recover_continuous_goals(&self, owner: &OwnerId, now: i64) -> Result<u32> {
        let owner_string = owner.to_string();
        let context = self.context()?;
        let mut read = self.pool.begin().await.map_err(db)?;
        context.validate(&mut read).await?;
        let needed = crate::ledger::continuous::recovery_needed(&mut read, &owner_string)
            .await
            .map_err(runtime)?;
        read.commit().await.map_err(db)?;
        if !needed {
            return Ok(0);
        }
        let mut tx = self.begin_writer().await?;
        context.validate(&mut tx).await?;
        let count = crate::ledger::continuous::recover(&mut tx, &owner_string, now)
            .await
            .map_err(runtime)?;
        tx.commit().await.map_err(db)?;
        Ok(count)
    }

    async fn recover_ledger_goal_completion(
        &self,
        owner: &OwnerId,
        conversation: &ConversationId,
        release_cuts: &[String],
    ) -> Result<u32> {
        let context = self.context()?;
        context.require_timer_supervisor()?;
        let mut tx = self.begin_writer().await?;
        context.validate(&mut tx).await?;
        let recovered = if !super::thread_asks::unavailable_conversation(
            &mut tx,
            owner,
            &conversation.to_string(),
        )
        .await
        .map_err(runtime)?
            && !held_by_cut(&mut tx, owner, conversation, release_cuts).await?
        {
            let now = crate::conversation_resources::now_ms();
            crate::ledger::goal_recovery::recover(
                &mut tx,
                &owner.to_string(),
                &conversation.to_string(),
                now,
            )
            .await
            .map_err(runtime)?
        } else {
            0
        };
        tx.commit().await.map_err(db)?;
        Ok(recovered)
    }

    async fn ledger_system_backoff(&self, owner: &OwnerId, id: &str, retry: i64) -> Result<()> {
        let context = self.context()?;
        let mut tx = self.begin_writer().await?;
        context.validate(&mut tx).await?;
        system_admit::backoff(&mut tx, owner, id, retry)
            .await
            .map_err(runtime)?;
        tx.commit().await.map_err(db)?;
        Ok(())
    }

    async fn admit_ledger_system(
        &self,
        owner: &OwnerId,
        id: &str,
        queue_window: bool,
        release_cuts: &[String],
        sessions: GoalSessions,
        now: i64,
    ) -> Result<Step> {
        let context = self.context()?;
        let mut tx = self.begin_writer().await?;
        context.validate(&mut tx).await?;
        let Some(due) = system_admit::load_due(&mut tx, owner, id, now)
            .await
            .map_err(runtime)?
        else {
            return Ok(Step::Gone);
        };
        let conversation = due.conversation.to_string();
        let unavailable =
            super::thread_asks::unavailable_conversation(&mut tx, owner, &conversation)
                .await
                .map_err(runtime)?;
        let queued: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM execution_window_queue WHERE owner_id=? AND state='queued'",
        )
        .bind(owner.to_string())
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        let facts = Facts {
            unavailable,
            queue_full: queue_window && queued >= i64::from(MAX_QUEUED_WINDOW_REQUESTS),
            held_by_cut: held_by_cut(&mut tx, owner, &due.conversation, release_cuts).await?,
            goal_completion_enabled: self.goal_completion_pilot.as_deref()
                == Some(&due.conversation),
            now,
            sessions,
        };
        let input = match system_admit::gate(&mut tx, owner, &due, &facts)
            .await
            .map_err(runtime)?
        {
            Gate::Admit(input) => input,
            Gate::Deferred => {
                tx.commit().await.map_err(db)?;
                return Ok(Step::Deferred);
            }
            Gate::Closed => {
                tx.commit().await.map_err(db)?;
                return Ok(Step::Closed);
            }
        };
        let admitted =
            crate::intake::admit_in_transaction(&mut tx, owner, &due.conversation, &input)
                .await
                .map_err(|_| RuntimeStoreError::Conflict)?;
        // A fresh key never replays: a duplicate means the row and its input
        // disagree, so nothing is written.
        if admitted.duplicate {
            return Err(RuntimeStoreError::Conflict);
        }
        let message: MessageId = admitted.receipt.message_id.clone();
        let event: EventId = admitted.receipt.event_id.clone();
        if queue_window {
            execution_window::enqueue_trusted_intent(
                &mut tx,
                owner,
                &due.conversation,
                message.clone(),
                event.clone(),
                &input.client_message_id,
                format!("{SYSTEM_WINDOW_KEY}{}", event.0),
            )
            .await?;
        }
        system_admit::admitted(&mut tx, owner, &due, &message.to_string(), now)
            .await
            .map_err(runtime)?;
        let conversation: ConversationId = due.conversation.clone();
        self.commit_inbox(tx, &conversation).await.map_err(db)?;
        Ok(Step::Admitted)
    }
}

/// One of `cuts` (accepted release cuts, by their Stop boundary) is a
/// guarded `release-…`/`forced-release…` Stop of this conversation that
/// still holds an input a later pass may release or pass over (the same
/// classification and rows as `Store::release_cut_holds`).
async fn held_by_cut(
    tx: &mut SqliteConnection,
    owner: &OwnerId,
    conversation: &ConversationId,
    cuts: &[String],
) -> Result<bool> {
    let sql = format!(
        "SELECT EXISTS(SELECT 1 FROM production_stop_boundaries b JOIN production_cancellations sc ON sc.event_id=b.event_id AND sc.run_id=b.run_id WHERE b.event_id=? AND b.owner_id=? AND b.conversation_id=? AND {})",
        super::cut_release::release_stop("sc")
    );
    for cut in cuts {
        let ours: bool = sqlx::query_scalar(&sql)
            .bind(cut)
            .bind(owner.to_string())
            .bind(conversation.to_string())
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
        if ours && super::cut_release::holds_pending(tx, cut).await? {
            return Ok(true);
        }
    }
    Ok(false)
}
