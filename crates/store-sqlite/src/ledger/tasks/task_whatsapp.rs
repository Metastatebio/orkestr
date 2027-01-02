//! Adapter-only task reads and owner-proven WhatsApp status commands.
use super::command::Ctx;
use super::source::{require_adapter_input, task_input};
use super::task_links::numbered_goals;
use super::*;
use crate::{
    intake::{admit_with_request_source_in, IntakeRoute},
    production_runtime::retired_inputs::{
        retire_if_unstarted, InputRetirement, WHATSAPP_TASK_SOURCE,
    },
    service_credentials::adapter_service,
};
use orkestr_v2_contracts::{
    task_center::{idle_task_label, TaskCenterState},
    InputAuthor, MessageId, MessageInput,
};
use sqlx::Row;

#[path = "task_whatsapp/wait_text.rs"]
pub(crate) mod wait_text;

pub(super) async fn require_same_adapter(
    c: &mut Conn,
    owner: &str,
    message: Uuid,
    service: &str,
) -> Result<()> {
    let same_adapter: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM message_request_sources
         WHERE owner_id=? AND message_id=? AND service_credential_id=?)",
    )
    .bind(owner)
    .bind(message.to_string())
    .bind(service)
    .fetch_one(c)
    .await
    .map_err(unavailable)?;
    if !same_adapter {
        return Err(ResourceError::Unauthorized);
    }
    Ok(())
}

impl Store {
    async fn whatsapp_task_scope(
        &self,
        credential: &str,
        owner: &OwnerId,
        conversation: &ConversationId,
        write: bool,
    ) -> Result<(Transaction<'_, Sqlite>, String)> {
        let mut tx = self
            .owner_scope(credential, owner, conversation, write)
            .await?;
        let service = adapter_service(&mut tx, credential, owner).await?;
        Ok((tx, service))
    }

    /// The transaction of a command the binding's verified owner sent at
    /// WhatsApp ingress (`message`): Core's in-process tasks scope.
    async fn whatsapp_command_task_scope(
        &self,
        owner: &OwnerId,
        conversation: &ConversationId,
        message: Uuid,
        write: bool,
    ) -> Result<Transaction<'_, Sqlite>> {
        let mut tx = self
            .pool
            .begin_with(if write { "BEGIN IMMEDIATE" } else { "BEGIN" })
            .await
            .map_err(unavailable)?;
        if !crate::whatsapp_ingress::command::owner_command(&mut tx, owner, conversation, message)
            .await
            .map_err(unavailable)?
        {
            return Err(ResourceError::Unauthorized);
        }
        crate::conversation_resources::owned(&mut tx, owner, conversation).await?;
        Ok(tx)
    }

    pub async fn ledger_whatsapp_tasks(
        &self,
        credential: &str,
        owner: &OwnerId,
        conversation: &ConversationId,
    ) -> Result<WhatsappOpenTasks> {
        let (mut tx, _) = self
            .whatsapp_task_scope(credential, owner, conversation, false)
            .await?;
        let summary = open_tasks(&mut tx, owner, conversation).await?;
        tx.commit().await.map_err(unavailable)?;
        Ok(summary)
    }

    /// The open tasks for an owner `/tasks` command captured at ingress.
    pub async fn whatsapp_command_tasks(
        &self,
        owner: &OwnerId,
        conversation: &ConversationId,
        message: Uuid,
    ) -> Result<WhatsappOpenTasks> {
        let mut tx = self
            .whatsapp_command_task_scope(owner, conversation, message, false)
            .await?;
        let summary = open_tasks(&mut tx, owner, conversation).await?;
        tx.commit().await.map_err(unavailable)?;
        Ok(summary)
    }

    pub async fn ledger_whatsapp_task_source(
        &self,
        credential: &str,
        owner: &OwnerId,
        conversation: &ConversationId,
        source: &WhatsappTaskSource,
    ) -> Result<(MessageId, bool)> {
        if source.command_id.is_nil() || source.task_n <= 0 {
            return Err(ResourceError::Invalid);
        }
        let (mut tx, service) = self
            .whatsapp_task_scope(credential, owner, conversation, true)
            .await?;
        let verb = match source.kind {
            WhatsappTaskCommandKind::Done => "done",
            WhatsappTaskCommandKind::Drop => "drop",
        };
        let input = MessageInput {
            client_message_id: format!("{WHATSAPP_TASK_SOURCE}:{}", source.command_id),
            text: format!("{verb} {}", task_ref(source.task_n)),
        };
        // Record normal adapter provenance and retire the inbox row in the same
        // transaction so a provider never sees a queued source.
        let admission = admit_with_request_source_in(
            &mut tx,
            owner,
            conversation,
            &input,
            None,
            None,
            None,
            Some(InputAuthor::Owner),
            Some(credential),
            None,
            false,
            IntakeRoute::Messages,
            None,
        )
        .await
        .map_err(|error| match error {
            orkestr_v2_application::StoreError::Conflict => {
                ResourceError::Conflict("ledger_source_key_conflict")
            }
            other => unavailable(other),
        })?;
        let message = admission.receipt.message_id;
        if admission.duplicate {
            require_same_adapter(&mut tx, &owner.to_string(), message.0, &service).await?;
            let registered: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM owner_input_retirements WHERE message_id=? AND reason=?)",
            )
            .bind(message.to_string())
            .bind(WHATSAPP_TASK_SOURCE)
            .fetch_one(&mut *tx)
            .await
            .map_err(unavailable)?;
            if !registered {
                return Err(ResourceError::Conflict("ledger_source_key_conflict"));
            }
        } else if retire_if_unstarted(
            &mut tx,
            owner,
            conversation,
            &message,
            &input.client_message_id,
            WHATSAPP_TASK_SOURCE,
        )
        .await
        .map_err(unavailable)?
            != InputRetirement::Retired
        {
            return Err(ResourceError::Unavailable);
        }
        tx.commit().await.map_err(unavailable)?;
        if !admission.duplicate {
            self.changes.wake_inbox(conversation);
        }
        Ok((message, admission.duplicate))
    }

    pub async fn ledger_whatsapp_task_command(
        &self,
        credential: &str,
        owner: &OwnerId,
        conversation: &ConversationId,
        cmd: &WhatsappTaskCommand,
    ) -> Result<LedgerReceipt> {
        if !valid_ledger_key(&cmd.command_id) || cmd.source_message_id.is_nil() || cmd.task_n <= 0 {
            return Err(ResourceError::Invalid);
        }
        let (mut tx, service) = self
            .whatsapp_task_scope(credential, owner, conversation, true)
            .await?;
        let me = owner.to_string();
        let here = conversation.to_string();
        let found = owner_message(&mut tx, &me, &here, cmd.source_message_id).await?;
        require_adapter_input(&found)?;
        require_same_adapter(&mut tx, &me, cmd.source_message_id, &service).await?;
        let receipt = task_command(&mut tx, owner, &here, cmd, found, TaskSource::Adapter).await?;
        tx.commit().await.map_err(unavailable)?;
        if receipt.applied {
            self.changes.wake_inbox(conversation);
        }
        Ok(receipt)
    }

    /// One owner task change whose source is the `/task` command message
    /// itself (`message`), captured at ingress. The command ID keeps the
    /// change idempotent exactly like the adapter route.
    pub async fn whatsapp_command_task_change(
        &self,
        owner: &OwnerId,
        conversation: &ConversationId,
        message: Uuid,
        cmd: &WhatsappTaskCommand,
    ) -> Result<LedgerReceipt> {
        if !valid_ledger_key(&cmd.command_id) || cmd.source_message_id != message || cmd.task_n <= 0
        {
            return Err(ResourceError::Invalid);
        }
        let mut tx = self
            .whatsapp_command_task_scope(owner, conversation, message, true)
            .await?;
        let here = conversation.to_string();
        let found = owner_message(&mut tx, &owner.to_string(), &here, message).await?;
        let receipt = task_command(&mut tx, owner, &here, cmd, found, TaskSource::Command).await?;
        tx.commit().await.map_err(unavailable)?;
        if receipt.applied {
            self.changes.wake_inbox(conversation);
        }
        Ok(receipt)
    }
}

/// Where a task change's source message came from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TaskSource {
    /// A `done T-n` source the adapter created.
    Adapter,
    /// The owner's `/task N done|drop` command captured at ingress.
    Command,
}

/// `/task N done|drop` as the goals and tasks command parses it.
fn command_task(text: &str) -> Option<(WhatsappTaskCommandKind, i64)> {
    let space = crate::whatsapp_ingress::command::py_space;
    let words: Vec<&str> = text.split(space).filter(|word| !word.is_empty()).collect();
    let [route, number, verb] = words.as_slice() else {
        return None;
    };
    let digits = (1..=19).contains(&number.len()) && number.bytes().all(|b| b.is_ascii_digit());
    let number: i64 = number.parse().ok().filter(|n| digits && *n > 0)?;
    if !route.eq_ignore_ascii_case("/task") {
        return None;
    }
    let kind = if verb.eq_ignore_ascii_case("done") {
        WhatsappTaskCommandKind::Done
    } else if verb.eq_ignore_ascii_case("drop") {
        WhatsappTaskCommandKind::Drop
    } else {
        return None;
    };
    Some((kind, number))
}

async fn task_command(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &OwnerId,
    here: &str,
    cmd: &WhatsappTaskCommand,
    found: super::source::OwnerMessage,
    source: TaskSource,
) -> Result<LedgerReceipt> {
    let me = owner.to_string();
    let scope = format!("whatsapp-task:{here}");
    let digest = crate::digest(&serde_json::to_string(cmd).map_err(unavailable)?);
    if let Some(receipt) = replay(tx, &me, &scope, &cmd.command_id, &digest).await? {
        return Ok(receipt);
    }
    let consumed = sqlx::query(
        "INSERT INTO ledger_message_links(owner_id,message_id,conversation_id,binding,considered_ms)
         VALUES(?,?,?,'none',?) ON CONFLICT(owner_id,message_id) DO NOTHING",
    )
    .bind(&me)
    .bind(cmd.source_message_id.to_string())
    .bind(here)
    .bind(now_ms())
    .execute(&mut **tx)
    .await
    .map_err(unavailable)?
    .rows_affected();
    if consumed == 0 {
        return Err(ResourceError::Conflict("ledger_source_already_used"));
    }
    let input = task_input(tx, cmd.source_message_id, &found)
        .await?
        .ok_or(ResourceError::Conflict("ledger_source_not_owner"))?;
    let parsed = match source {
        TaskSource::Adapter => super::whatsapp_binding::task_command(&input.text),
        TaskSource::Command => found
            .captured_whatsapp_command()
            .and_then(|command| command_task(&command.text)),
    };
    if parsed != Some((cmd.kind, cmd.task_n)) {
        return Err(ResourceError::Conflict("ledger_source_not_task_command"));
    }
    let task: Option<(String, i64)> = sqlx::query_as(
        "SELECT id,revision FROM ledger_tasks WHERE owner_id=? AND conversation_id=? AND number=? AND created_ms<=?",
    ).bind(&me).bind(here).bind(cmd.task_n).bind(input.accepted_ms.unwrap_or_default())
        .fetch_optional(&mut **tx).await.map_err(unavailable)?;
    let (id, revision) = task.ok_or(ResourceError::NotFound)?;
    let caller = Caller::Owner {
        owner: owner.clone(),
        channel: LedgerChannel::Whatsapp,
        source_message: Some(cmd.source_message_id),
        binding: None,
    };
    let ctx = Ctx {
        caller: &caller,
        command_id: &cmd.command_id,
        owner: me,
        now: now_ms(),
    };
    let (mut receipt, _) = super::task_owner::edit(
        tx,
        &ctx,
        &TaskOwnerEdit {
            task_id: LedgerTaskId(Uuid::parse_str(&id).map_err(unavailable)?),
            expected_revision: revision,
            title: None,
            status: Some(match cmd.kind {
                WhatsappTaskCommandKind::Done => OwnerTaskStatus::Done,
                WhatsappTaskCommandKind::Drop => OwnerTaskStatus::Dropped,
            }),
            outcome: None,
            done_when: None,
            due_ms: None,
            goal_id: None,
        },
    )
    .await?;
    receipt.event_sequence = event_sequence(tx, &ctx.owner).await?;
    store_receipt(tx, &ctx.owner, &scope, &digest, &receipt, ctx.now).await?;
    Ok(receipt)
}

async fn open_tasks(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &OwnerId,
    conversation: &ConversationId,
) -> Result<WhatsappOpenTasks> {
    let me = owner.to_string();
    let here = conversation.to_string();
    let rows = sqlx::query(&format!(
        "{} WHERE t.owner_id=? AND t.conversation_id=? AND t.lifecycle IN {OPEN_TASK_STATES} ORDER BY t.number",
        rows::TASK_SELECT,
    )).bind(&me).bind(&here).fetch_all(&mut **tx).await.map_err(unavailable)?;
    let links: std::collections::BTreeMap<String, i64> =
        sqlx::query_as::<_, (String, i64)>(&format!(
            "WITH numbered AS ({})
         SELECT l.task_id,n.number FROM numbered n JOIN ledger_task_goal_links l
         ON l.goal_id=n.id AND l.owner_id=?1",
            numbered_goals(),
        ))
        .bind(&me)
        .bind(&here)
        .fetch_all(&mut **tx)
        .await
        .map_err(unavailable)?
        .into_iter()
        .collect();
    let now = now_ms();
    let mut statuses = task_center::open_task_statuses(tx, &me, &here, now).await?;
    let mut summary = WhatsappOpenTasks {
        tasks: Vec::with_capacity(rows.len()),
        open_count: rows.len() as u64,
        waiting_count: 0,
        idle_count: 0,
        stalled_count: 0,
        due_count: 0,
    };
    for row in &rows {
        let task = rows::task(row)?;
        let t_number = row.try_get("number").map_err(unavailable)?;
        let due_ms = task.deadline_ms;
        let due = due_ms.is_some_and(|due| due <= now);
        let status = statuses
            .remove(&t_number)
            .ok_or(ResourceError::Unavailable)?;
        let state = if due {
            WhatsappTaskState::Due
        } else {
            match status.state {
                TaskCenterState::Working => WhatsappTaskState::Working,
                TaskCenterState::Waiting => WhatsappTaskState::Waiting,
                TaskCenterState::Stalled => WhatsappTaskState::Stalled,
                TaskCenterState::NeedsYou | TaskCenterState::ReadyForReview => {
                    WhatsappTaskState::NeedsYou
                }
                _ if task.lifecycle == TaskLifecycle::Planned => WhatsappTaskState::Planned,
                _ => WhatsappTaskState::Idle,
            }
        };
        summary.due_count += u64::from(due);
        summary.waiting_count += u64::from(status.state == TaskCenterState::Waiting);
        summary.idle_count += u64::from(status.state == TaskCenterState::Idle);
        summary.stalled_count += u64::from(status.state == TaskCenterState::Stalled);
        let waiting_reason = status.wait_label.as_deref().and_then(wait_text::sanitize);
        let status_label = match status.state {
            TaskCenterState::Idle => {
                wait_text::sanitize(&idle_task_label(status.next_step.as_deref()))
            }
            TaskCenterState::Working => Some("Working".into()),
            TaskCenterState::Waiting => waiting_reason.clone(),
            _ => None,
        };
        summary.tasks.push(WhatsappOpenTask {
            t_number,
            title: task.title,
            goal_n: links.get(&task.id.to_string()).copied(),
            state,
            due_ms,
            status_label,
            resume_condition: None,
            waiting_reason,
        });
    }
    Ok(summary)
}

const OPEN_TASK_STATES: &str = "('planned','active')";

pub(super) async fn open_task_count(c: &mut Conn, owner: &str, conversation: &str) -> Result<u64> {
    let count: i64 = sqlx::query_scalar(&format!(
        "SELECT count(*) FROM ledger_tasks
         WHERE owner_id=? AND conversation_id=? AND lifecycle IN {OPEN_TASK_STATES}",
    ))
    .bind(owner)
    .bind(conversation)
    .fetch_one(c)
    .await
    .map_err(unavailable)?;
    u64::try_from(count).map_err(unavailable)
}
