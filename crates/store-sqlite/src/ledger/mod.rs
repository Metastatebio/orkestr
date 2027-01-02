//! Task Ledger store: durable tasks, requests, responses, continuations and events.
//! Every mutation is one [`LedgerCommand`] applied by [`ledger_apply`] in one transaction.

// Every mutation is one [`LedgerCommand`] applied by [`ledger_apply`] inside one
// `BEGIN IMMEDIATE` transaction: authority, idempotency, state rules, events,
// continuation and the stored receipt commit together or not at all. The actor comes
// from authentication only ([`Caller`]): an owner session, or the conversation's agent
// grant while its Deep run is running. An agent can never answer for the owner.
// A repeated `(owner, scope, command_id)` returns its stored receipt.

#[path = "overview/agent_snapshot.rs"]
pub(crate) mod agent_snapshot;
#[path = "requests/answer_notice.rs"]
mod answer_notice;
#[path = "bindings/bind.rs"]
mod bind;
#[path = "bindings/bind_answer.rs"]
mod bind_answer;
#[path = "bindings/binding.rs"]
mod binding;
#[path = "bindings/binding_pass.rs"]
mod binding_pass;
#[path = "bindings/binding_text.rs"]
mod binding_text;
#[path = "bindings/binding_web.rs"]
mod binding_web;
#[path = "overview/brief.rs"]
mod brief;
#[path = "commands/caller.rs"]
mod caller;
#[path = "commands/command.rs"]
mod command;
#[path = "dispositions/disposition.rs"]
pub(crate) mod disposition;
#[path = "dispositions/disposition_goal.rs"]
mod disposition_goal;
#[path = "dispositions/disposition_record.rs"]
mod disposition_record;
#[path = "dispositions/disposition_rollback.rs"]
mod disposition_rollback;
#[path = "dispositions/disposition_validate.rs"]
mod disposition_validate;
#[path = "dispositions/disposition_wait.rs"]
mod disposition_wait;
#[path = "work_flow/thread_work.rs"]
mod thread_work;
pub use disposition_rollback::*;
#[path = "work_flow/continue_web.rs"]
mod continue_web;
#[path = "commands/control.rs"]
mod control;
#[path = "work_flow/current_work.rs"]
pub(crate) mod current_work;
pub(crate) mod cut_pass;
pub mod enrollment;
pub(crate) mod fence;
#[path = "goal_tracking/goal_completion.rs"]
pub(crate) mod goal_completion;
#[path = "goal_tracking/goal_completion_fence.rs"]
mod goal_completion_fence;
#[path = "goal_tracking/goal_recovery.rs"]
pub(crate) mod goal_recovery;
#[path = "goal_tracking/goal_recovery_evidence.rs"]
mod goal_recovery_evidence;
#[path = "goal_tracking/goals.rs"]
mod goals;
pub(crate) use goals::session as goal_session;
#[path = "system/alert_start.rs"]
pub(crate) mod alert_start;
#[path = "requests/needs_you_chat.rs"]
mod needs_you_chat;
mod observe;
#[path = "overview/orientation.rs"]
pub(crate) mod orientation;
#[path = "requests/post_approval.rs"]
pub(crate) mod post_approval;
mod query;
#[path = "bindings/rebind.rs"]
pub(crate) mod rebind;
#[path = "requests/request.rs"]
mod request;
#[path = "requests/request_adoption.rs"]
mod request_adoption;
#[path = "requests/request_link.rs"]
mod request_link;
#[path = "requests/request_publish.rs"]
mod request_publish;
#[path = "requests/request_source.rs"]
mod request_source;
#[path = "requests/request_source_rollback.rs"]
mod request_source_rollback;
#[path = "requests/respond.rs"]
mod respond;
mod retire;
mod rollback;
mod rows;
mod satisfy;
mod service_levels;
#[path = "commands/source.rs"]
mod source;
#[path = "requests/staged_question.rs"]
pub(crate) mod staged_question;
#[path = "system/system_admit.rs"]
pub(crate) mod system_admit;
#[path = "system/system_deadline.rs"]
pub(crate) mod system_deadline;
#[path = "system/system_gate.rs"]
mod system_gate;
#[path = "system/system_inputs.rs"]
mod system_inputs;
#[path = "system/system_limits.rs"]
mod system_limits;
#[path = "tasks/task_center.rs"]
mod task_center;
#[path = "tasks/task_intake.rs"]
pub(crate) mod task_intake;
#[path = "tasks/task_links.rs"]
mod task_links;
#[path = "tasks/task_owner.rs"]
mod task_owner;
#[path = "tasks/task_rollback.rs"]
mod task_rollback;
#[path = "tasks/task_status.rs"]
mod task_status;
#[path = "tasks/task_wait_label.rs"]
mod task_wait_label;
#[path = "tasks/task_whatsapp.rs"]
pub(crate) mod task_whatsapp;
#[cfg(test)]
#[path = "tests/system_tests/tests_alert_start.rs"]
mod tests_alert_start;
#[cfg(test)]
#[path = "tests/request_tests/tests_answer_notice_lifecycle.rs"]
mod tests_answer_notice_lifecycle;
#[cfg(test)]
#[path = "tests/system_tests/tests_auth.rs"]
mod tests_auth;
#[cfg(test)]
#[path = "tests/binding_tests/tests_bind.rs"]
mod tests_bind;
#[cfg(test)]
#[path = "tests/binding_tests/tests_bind_approval.rs"]
mod tests_bind_approval;
#[cfg(test)]
#[path = "tests/binding_tests/tests_binding.rs"]
mod tests_binding;
#[cfg(test)]
#[path = "tests/binding_tests/tests_binding_approval.rs"]
mod tests_binding_approval;
#[cfg(test)]
#[path = "tests/binding_tests/tests_binding_edits.rs"]
mod tests_binding_edits;
#[cfg(test)]
#[path = "tests/binding_tests/tests_binding_provenance.rs"]
mod tests_binding_provenance;
#[cfg(test)]
#[path = "tests/binding_tests/tests_binding_rules.rs"]
mod tests_binding_rules;
#[cfg(test)]
#[path = "tests/work_tests/tests_continue.rs"]
mod tests_continue;
#[cfg(test)]
#[path = "tests/work_tests/tests_continue_control.rs"]
mod tests_continue_control;
#[cfg(test)]
#[path = "tests/work_tests/tests_continue_recovery.rs"]
mod tests_continue_recovery;
#[cfg(test)]
#[path = "tests/system_tests/tests_control.rs"]
mod tests_control;
#[cfg(all(test, unix))]
#[path = "tests/system_tests/tests_coordinator.rs"]
mod tests_coordinator;
#[cfg(test)]
#[path = "tests/system_tests/tests_cut_pass.rs"]
mod tests_cut_pass;
#[cfg(test)]
#[path = "tests/task_tests/tests_disposition.rs"]
mod tests_disposition;
#[cfg(test)]
#[path = "tests/work_tests/tests_enrolled_turns.rs"]
mod tests_enrolled_turns;
#[cfg(test)]
#[path = "tests/system_tests/tests_fixture.rs"]
mod tests_fixture;
#[cfg(test)]
#[path = "tests/task_tests/tests_goal_completion.rs"]
mod tests_goal_completion;
#[cfg(test)]
#[path = "tests/task_tests/tests_goals.rs"]
mod tests_goals;
#[cfg(test)]
#[path = "tests/system_tests/tests_migration.rs"]
mod tests_migration;
#[cfg(test)]
#[path = "tests/binding_tests/tests_number.rs"]
mod tests_number;
#[cfg(test)]
#[path = "tests/system_tests/tests_plan.rs"]
mod tests_plan;
#[cfg(test)]
#[path = "tests/binding_tests/tests_rebind.rs"]
mod tests_rebind;
#[cfg(test)]
#[path = "tests/binding_tests/tests_rebind_hold.rs"]
mod tests_rebind_hold;
#[cfg(test)]
#[path = "tests/binding_tests/tests_rebind_release.rs"]
mod tests_rebind_release;
#[cfg(test)]
#[path = "tests/binding_tests/tests_rebind_resume.rs"]
mod tests_rebind_resume;
#[cfg(test)]
#[path = "tests/request_tests/tests_request_migration.rs"]
mod tests_request_migration;
#[cfg(test)]
#[path = "tests/request_tests/tests_request_replies.rs"]
mod tests_request_replies;
#[cfg(test)]
#[path = "tests/request_tests/tests_request_sources.rs"]
mod tests_request_sources;
#[cfg(test)]
#[path = "tests/request_tests/tests_respond.rs"]
mod tests_respond;
#[cfg(test)]
#[path = "tests/work_tests/tests_service_levels.rs"]
mod tests_service_levels;
#[cfg(test)]
#[path = "tests/request_tests/tests_stranded_answer.rs"]
mod tests_stranded_answer;
#[cfg(test)]
#[path = "tests/system_tests/tests_system.rs"]
mod tests_system;
#[cfg(test)]
#[path = "tests/system_tests/tests_system_cut.rs"]
mod tests_system_cut;
#[cfg(test)]
#[path = "tests/system_tests/tests_system_cut_order.rs"]
mod tests_system_cut_order;
#[cfg(test)]
#[path = "tests/system_tests/tests_system_deadline.rs"]
mod tests_system_deadline;
#[cfg(test)]
#[path = "tests/system_tests/tests_system_rules.rs"]
mod tests_system_rules;
#[cfg(test)]
#[path = "tests/task_tests/tests_task_center.rs"]
mod tests_task_center;
#[cfg(test)]
#[path = "tests/task_tests/tests_task_registration.rs"]
mod tests_task_registration;
#[cfg(test)]
#[path = "tests/task_tests/tests_tasks.rs"]
mod tests_tasks;
#[cfg(test)]
#[path = "tests/system_tests/tests_visibility.rs"]
mod tests_visibility;
#[cfg(test)]
#[path = "tests/request_tests/tests_wait.rs"]
mod tests_wait;
#[cfg(test)]
#[path = "tests/work_tests/tests_whatsapp.rs"]
mod tests_whatsapp;
#[cfg(test)]
#[path = "tests/work_tests/tests_whatsapp_pasted.rs"]
mod tests_whatsapp_pasted;
#[cfg(test)]
#[path = "tests/work_tests/tests_work.rs"]
mod tests_work;
#[cfg(test)]
#[path = "tests/work_tests/tests_work_contract.rs"]
mod tests_work_contract;
#[path = "tasks/unassigned_work.rs"]
mod unassigned_work;
#[path = "requests/unrecorded_question.rs"]
mod unrecorded_question;
mod wait;
#[path = "whatsapp/whatsapp.rs"]
mod whatsapp;
#[path = "bindings/whatsapp_binding.rs"]
mod whatsapp_binding;
#[path = "goal_tracking/whatsapp_goals.rs"]
mod whatsapp_goals;
#[path = "whatsapp/whatsapp_turn.rs"]
pub(crate) mod whatsapp_turn;
#[path = "work_flow/work/mod.rs"]
mod work;
#[path = "work_flow/work_contract.rs"]
mod work_contract;
#[path = "work_flow/work_turn.rs"]
pub(crate) mod work_turn;
pub use thread_work::activity::WhatsappActivity;
pub use whatsapp::WhatsappLedgerFooter;

pub(crate) use binding::on_admission as bind_natural_reply_on_admission;
pub(crate) use caller::Caller;
pub(crate) use command::ledger_apply;
pub(crate) use goals::{
    draft_needs_you, draft_weekly_overview, enabled as goals_enabled,
    take_notice as take_goal_notice, write_weekly_overview,
};
pub use goals::{WeeklyOverview, WEEKLY_OVERVIEW_KEY};
pub(crate) use query::questions_asked;
pub use request_source_rollback::*;
pub use rollback::*;
use source::{binding_input, owner_message, relayed_message, OwnerInput};
pub use system_inputs::LedgerSystemInput;
pub(crate) use task_center::{waiting, RaisedSignalCache};
pub use task_links::{goal_for_task, task_ids_for_goal};
pub use task_rollback::*;
pub(crate) use work_contract::attention::on_owner_input as ledger_attention_on_owner_input;
pub(crate) use {binding_pass::bind_through, binding_text::note_header};

use crate::conversation_resources::{now_ms, unavailable, ResourceError};
use crate::Store;
use orkestr_v2_contracts::ledger::*;
use orkestr_v2_contracts::{ConversationId, OwnerId};
use sqlx::{Sqlite, SqliteConnection, Transaction};
use uuid::Uuid;

pub(crate) type Result<T> = std::result::Result<T, ResourceError>;
type Conn = SqliteConnection;

/// Task listing filter (`GET /api/v2/ledger/tasks`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerTaskFilter {
    pub conversation: Option<ConversationId>,
    /// Also list completed and cancelled tasks.
    pub include_closed: bool,
    /// 1..=`LEDGER_PAGE_MAX`.
    pub limit: u32,
}

/// Who an appended event names, and for which command.
#[derive(Clone, Copy)]
struct Log<'a> {
    owner: &'a str,
    actor: LedgerActor,
    channel: LedgerChannel,
    command_id: &'a str,
    now: i64,
}
impl Log<'_> {
    async fn append(
        &self,
        c: &mut Conn,
        conversation: &str,
        entity: &str,
        id: &str,
        revision: i64,
        event: &str,
    ) -> Result<()> {
        sqlx::query("INSERT INTO ledger_events(owner_id,conversation_id,entity,entity_id,entity_revision,event,actor,channel,command_id,occurred_ms) VALUES(?,?,?,?,?,?,?,?,?,?)")
            .bind(self.owner).bind(conversation).bind(entity).bind(id).bind(revision).bind(event)
            .bind(self.actor.as_str()).bind(self.channel.as_str()).bind(self.command_id).bind(self.now)
            .execute(c).await.map_err(unavailable)?;
        Ok(())
    }
}

/// SHA-256 of the command's canonical JSON (fixed field order, absent
/// optionals skipped), so a replay compares the typed command.
fn command_digest(command: &LedgerCommand) -> Result<String> {
    Ok(crate::digest(
        &serde_json::to_string(command).map_err(unavailable)?,
    ))
}

async fn replay(
    c: &mut Conn,
    owner: &str,
    scope: &str,
    command_id: &str,
    digest: &str,
) -> Result<Option<LedgerReceipt>> {
    let row: Option<(String, String)> = sqlx::query_as("SELECT digest,receipt FROM ledger_command_receipts WHERE owner_id=? AND scope=? AND command_id=?")
        .bind(owner).bind(scope).bind(command_id)
        .fetch_optional(c).await.map_err(unavailable)?;
    let Some((stored, receipt)) = row else {
        return Ok(None);
    };
    if stored != digest {
        return Err(ResourceError::Conflict("ledger_command_conflict"));
    }
    let mut receipt: LedgerReceipt = serde_json::from_str(&receipt).map_err(unavailable)?;
    receipt.duplicate = true;
    Ok(Some(receipt))
}

async fn store_receipt(
    c: &mut Conn,
    owner: &str,
    scope: &str,
    digest: &str,
    receipt: &LedgerReceipt,
    now: i64,
) -> Result<()> {
    sqlx::query("INSERT INTO ledger_command_receipts(owner_id,scope,command_id,kind,digest,receipt,created_ms) VALUES(?,?,?,?,?,?,?)")
        .bind(owner).bind(scope).bind(&receipt.command_id).bind(&receipt.kind).bind(digest)
        .bind(serde_json::to_string(receipt).map_err(unavailable)?).bind(now)
        .execute(c).await.map_err(unavailable)?;
    Ok(())
}

/// The owner's latest ledger event sequence (0 before the first).
async fn event_sequence(c: &mut Conn, owner: &str) -> Result<i64> {
    sqlx::query_scalar("SELECT coalesce(max(sequence),0) FROM ledger_events WHERE owner_id=?")
        .bind(owner)
        .fetch_one(c)
        .await
        .map_err(unavailable)
}

pub(crate) async fn enrolled(c: &mut Conn, owner: &str, conversation: &str) -> Result<bool> {
    let participating = enrollment::PARTICIPATING;
    sqlx::query_scalar(&format!(
        "SELECT EXISTS(SELECT 1 FROM ledger_enrollments n
        WHERE owner_id=? AND conversation_id=? AND {participating})"
    ))
    .bind(owner)
    .bind(conversation)
    .fetch_one(c)
    .await
    .map_err(unavailable)
}

/// Next short-ref number of the owner (`T-n` for tasks, `R-n` for requests).
async fn next_number(c: &mut Conn, requests: bool, owner: &str) -> Result<i64> {
    // Staged questions reserve the same owner-visible R-number space as open
    // requests. Reservation is an immutable receipt, not a second request.
    let sql = if requests {
        "SELECT max(coalesce((SELECT max(number) FROM ledger_requests WHERE owner_id=?1),0),
                coalesce((SELECT max(json_extract(receipt,'$.staged_question.number'))
                          FROM ledger_command_receipts WHERE owner_id=?1 AND kind='request.stage'),0))+1"
    } else {
        "SELECT coalesce(max(number),0)+1 FROM ledger_tasks WHERE owner_id=?1"
    };
    sqlx::query_scalar(sql)
        .bind(owner)
        .fetch_one(c)
        .await
        .map_err(unavailable)
}

impl Store {
    /// Verified owner session in a transaction (no conversation needed).
    /// Writes need the owner's own interactive browser session: never a
    /// machine token or an adapter's service session. Reads take any.
    async fn ledger_owner_scope(
        &self,
        credential: &str,
        owner: &OwnerId,
        write: bool,
    ) -> Result<Transaction<'_, Sqlite>> {
        self.ledger_session_scope(credential, owner, write, write)
            .await
    }

    async fn ledger_session_scope(
        &self,
        credential: &str,
        owner: &OwnerId,
        write: bool,
        browser_only: bool,
    ) -> Result<Transaction<'_, Sqlite>> {
        if self.authority.is_some() || credential.is_empty() || credential.len() > 1024 {
            return Err(ResourceError::Unauthorized);
        }
        let mut tx = self
            .pool
            .begin_with(if write { "BEGIN IMMEDIATE" } else { "BEGIN" })
            .await
            .map_err(unavailable)?;
        let sessions: i64 = sqlx::query_scalar("SELECT count(*) FROM auth_sessions WHERE token_hash=? AND owner_id=? AND expires_at>unixepoch() AND (NOT ? OR (kind='browser' AND service_credential_id IS NULL))")
            .bind(crate::digest(credential)).bind(owner.to_string()).bind(browser_only)
            .fetch_one(&mut *tx).await.map_err(unavailable)?;
        if sessions != 1 {
            return Err(ResourceError::Unauthorized);
        }
        Ok(tx)
    }

    /// The agent grant's caller: its owner and running Deep run. For writes
    /// the grant is checked in a read transaction first, so an invalid grant
    /// never takes the write lock, and again inside the IMMEDIATE one.
    async fn ledger_agent_scope(
        &self,
        grant: &str,
        conversation: &ConversationId,
        write: bool,
    ) -> Result<(Transaction<'_, Sqlite>, Caller)> {
        const REFUSALS: (&str, &str) =
            ("ledger_conversation_unavailable", "ledger_no_running_turn");
        if self.authority.is_some() {
            return Err(ResourceError::Unauthorized);
        }
        if conversation.0.is_nil() {
            return Err(ResourceError::Invalid);
        }
        if write {
            let mut read = self.pool.begin().await.map_err(unavailable)?;
            crate::production_runtime::agent_grant_turn(&mut read, grant, conversation, REFUSALS)
                .await?;
            read.commit().await.map_err(unavailable)?;
        }
        let mut tx = self
            .pool
            .begin_with(if write { "BEGIN IMMEDIATE" } else { "BEGIN" })
            .await
            .map_err(unavailable)?;
        let (owner, run, input) =
            crate::production_runtime::agent_grant_turn(&mut tx, grant, conversation, REFUSALS)
                .await?;
        Ok((
            tx,
            Caller::Agent {
                owner,
                conversation: conversation.clone(),
                run_id: Uuid::parse_str(&run).map_err(unavailable)?,
                input: Uuid::parse_str(&input).map_err(unavailable)?,
            },
        ))
    }

    /// For tests, also those of other crates: put a conversation into the
    /// list (or out of it) at once, with the owner's browser session. Core
    /// itself takes chats in (`ledger_take_in_chats`) and the owner opts out
    /// in the settings. Returns whether this call changed the enrollment.
    #[doc(hidden)]
    pub async fn ledger_enroll(
        &self,
        credential: &str,
        owner: &OwnerId,
        conversation: &ConversationId,
        enrolled: bool,
    ) -> Result<bool> {
        if conversation.0.is_nil() {
            return Err(ResourceError::Invalid);
        }
        let mut tx = self.ledger_owner_scope(credential, owner, true).await?;
        crate::conversation_resources::owned(&mut tx, owner, conversation).await?;
        let (me, id) = (owner.to_string(), conversation.to_string());
        enrollment::change(&mut tx, &me, &id, Some(enrolled), None).await?;
        let changed = if enrolled {
            sqlx::query("INSERT OR IGNORE INTO ledger_enrollments(owner_id,conversation_id,enrolled_ms) VALUES(?,?,?)")
                .bind(owner.to_string()).bind(conversation.to_string()).bind(now_ms())
                .execute(&mut *tx).await
        } else {
            sqlx::query("DELETE FROM ledger_enrollments WHERE owner_id=? AND conversation_id=?")
                .bind(owner.to_string())
                .bind(conversation.to_string())
                .execute(&mut *tx)
                .await
        }
        .map_err(unavailable)?
        .rows_affected();
        tx.commit().await.map_err(unavailable)?;
        Ok(changed == 1)
    }

    /// Whether the conversation is enrolled (owner session, read-only).
    #[cfg(test)]
    pub async fn ledger_enrollment(
        &self,
        credential: &str,
        owner: &OwnerId,
        conversation: &ConversationId,
    ) -> Result<bool> {
        let mut tx = self
            .owner_scope(credential, owner, conversation, false)
            .await?;
        let value =
            enrollment::enrollment_time(&mut tx, &owner.to_string(), &conversation.to_string())
                .await?
                .is_some();
        tx.commit().await.map_err(unavailable)?;
        Ok(value)
    }

    /// One owner command from the web (owner browser session). An answer or
    /// resume that leaves a continuation pending admits the owner's input and
    /// its window intent in the same transaction, before the receipt is
    /// stored, so a replay returns the final continuation state.
    pub async fn ledger_owner_command(
        &self,
        credential: &str,
        owner: &OwnerId,
        envelope: &LedgerCommandEnvelope,
    ) -> Result<LedgerReceipt> {
        if !envelope.is_valid() {
            return Err(ResourceError::Invalid);
        }
        let mut tx = self.ledger_owner_scope(credential, owner, true).await?;
        let caller = Caller::Owner {
            owner: owner.clone(),
            channel: LedgerChannel::Web,
            source_message: None,
            binding: None,
        };
        let (receipt, woken) = match command::apply_unstored(&mut tx, &caller, envelope).await? {
            command::Applied::Replay(receipt) => (receipt, Vec::new()),
            command::Applied::Fresh(mut fresh) => {
                let woken = continue_web::continue_web(
                    &mut tx,
                    Some(credential),
                    owner,
                    &envelope.command,
                    &mut fresh,
                )
                .await?;
                (fresh.store(&mut tx).await?, woken)
            }
        };
        tx.commit().await.map_err(unavailable)?;
        for conversation in &woken {
            self.changes.wake_inbox(conversation);
        }
        Ok(receipt)
    }

    /// One agent command of the grant's conversation (running Deep turn).
    pub async fn ledger_agent_command(
        &self,
        grant: &str,
        conversation: &ConversationId,
        envelope: &LedgerCommandEnvelope,
    ) -> Result<LedgerReceipt> {
        if !envelope.is_valid() {
            return Err(ResourceError::Invalid);
        }
        let (mut tx, caller) = self.ledger_agent_scope(grant, conversation, true).await?;
        let (receipt, woken) = match command::apply_unstored(&mut tx, &caller, envelope).await? {
            command::Applied::Replay(receipt) => (receipt, Vec::new()),
            command::Applied::Fresh(mut fresh) => {
                // This turn carries an answer of its own chat. One recorded
                // for another chat becomes an input there.
                let elsewhere = match &envelope.command {
                    LedgerCommand::RequestBindMessage(bind) => {
                        let request = rows::load_request(
                            &mut tx,
                            &caller.owner().to_string(),
                            bind.request_id.0,
                        )
                        .await?;
                        request.conversation_id != conversation.0
                    }
                    _ => false,
                };
                let woken = if elsewhere {
                    let owner = caller.owner();
                    continue_web::continue_web(&mut tx, None, owner, &envelope.command, &mut fresh)
                        .await?
                } else {
                    Vec::new()
                };
                (fresh.store(&mut tx).await?, woken)
            }
        };
        if self.goal_completion_pilot.as_deref() == Some(conversation) && !receipt.duplicate {
            for completion in std::iter::once(&receipt).chain(&receipt.changes) {
                goal_completion::follow_up(&mut tx, &caller, conversation, completion).await?;
            }
        }
        tx.commit().await.map_err(unavailable)?;
        for conversation in &woken {
            self.changes.wake_inbox(conversation);
        }
        Ok(receipt)
    }
}
