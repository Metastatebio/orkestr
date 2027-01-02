//! An unpublished information question is a scoped command receipt. It is
//! never an answerable request until the exact reply and outbox commit.
use super::{command::Ctx, rows::load_task, *};

pub(super) const CAP: i64 = 3;

#[cfg(test)]
#[path = "staged_question_tests.rs"]
pub(super) mod tests;

pub(super) async fn stage(
    c: &mut Conn,
    ctx: &Ctx<'_>,
    draft: &RequestOpen,
) -> Result<LedgerReceipt> {
    let Caller::Agent {
        conversation,
        run_id,
        ..
    } = ctx.caller
    else {
        return Err(ResourceError::Unauthorized);
    };
    let here = conversation.to_string();
    ctx.enter(c, &here).await?;
    if super::request_adoption::reserved_key(&draft.request_key) {
        return Err(ResourceError::Conflict(
            "ledger_question_source_key_reserved",
        ));
    }
    if draft.expires_ms.is_some_and(|expires| expires <= ctx.now) {
        return Err(ResourceError::Conflict("ledger_question_expired"));
    }
    let task_id = draft.task_id.ok_or(ResourceError::Invalid)?;
    let task = load_task(c, &ctx.owner, task_id.0).await?;
    if task.conversation_id != conversation.0 {
        return Err(ResourceError::NotFound);
    }
    if task.lifecycle.is_closed() || task.control != TaskControl::Enabled {
        return Err(ResourceError::Conflict("ledger_task_unavailable"));
    }
    let goal_id = task_links::goal_for_task(c, &ctx.owner, &task.id.to_string())
        .await?
        .ok_or(ResourceError::Conflict("ledger_question_goal_required"))?;
    let goal_revision = active_goal_revision(c, &ctx.owner, &here, goal_id)
        .await?
        .ok_or(ResourceError::Conflict("ledger_question_goal_inactive"))?;
    if request_exists(c, &ctx.owner, &here, &draft.request_key).await? {
        return Err(ResourceError::Conflict("ledger_question_already_open"));
    }
    let scope = ctx.caller.scope();
    let previous: Option<String> = sqlx::query_scalar(
        "SELECT json_extract(receipt,'$.staged_question') FROM ledger_command_receipts
         WHERE owner_id=? AND scope=? AND kind='request.stage'
         AND json_extract(receipt,'$.applied')=1
         AND json_extract(receipt,'$.staged_question.draft.request_key')=?
         ORDER BY created_ms DESC,rowid DESC LIMIT 1",
    )
    .bind(&ctx.owner)
    .bind(&scope)
    .bind(&draft.request_key)
    .fetch_optional(&mut *c)
    .await
    .map_err(unavailable)?;
    let mut receipt = ctx.receipt("request.stage");
    let (id, number) = if let Some(previous) = previous {
        let prior: StagedQuestion = serde_json::from_str(&previous).map_err(unavailable)?;
        if prior.draft != *draft || prior.goal_id != goal_id {
            return Err(ResourceError::Conflict("ledger_staged_question_conflict"));
        }
        if prior.run_id == *run_id {
            if prior.task_revision != task.revision || prior.goal_revision != goal_revision {
                return Err(ResourceError::Conflict("ledger_staged_question_conflict"));
            }
            receipt.staged_question = Some(Box::new(prior));
            receipt.note = Some("already_staged".into());
            return Ok(receipt);
        }
        let terminal: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM production_runs
             WHERE id=? AND owner_id=? AND conversation_id=?
             AND state IN ('succeeded','failed','blocked','cancelled'))",
        )
        .bind(prior.run_id.to_string())
        .bind(&ctx.owner)
        .bind(&here)
        .fetch_one(&mut *c)
        .await
        .map_err(unavailable)?;
        if !terminal {
            return Err(ResourceError::Conflict(
                "ledger_question_publication_pending",
            ));
        }
        (prior.id, prior.number)
    } else {
        (
            LedgerRequestId(Uuid::new_v4()),
            next_number(c, true, &ctx.owner).await?,
        )
    };
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM ledger_command_receipts WHERE owner_id=? AND scope=?
         AND kind='request.stage' AND json_extract(receipt,'$.applied')=1
         AND json_extract(receipt,'$.staged_question.run_id')=?",
    )
    .bind(&ctx.owner)
    .bind(&scope)
    .bind(run_id.to_string())
    .fetch_one(&mut *c)
    .await
    .map_err(unavailable)?;
    if count >= CAP {
        return Err(ResourceError::Conflict("ledger_staged_question_limit"));
    }
    ctx.link(c, task_id).await?;
    ctx.log()
        .append(c, &here, "request", &id.to_string(), 0, "request.staged")
        .await?;
    receipt.applied = true;
    receipt.staged_question = Some(Box::new(StagedQuestion {
        id,
        number,
        run_id: *run_id,
        goal_id,
        goal_revision,
        task_revision: task.revision,
        draft: draft.clone(),
    }));
    Ok(receipt)
}

async fn request_exists(c: &mut Conn, owner: &str, conversation: &str, key: &str) -> Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM ledger_requests
         WHERE owner_id=? AND conversation_id=? AND request_key=?)",
    )
    .bind(owner)
    .bind(conversation)
    .bind(key)
    .fetch_one(c)
    .await
    .map_err(unavailable)
}

/// A prepared key keeps its identity until publication or explicit repair.
/// Immediate publication must not allocate a second request or post for it.
pub(super) async fn reserved(
    c: &mut Conn,
    owner: &str,
    conversation: &str,
    key: &str,
) -> Result<Option<StagedQuestion>> {
    let value: Option<String> = sqlx::query_scalar(
        "SELECT json_extract(receipt,'$.staged_question') FROM ledger_command_receipts
         WHERE owner_id=? AND scope=? AND kind='request.stage'
         AND json_extract(receipt,'$.applied')=1
         AND json_extract(receipt,'$.staged_question.draft.request_key')=?
         ORDER BY created_ms DESC,rowid DESC LIMIT 1",
    )
    .bind(owner)
    .bind(format!("agent:{conversation}"))
    .bind(key)
    .fetch_optional(c)
    .await
    .map_err(unavailable)?;
    value
        .map(|value| serde_json::from_str(&value).map_err(unavailable))
        .transpose()
}

/// Reconcile a failed acceptance-side publication using its accepted source.
/// This preserves the staged ID and number and never sends the question again.
pub(super) async fn recover(
    c: &mut Conn,
    ctx: &Ctx<'_>,
    conversation: &str,
    staged: &StagedQuestion,
    source: &RequestSourceRef,
) -> Result<()> {
    let sources =
        crate::production_runtime::accepted_question_sources(c, &ctx.owner, &[staged.run_id])
            .await
            .map_err(unavailable)?;
    let here: Uuid = conversation.parse().map_err(unavailable)?;
    let Some((_, anchor, _)) = sources.get(&staged.run_id).filter(|(own, anchor, text)| {
        source.kind == RequestSourceKind::Result
            && *own == here
            && anchor.completion_event_id.0 == source.id
            && matches_question(text, staged)
    }) else {
        return Err(ResourceError::Conflict(
            "ledger_question_source_unavailable",
        ));
    };
    // What he wrote may already answer it, and is never bound afterwards.
    if super::unrecorded_question::owner_wrote(c, conversation, anchor).await? {
        return Err(ResourceError::Conflict("ledger_question_owner_wrote_since"));
    }
    publish(
        c,
        &OwnerId(ctx.owner.parse().map_err(unavailable)?),
        &ConversationId(here),
        staged.run_id,
    )
    .await?;
    let found: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM ledger_requests WHERE owner_id=? AND conversation_id=? AND id=?)",
    ).bind(&ctx.owner).bind(conversation).bind(staged.id.to_string())
        .fetch_one(c).await.map_err(unavailable)?;
    if !found {
        return Err(ResourceError::Conflict(
            "ledger_question_publication_unverified",
        ));
    }
    Ok(())
}

pub(super) async fn active_goal_revision(
    c: &mut Conn,
    owner: &str,
    conversation: &str,
    goal: LedgerGoalId,
) -> Result<Option<i64>> {
    sqlx::query_scalar(
        "SELECT g.revision FROM ledger_goals g JOIN ledger_goal_settings s
         USING(owner_id,conversation_id) WHERE g.owner_id=? AND g.conversation_id=? AND g.id=?
         AND json_extract(g.state,'$.status')='active'",
    )
    .bind(owner)
    .bind(conversation)
    .bind(goal.to_string())
    .fetch_optional(c)
    .await
    .map_err(unavailable)
}

pub(crate) async fn publish(
    c: &mut Conn,
    owner: &OwnerId,
    conversation: &ConversationId,
    run: Uuid,
) -> Result<()> {
    #[cfg(test)]
    if !sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='ledger_command_receipts')",
    ).fetch_one(&mut *c).await.map_err(unavailable)? {
        return Ok(());
    }
    let me = owner.to_string();
    let here = conversation.to_string();
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT command_id,json_extract(receipt,'$.staged_question') FROM ledger_command_receipts
         WHERE owner_id=? AND scope=? AND kind='request.stage'
         AND json_extract(receipt,'$.applied')=1
         AND json_extract(receipt,'$.staged_question.run_id')=?
         ORDER BY created_ms, rowid LIMIT ?",
    )
    .bind(&me)
    .bind(format!("agent:{here}"))
    .bind(run.to_string())
    .bind(CAP)
    .fetch_all(&mut *c)
    .await
    .map_err(unavailable)?;
    if rows.is_empty() {
        return Ok(());
    }
    let sources = crate::production_runtime::accepted_question_sources(c, &me, &[run])
        .await
        .map_err(unavailable)?;
    let input: String = sqlx::query_scalar(
        "SELECT message_id FROM production_runs WHERE id=? AND owner_id=? AND conversation_id=?
         AND role='deep' AND deep_slot=0 AND state='succeeded'",
    )
    .bind(run.to_string())
    .bind(&me)
    .bind(&here)
    .fetch_one(&mut *c)
    .await
    .map_err(unavailable)?;
    let caller = Caller::Agent {
        owner: owner.clone(),
        conversation: conversation.clone(),
        run_id: run,
        input: input.parse().map_err(unavailable)?,
    };
    for (command_id, payload) in rows {
        let question: StagedQuestion = serde_json::from_str(&payload).map_err(unavailable)?;
        let now = now_ms();
        let event = if !sources
            .get(&run)
            .is_some_and(|(source_conversation, _, text)| {
                *source_conversation == conversation.0 && matches_question(text, &question)
            }) {
            "request.publication_source_missing"
        } else {
            refused(c, &me, &here, &question, now)
                .await?
                .unwrap_or("request.publication_committed")
        };
        let valid = event == "request.publication_committed";
        if valid {
            let ctx = Ctx {
                caller: &caller,
                command_id: &command_id,
                owner: me.clone(),
                now,
            };
            request::publish_staged(c, &ctx, &here, &question).await?;
            let (_, anchor, _) = sources.get(&run).ok_or(ResourceError::Unavailable)?;
            super::request_source::attach(
                c,
                &ctx,
                &RequestAttachSource {
                    request_id: question.id,
                    expected_request_revision: 1,
                    source: RequestSourceRef {
                        kind: RequestSourceKind::Result,
                        id: anchor.completion_event_id.0,
                    },
                    task_id: None,
                },
            )
            .await?;
        }
        Log {
            owner: &me,
            actor: LedgerActor::System,
            channel: LedgerChannel::System,
            command_id: &command_id,
            now,
        }
        .append(
            c,
            &here,
            "request",
            &question.id.to_string(),
            i64::from(valid),
            event,
        )
        .await?;
    }
    Ok(())
}

/// Why a question that was asked cannot be recorded. Later changes of its task
/// or goal do not matter: the owner has read it and may answer it, so it only
/// needs an open task and an active goal.
pub(super) async fn refused(
    c: &mut Conn,
    owner: &str,
    conversation: &str,
    question: &StagedQuestion,
    now: i64,
) -> Result<Option<&'static str>> {
    let draft = &question.draft;
    if draft.expires_ms.is_some_and(|expires| expires <= now) {
        return Ok(Some("request.publication_expired"));
    }
    let task = load_task(c, owner, draft.task_id.ok_or(ResourceError::Invalid)?.0).await?;
    if !enrolled(c, owner, conversation).await?
        || task.conversation_id.to_string() != conversation
        || task.lifecycle.is_closed()
        || task.control != TaskControl::Enabled
        || task_links::goal_for_task(c, owner, &task.id.to_string()).await?
            != Some(question.goal_id)
        || active_goal_revision(c, owner, conversation, question.goal_id)
            .await?
            .is_none()
    {
        return Ok(Some("request.publication_obsolete"));
    }
    Ok(request_exists(c, owner, conversation, &draft.request_key)
        .await?
        .then_some("request.publication_key_conflict"))
}

pub(super) fn matches_question(text: &str, staged: &StagedQuestion) -> bool {
    let reference = request_ref(staged.number);
    asks_question(text, &reference, &staged.draft.question)
}
