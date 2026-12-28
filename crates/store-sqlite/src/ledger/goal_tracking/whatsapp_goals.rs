use super::{
    command::Ctx,
    source::{require_adapter_input, NOT_OWNER},
    task_whatsapp::{open_task_count, require_same_adapter},
    *,
};
use crate::{
    intake::{admit_with_request_source_in, IntakeRoute},
    production_runtime::retired_inputs::{
        retire_if_unstarted, InputRetirement, WHATSAPP_GOAL_SOURCE, WHATSAPP_TASK_SOURCE,
    },
    service_credentials::adapter_service,
};
use orkestr_v2_contracts::{ledger::whatsapp_goals::*, InputAuthor, MessageId, MessageInput};

/// A registered source proves one goal command: its own key and words.
const NOT_GOAL_COMMAND: ResourceError = ResourceError::Conflict("ledger_source_not_goal_command");

impl Store {
    async fn whatsapp_goals_scope(
        &self,
        credential: &str,
        owner: &OwnerId,
        conversation: &ConversationId,
        write: bool,
    ) -> Result<(Transaction<'_, Sqlite>, String)> {
        let mut tx = self
            .ledger_session_scope(credential, owner, write, false)
            .await?;
        let service = adapter_service(&mut tx, credential, owner).await?;
        crate::conversation_resources::owned(&mut tx, owner, conversation).await?;
        if !enrolled(&mut tx, &owner.to_string(), &conversation.to_string()).await? {
            return Err(ResourceError::Conflict("ledger_not_enrolled"));
        }
        Ok((tx, service))
    }

    /// The transaction of a command the binding's verified owner sent at
    /// WhatsApp ingress (`message`): Core's in-process goals scope.
    async fn whatsapp_command_goals_scope(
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
        if !enrolled(&mut tx, &owner.to_string(), &conversation.to_string()).await? {
            return Err(ResourceError::Conflict("ledger_not_enrolled"));
        }
        Ok(tx)
    }

    pub async fn ledger_whatsapp_goals(
        &self,
        credential: &str,
        owner: &OwnerId,
        conversation: &ConversationId,
    ) -> Result<WhatsappGoals> {
        let (mut tx, _) = self
            .whatsapp_goals_scope(credential, owner, conversation, false)
            .await?;
        let page = goals_page(&mut tx, owner, conversation).await?;
        tx.commit().await.map_err(unavailable)?;
        Ok(page)
    }

    /// The goals footer summary (the `summary` of the adapter's goals read)
    /// for an owner session, in one read transaction: Core's WhatsApp
    /// egress puts it under a final. `None` when the conversation is not
    /// enrolled in the ledger.
    pub async fn ledger_whatsapp_goals_summary(
        &self,
        credential: &str,
        owner: &OwnerId,
        conversation: &ConversationId,
    ) -> Result<Option<WhatsappGoalsFooter>> {
        let mut tx = self
            .ledger_session_scope(credential, owner, false, false)
            .await?;
        crate::conversation_resources::owned(&mut tx, owner, conversation).await?;
        let summary = if enrolled(&mut tx, &owner.to_string(), &conversation.to_string()).await? {
            Some(goals_page(&mut tx, owner, conversation).await?.footer)
        } else {
            None
        };
        tx.commit().await.map_err(unavailable)?;
        Ok(summary)
    }

    /// The goals page for an owner `/goal` command captured at ingress.
    pub async fn whatsapp_command_goals(
        &self,
        owner: &OwnerId,
        conversation: &ConversationId,
        message: Uuid,
    ) -> Result<WhatsappGoals> {
        let mut tx = self
            .whatsapp_command_goals_scope(owner, conversation, message, false)
            .await?;
        let page = goals_page(&mut tx, owner, conversation).await?;
        tx.commit().await.map_err(unavailable)?;
        Ok(page)
    }

    /// Record the canonical goal action as an owner-authored adapter message
    /// and retire its inbox row in the same transaction, so `/commands` gets
    /// a Core source and no provider turn ever receives it.
    pub async fn ledger_whatsapp_goal_source(
        &self,
        credential: &str,
        owner: &OwnerId,
        conversation: &ConversationId,
        source: &WhatsappGoalSource,
    ) -> Result<(MessageId, bool)> {
        if !source.is_valid() {
            return Err(ResourceError::Invalid);
        }
        let (mut tx, service) = self
            .whatsapp_goals_scope(credential, owner, conversation, true)
            .await?;
        let input = MessageInput {
            client_message_id: goal_source_key(&source.command_id),
            text: source_text(&source.command),
        };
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
            // Same key, different words: a changed registration.
            orkestr_v2_application::StoreError::Conflict => {
                ResourceError::Conflict("ledger_source_key_conflict")
            }
            other => unavailable(other),
        })?;
        let message = admission.receipt.message_id;
        if admission.duplicate {
            require_same_adapter(&mut tx, &owner.to_string(), message.0, &service).await?;
            if retirement_reason(&mut tx, &owner.to_string(), message.0)
                .await?
                .as_deref()
                != Some(WHATSAPP_GOAL_SOURCE)
            {
                return Err(ResourceError::Conflict("ledger_source_key_conflict"));
            }
        } else if retire_if_unstarted(
            &mut tx,
            owner,
            conversation,
            &message,
            &input.client_message_id,
            WHATSAPP_GOAL_SOURCE,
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

    pub async fn ledger_whatsapp_goal_command(
        &self,
        credential: &str,
        owner: &OwnerId,
        conversation: &ConversationId,
        envelope: &WhatsappGoalCommandEnvelope,
    ) -> Result<WhatsappGoalReceipt> {
        if !envelope.is_valid() {
            return Err(ResourceError::Invalid);
        }
        let (mut tx, service) = self
            .whatsapp_goals_scope(credential, owner, conversation, true)
            .await?;
        let receipt = goal_command(
            &mut tx,
            owner,
            &conversation.to_string(),
            envelope,
            GoalSource::Adapter(&service),
        )
        .await?;
        tx.commit().await.map_err(unavailable)?;
        Ok(receipt)
    }

    /// One owner goal change whose source is the `/goal` command message
    /// itself (`message`), captured at ingress. The command ID keeps the
    /// change idempotent exactly like the adapter route.
    pub async fn whatsapp_command_goal_change(
        &self,
        owner: &OwnerId,
        conversation: &ConversationId,
        message: Uuid,
        envelope: &WhatsappGoalCommandEnvelope,
    ) -> Result<WhatsappGoalReceipt> {
        if !envelope.is_valid() || envelope.source_message_id != message {
            return Err(ResourceError::Invalid);
        }
        let mut tx = self
            .whatsapp_command_goals_scope(owner, conversation, message, true)
            .await?;
        let receipt = goal_command(
            &mut tx,
            owner,
            &conversation.to_string(),
            envelope,
            GoalSource::Command,
        )
        .await?;
        tx.commit().await.map_err(unavailable)?;
        Ok(receipt)
    }
}

async fn goals_page(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &OwnerId,
    conversation: &ConversationId,
) -> Result<WhatsappGoals> {
    let owner = owner.to_string();
    let conversation = conversation.to_string();
    let now = now_ms();
    let page = goals::list(tx, &owner, &conversation, now).await?;
    let goals: Vec<_> = page
        .goals
        .into_iter()
        .enumerate()
        .map(|(index, goal)| project_goal(index as u32 + 1, goal))
        .collect();
    // Goal directions are ledger request cards too. Count each open card
    // once, including cards whose answers must be given in the web UI.
    let numbers: Vec<i64> = sqlx::query_scalar(
        "SELECT number FROM ledger_requests WHERE owner_id=? AND conversation_id=?
         AND state='open' AND (expires_ms IS NULL OR expires_ms>?) ORDER BY number",
    )
    .bind(&owner)
    .bind(&conversation)
    .bind(now)
    .fetch_all(&mut **tx)
    .await
    .map_err(unavailable)?;
    let footer = WhatsappGoalsFooter {
        main_goal: goals.first().map(|goal| WhatsappMainGoal {
            n: goal.n,
            title: goal.title.clone(),
            progress_text: goal.progress.clone(),
        }),
        extra_goals: goals.len().saturating_sub(1),
        open_decisions: numbers.len(),
        decision_refs: numbers.into_iter().map(request_ref).collect(),
        open_tasks: open_task_count(tx, &owner, &conversation).await?,
    };
    Ok(WhatsappGoals {
        goals,
        footer,
        goals_enabled: page.goals_enabled,
    })
}

/// Where a goal change's source message came from.
enum GoalSource<'a> {
    /// An adapter input, scoped to the adapter's service credential.
    Adapter(&'a str),
    /// The owner's command message captured at ingress.
    Command,
}

async fn goal_command(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &OwnerId,
    conversation: &str,
    envelope: &WhatsappGoalCommandEnvelope,
    source: GoalSource<'_>,
) -> Result<WhatsappGoalReceipt> {
    let caller = Caller::Owner {
        owner: owner.clone(),
        channel: LedgerChannel::Whatsapp,
        source_message: Some(envelope.source_message_id),
        binding: None,
    };
    let ctx = Ctx {
        caller: &caller,
        command_id: &envelope.command_id,
        owner: owner.to_string(),
        now: now_ms(),
    };
    let message = envelope.source_message_id;
    let adapter_input = match source {
        GoalSource::Adapter(service) => {
            let found = owner_message(tx, &ctx.owner, conversation, message).await?;
            require_adapter_input(&found)?;
            found.require_adapter_credential(service)?;
            if found.accepted_ms.is_none() {
                return Err(NOT_OWNER);
            }
            registered_proof(tx, &ctx.owner, message, envelope).await?;
            Some(found)
        }
        GoalSource::Command => None,
    };
    let source_id = message.to_string();
    let digest = crate::digest(
        &serde_json::to_string(&(conversation, &source_id, &envelope.command))
            .map_err(unavailable)?,
    );
    if let Some(replay) = replay_goal(tx, &ctx, &source_id, &digest).await? {
        return Ok(replay);
    }
    // Like the request binder, refuse inputs superseded before apply.
    // Revision notices themselves are outside the goals command API.
    let current = match adapter_input {
        Some(found) => binding_input(tx, &ctx.owner, conversation, message, found)
            .await?
            .is_some_and(|input| input.edit_notice.is_none()),
        None => !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM message_revisions WHERE target_message_id=?)",
        )
        .bind(&source_id)
        .fetch_one(&mut **tx)
        .await
        .map_err(unavailable)?,
    };
    if !current {
        return Err(NOT_OWNER);
    }
    let receipt = goals::apply_whatsapp(tx, &ctx, conversation, &envelope.command).await?;
    sqlx::query(
        "INSERT INTO ledger_whatsapp_goal_receipts
           (owner_id,conversation_id,source_message_id,command_id,digest,receipt)
         VALUES(?,?,?,?,?,?)",
    )
    .bind(&ctx.owner)
    .bind(conversation)
    .bind(&source_id)
    .bind(ctx.command_id)
    .bind(&digest)
    .bind(serde_json::to_string(&receipt).map_err(unavailable)?)
    .execute(&mut **tx)
    .await
    .map_err(unavailable)?;
    Ok(receipt)
}

/// The canonical owner words of a registered goal source, for example
/// `goal 2 edit title "New title"`. Text fields are JSON-quoted, so two
/// different valid commands never share a text.
pub(super) fn source_text(command: &WhatsappGoalCommand) -> String {
    use WhatsappGoalCommandKind::*;
    let target = match (command.goal_n, command.goal_id) {
        (Some(n), _) => n.to_string(),
        (None, Some(id)) => id.to_string(),
        (None, None) => String::new(),
    };
    let mut text = match command.kind {
        Add => "goal add".to_owned(),
        Edit => format!("goal {target} edit"),
        Pause => format!("goal {target} pause"),
        Resume => format!("goal {target} resume"),
        Done => format!("goal {target} done"),
        MakeMain => format!("goal {target} first"),
        Reorder => "goal order".to_owned(),
    };
    let quoted = |value: &str| serde_json::Value::from(value).to_string();
    if let Some(title) = &command.title {
        text.push_str(" title ");
        text.push_str(&quoted(title));
    }
    if let Some(done_when) = &command.done_when {
        text.push_str(" done when ");
        text.push_str(&quoted(done_when));
    }
    if let Some(target) = &command.target {
        text.push_str(" target ");
        text.push_str(&quoted(target));
    }
    if let Some(due) = &command.due {
        text.push_str(" by ");
        text.push_str(&quoted(due));
    }
    for selector in command.order.iter().flatten() {
        text.push(' ');
        text.push_str(&match selector {
            WhatsappGoalSelector::Number(n) => n.to_string(),
            WhatsappGoalSelector::Id(id) => id.to_string(),
        });
    }
    text
}

fn goal_source_key(command_id: &uuid::Uuid) -> String {
    format!("{WHATSAPP_GOAL_SOURCE}:{command_id}")
}

async fn retirement_reason(c: &mut Conn, owner: &str, message: Uuid) -> Result<Option<String>> {
    sqlx::query_scalar(
        "SELECT reason FROM owner_input_retirements WHERE owner_id=? AND message_id=?",
    )
    .bind(owner)
    .bind(message.to_string())
    .fetch_optional(c)
    .await
    .map_err(unavailable)
}

/// A registered goal source authorizes exactly the command it was registered
/// for, and a task source never authorizes a goal change. Other admitted
/// owner messages keep the general source rules.
async fn registered_proof(
    c: &mut Conn,
    owner: &str,
    message: Uuid,
    envelope: &WhatsappGoalCommandEnvelope,
) -> Result<()> {
    match retirement_reason(&mut *c, owner, message).await?.as_deref() {
        Some(WHATSAPP_GOAL_SOURCE) => {}
        Some(WHATSAPP_TASK_SOURCE) => return Err(NOT_GOAL_COMMAND),
        _ => return Ok(()),
    }
    let (key, text): (String, String) =
        sqlx::query_as("SELECT request_key,text FROM messages WHERE id=? AND owner_id=?")
            .bind(message.to_string())
            .bind(owner)
            .fetch_one(c)
            .await
            .map_err(unavailable)?;
    let expected_key = Uuid::parse_str(&envelope.command_id)
        .ok()
        .map(|id| goal_source_key(&id));
    if expected_key.as_deref() != Some(key.as_str()) || text != source_text(&envelope.command) {
        return Err(NOT_GOAL_COMMAND);
    }
    Ok(())
}

async fn replay_goal(
    c: &mut Conn,
    ctx: &Ctx<'_>,
    source: &str,
    digest: &str,
) -> Result<Option<WhatsappGoalReceipt>> {
    // When the two keys point to different prior commands, the command ID
    // collision takes precedence. In all cases the original receipt is frozen.
    let row: Option<(bool, String, String)> = sqlx::query_as(
        "SELECT command_id=?2 AS same_key,digest,receipt FROM ledger_whatsapp_goal_receipts
         WHERE owner_id=?1 AND (command_id=?2 OR source_message_id=?3)
         ORDER BY same_key DESC LIMIT 1",
    )
    .bind(&ctx.owner)
    .bind(ctx.command_id)
    .bind(source)
    .fetch_optional(c)
    .await
    .map_err(unavailable)?;
    let Some((same_key, stored, receipt)) = row else {
        return Ok(None);
    };
    if stored != digest {
        return Err(ResourceError::Conflict(if same_key {
            "ledger_command_conflict"
        } else {
            "ledger_source_conflict"
        }));
    }
    let mut receipt: WhatsappGoalReceipt = serde_json::from_str(&receipt).map_err(unavailable)?;
    receipt.duplicate = true;
    Ok(Some(receipt))
}

fn project_goal(n: u32, goal: LedgerGoal) -> WhatsappGoal {
    // The limit uses the recorded status, also while a linked task is paused.
    let status = goal
        .recorded
        .as_ref()
        .map_or(goal.state.status, |recorded| recorded.status);
    let decision_ref = goal
        .pending_decision
        .filter(|request| request.state == RequestState::Open)
        .map(|request| request.short_ref);
    WhatsappGoal {
        n,
        id: goal.id,
        title: goal.state.title,
        done_when: goal.state.objective,
        target: goal.state.target,
        due: goal.state.due,
        pace: goal.pace,
        status: match status {
            GoalStatus::Paused => WhatsappGoalStatus::Paused,
            GoalStatus::Done => WhatsappGoalStatus::Done,
            // Whatever counts against the limit is shown as active.
            GoalStatus::Active | GoalStatus::Failed | GoalStatus::Unknown => {
                WhatsappGoalStatus::Active
            }
        },
        progress_text: goal.state.progress.clone(),
        progress: goal.state.progress,
        next_step: goal.state.next_recommendation,
        decision_needed: decision_ref.is_some(),
        decision_ref,
        owner_set: goal.state.owner_authored,
        updated_ms: goal.updated_ms,
    }
}
