//! Limits of system continuations (owner decision of 8 December 2026, Core
//! seq 13690: "agreed"): by default at most 6 per hour and 24 per day in a
//! conversation, and the owner's direction after 3 consecutive automatic
//! continuations. Only the owner overrides them per conversation, with his
//! browser session (0 disables). Also the chain count and the owner's
//! direction request that replaces a continuation past the chain limit
//! (`cut_pass.rs` asks through the same request when a release cut passed
//! a ledger input over).
use super::rows::load_request;
use super::*;

/// The limits in force in a conversation and whether they are an override.
pub(crate) async fn limits_in(
    c: &mut Conn,
    owner: &str,
    conversation: &str,
) -> Result<(LedgerSystemLimits, bool)> {
    let row: Option<(i64, i64, i64)> = sqlx::query_as("SELECT per_hour,per_day,max_hops FROM ledger_system_limits WHERE owner_id=? AND conversation_id=?")
        .bind(owner).bind(conversation)
        .fetch_optional(c).await.map_err(unavailable)?;
    let Some((per_hour, per_day, max_hops)) = row else {
        return Ok((LedgerSystemLimits::DEFAULT, false));
    };
    Ok((
        LedgerSystemLimits {
            per_hour: u32::try_from(per_hour).map_err(unavailable)?,
            per_day: u32::try_from(per_day).map_err(unavailable)?,
            max_hops: u8::try_from(max_hops).map_err(unavailable)?,
        },
        true,
    ))
}

/// An admitted system continuation (`ledger_system_continuations s`) whose
/// input a release cut did not pass over (`cut-pass:`, ORK-902): one passed
/// over never runs, so it counts neither against the caps nor in the chain.
/// Migration 0110 has no closed reason for it, so the row stays `admitted`.
pub(super) const RAN_OR_MAY_RUN: &str = "NOT EXISTS(SELECT 1 FROM owner_input_retirements r WHERE r.message_id=s.message_id AND substr(r.request_key,1,9)='cut-pass:')";

/// Deadline starts per day in a chat whose limits nobody chose to be 0.
const DEADLINE_ALLOWANCE: u32 = 2;

/// SQL: nobody chose the zeros of `ledger_system_limits {row}`. The chat got them when it joined the
/// list: without a time, or in older rows with one within a minute of the joining.
pub(super) fn nobodys(row: &str) -> String {
    format!(
        "({row}.updated_ms=0 OR EXISTS(SELECT 1 FROM ledger_enrollments n
           WHERE n.owner_id={row}.owner_id AND n.conversation_id={row}.conversation_id
             AND abs({row}.updated_ms-n.enrolled_ms)<=60000))"
    )
}

/// The limits for a deadline or alert start. Zeros nobody chose leave a small allowance, zeros of the
/// owner stay.
pub(super) async fn limits_for_deadline(
    c: &mut Conn,
    owner: &str,
    conversation: &str,
) -> Result<LedgerSystemLimits> {
    let (limits, _) = limits_in(c, owner, conversation).await?;
    let nobodys: bool = sqlx::query_scalar(&format!(
        "SELECT EXISTS(SELECT 1 FROM ledger_system_limits l
             WHERE l.owner_id=? AND l.conversation_id=? AND {})",
        nobodys("l")
    ))
    .bind(owner)
    .bind(conversation)
    .fetch_one(c)
    .await
    .map_err(unavailable)?;
    if !(nobodys && limits.disabled()) {
        return Ok(limits);
    }
    Ok(LedgerSystemLimits {
        per_hour: DEADLINE_ALLOWANCE,
        per_day: DEADLINE_ALLOWANCE,
        ..LedgerSystemLimits::DEFAULT
    })
}

/// Consecutive automatic continuations of the conversation: those admitted
/// after the owner's last own input and after his last accepted answer.
/// Follow-up turns (thread-ask returns, other system inputs) never reset it.
/// Bounded: only the latest few admissions are read (no limit exceeds 5),
/// and only messages from the oldest of them on are searched for the
/// owner's last input (the conversation's sequence index).
pub(crate) async fn chain(c: &mut Conn, owner: &str, conversation: &str) -> Result<i64> {
    let latest: Vec<(i64, i64)> = sqlx::query_as(&format!("SELECT m.sequence,s.admitted_ms FROM ledger_system_continuations s JOIN messages m ON m.id=s.message_id AND m.owner_id=s.owner_id WHERE s.owner_id=? AND s.conversation_id=? AND s.admitted_ms IS NOT NULL AND {RAN_OR_MAY_RUN} AND NOT {} ORDER BY s.admitted_ms DESC LIMIT ?", super::alert_start::dropped()))
        .bind(owner).bind(conversation).bind(i64::from(LEDGER_SYSTEM_HOP_CEILING) + 1)
        .fetch_all(&mut *c).await.map_err(unavailable)?;
    let (Some(oldest), Some(earliest)) = (
        latest.iter().map(|(sequence, _)| *sequence).min(),
        latest.iter().map(|(_, at)| *at).min(),
    ) else {
        return Ok(0);
    };
    let owner_input: Option<i64> = sqlx::query_scalar("SELECT max(o.sequence) FROM messages o WHERE o.conversation_id=? AND o.owner_id=? AND o.sequence>=? AND EXISTS(SELECT 1 FROM message_authors a WHERE a.message_id=o.id AND a.author='owner')")
        .bind(conversation).bind(owner).bind(oldest)
        .fetch_one(&mut *c).await.map_err(unavailable)?;
    let owner_answer: Option<i64> = sqlx::query_scalar("SELECT max(r.created_ms) FROM ledger_requests q JOIN ledger_responses r ON r.request_id=q.id AND r.owner_id=q.owner_id WHERE q.owner_id=? AND q.conversation_id=? AND r.actor='owner' AND r.validation='accepted' AND r.created_ms>=?")
        .bind(owner).bind(conversation).bind(earliest)
        .fetch_one(&mut *c).await.map_err(unavailable)?;
    let (input, answer) = (owner_input.unwrap_or(0), owner_answer.unwrap_or(0));
    let count = latest
        .iter()
        .filter(|(sequence, at)| *sequence > input && *at > answer)
        .count();
    i64::try_from(count).map_err(unavailable)
}

/// Chats whose automatic work is stopped by the chain limit now, with the time of the last run:
/// since then Core asked for a direction for an open task, or dropped or holds back its
/// continuation, and the owner wrote nothing. A start for an alert does not count: the Inbox shows it.
pub(crate) async fn stopped(c: &mut Conn, owner: &str) -> Result<Vec<(String, i64)>> {
    let chats: Vec<(String, String, i64)> = sqlx::query_as(&super::task_center::visible(&format!(
        "SELECT v.conversation_id,v.name,x.at FROM visible v JOIN (
           SELECT conversation_id AS id,max(admitted_ms) AS at FROM ledger_system_continuations
           WHERE owner_id=?1 AND admitted_ms IS NOT NULL GROUP BY 1) x ON x.id=v.conversation_id
         WHERE EXISTS(SELECT 1 FROM ledger_tasks t WHERE t.owner_id=?1 AND t.conversation_id=x.id
           AND t.lifecycle IN ('planned','active') AND NOT ({MADE}) AND (
             EXISTS(SELECT 1 FROM ledger_requests r WHERE r.owner_id=?1 AND r.task_id=t.id
               AND substr(r.request_key,1,11)='system-hop:' AND (r.state='open' OR r.created_ms>=x.at))
             OR EXISTS(SELECT 1 FROM ledger_system_continuations s WHERE s.owner_id=?1 AND s.task_id=t.id
               AND (s.deferral='needs_direction' OR EXISTS(SELECT 1 FROM ledger_events e
                 WHERE e.owner_id=?1 AND e.entity='continuation' AND e.entity_id=s.id
                   AND e.event='continuation.system_replaced_by_direction' AND e.occurred_ms>=x.at)))))
         ORDER BY v.name",
        MADE = super::alert_start::MADE,
    )))
    .bind(owner)
    .fetch_all(&mut *c)
    .await
    .map_err(unavailable)?;
    let mut stopped = Vec::new();
    for (id, name, last) in chats {
        let limits = limits_for_deadline(c, owner, &id).await?;
        if !limits.disabled() && chain(c, owner, &id).await? >= i64::from(limits.max_hops) {
            stopped.push((name, last));
        }
    }
    Ok(stopped)
}

/// Whether the task waits for the owner's direction (an open blocking
/// `direction` request).
pub(crate) async fn needs_direction(c: &mut Conn, owner: &str, task: LedgerTaskId) -> Result<bool> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM ledger_requests WHERE task_id=? AND owner_id=? AND kind='direction' AND blocking=1 AND state IN ('open','response_received'))")
        .bind(task.to_string()).bind(owner)
        .fetch_one(c).await.map_err(unavailable)
}

/// SQL: whether a task waits for an answer of the owner that has not expired.
pub(super) fn waits_for_owner(owner: &str, task: &str, now: &str) -> String {
    format!(
        "EXISTS(SELECT 1 FROM ledger_requests q WHERE q.owner_id={owner} AND q.task_id={task}
           AND q.blocking=1 AND q.state IN ('open','response_received')
           AND (q.expires_ms IS NULL OR q.expires_ms>{now}))"
    )
}

/// Open the owner's blocking Needs-you `direction` request that replaces
/// automatic continuations past the chain limit, or while the task already
/// waits for his direction. An open one is joined instead: the task's own
/// (whatever asked it, e.g. a continuation passed over at a cut), else the
/// conversation's chain-limit request. It is opened by the system, never
/// with the agent's authority, and fenced to `run` (else the conversation's
/// latest Deep run) so the owner's web answer continues the task like any
/// answer.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn open_direction(
    c: &mut Conn,
    owner: &str,
    task: &LedgerTask,
    key: &str,
    step: &str,
    max_hops: u8,
    run: Option<Uuid>,
    command_id: Option<&str>,
    now: i64,
) -> Result<LedgerRequest> {
    let conversation = task.conversation_id.to_string();
    let request_key = format!("system-hop:{key}");
    // A later continuation joins an open request instead of opening another:
    // the task's own blocking one, else the conversation's chain-limit one.
    let existing: Option<String> = sqlx::query_scalar(
        "SELECT id FROM ledger_requests WHERE owner_id=?1 AND conversation_id=?2 AND (request_key=?3 OR (kind='direction' AND state IN ('open','response_received') AND (substr(request_key,1,11)='system-hop:' OR (task_id=?4 AND blocking=1)))) ORDER BY state IN ('open','response_received') DESC,task_id IS ?4 DESC,number DESC LIMIT 1",
    )
    .bind(owner)
    .bind(&conversation)
    .bind(&request_key)
    .bind(task.id.to_string())
    .fetch_optional(&mut *c)
    .await
    .map_err(unavailable)?;
    if let Some(id) = existing {
        return load_request(c, owner, Uuid::parse_str(&id).map_err(unavailable)?).await;
    }
    let question = format!(
        "This chat ran automatically {max_hops} times in a row without you. The next step of {} was {step}. Should it continue, and how?",
        task.short_ref
    );
    let context = "Automatic continuations stop at this limit so they cannot loop. Nothing reserved to you was approved by them. Any message of the owner in this chat lifts the limit; what was stopped does not come back by itself: then plan the checks that are still needed again and withdraw this question.";
    let asked = SystemRequest {
        action: None,
        request_key: &request_key,
        question: &question,
        context,
        after_answer: "Continue the task as you direct.",
        blocking: true,
    };
    insert_system_request(
        c,
        owner,
        &conversation,
        Some(task.id),
        &asked,
        run,
        command_id,
        now,
    )
    .await
}

/// Core asked this because an automatic continuation stopped. The chat decides it, not the owner.
pub(crate) fn chat_decides(request_key: &str) -> bool {
    request_key.starts_with("system-hop:") || request_key.starts_with("system-cut:")
}

/// The next step a system continuation of `cause` was for, in a question.
pub(super) fn next_step(cause: SystemCause) -> &'static str {
    match cause {
        SystemCause::WaitElapsed => "a scheduled check",
        SystemCause::DependencySatisfied => "a met dependency",
    }
}

/// A direction request or an approval bound to an exact action.
pub(super) struct SystemRequest<'a> {
    pub action: Option<&'a ApprovalAction>,
    pub request_key: &'a str,
    pub question: &'a str,
    pub context: &'a str,
    pub after_answer: &'a str,
    /// Blocking: the task waits for it (no system continuation runs).
    pub blocking: bool,
}

/// Insert an open request in `conversation` (of `task`, if
/// any) opened by the system, fenced to `run` (else the conversation's
/// latest Deep run).
#[allow(clippy::too_many_arguments)]
pub(super) async fn insert_system_request(
    c: &mut Conn,
    owner: &str,
    conversation: &str,
    task: Option<LedgerTaskId>,
    asked: &SystemRequest<'_>,
    run: Option<Uuid>,
    command_id: Option<&str>,
    now: i64,
) -> Result<LedgerRequest> {
    let run = match run {
        Some(run) => Some(run.to_string()),
        None => sqlx::query_scalar("SELECT id FROM production_runs WHERE owner_id=? AND conversation_id=? AND role='deep' ORDER BY rowid DESC LIMIT 1")
            .bind(owner).bind(conversation)
            .fetch_optional(&mut *c).await.map_err(unavailable)?,
    };
    let id = Uuid::new_v4();
    let number = next_number(c, true, owner).await?;
    let kind = if asked.action.is_some() {
        RequestKind::Approval
    } else {
        RequestKind::Direction
    };
    sqlx::query("INSERT INTO ledger_requests(id,owner_id,conversation_id,task_id,number,request_key,kind,question,context,after_answer,blocking,action_digest,action_summary,state,revision,delivery,opened_run_id,created_ms,updated_ms) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,'open',1,'web_only',?,?,?)")
        .bind(id.to_string()).bind(owner).bind(conversation).bind(task.map(|t| t.to_string()))
        .bind(number).bind(asked.request_key).bind(kind.as_str()).bind(asked.question).bind(asked.context)
        .bind(asked.after_answer).bind(asked.blocking).bind(asked.action.map(|action| &action.digest))
        .bind(asked.action.map(|action| &action.summary)).bind(run).bind(now).bind(now)
        .execute(&mut *c).await.map_err(unavailable)?;
    sqlx::query("INSERT INTO ledger_events(owner_id,conversation_id,entity,entity_id,entity_revision,event,actor,channel,command_id,occurred_ms) VALUES(?,?,'request',?,1,'request.opened','system','system',?,?)")
        .bind(owner).bind(conversation).bind(id.to_string()).bind(command_id).bind(now)
        .execute(&mut *c).await.map_err(unavailable)?;
    load_request(c, owner, id).await
}

/// Write or clear the owner override in the caller's transaction.
pub(super) async fn write_limits(
    c: &mut Conn,
    owner: &str,
    conversation: &str,
    limits: Option<&LedgerSystemLimits>,
    updated_ms: i64,
) -> Result<()> {
    match limits {
        Some(l) => sqlx::query("INSERT INTO ledger_system_limits(owner_id,conversation_id,per_hour,per_day,max_hops,updated_ms)
            VALUES(?,?,?,?,?,?) ON CONFLICT(owner_id,conversation_id) DO UPDATE SET
            per_hour=excluded.per_hour,per_day=excluded.per_day,max_hops=excluded.max_hops,updated_ms=excluded.updated_ms")
            .bind(owner).bind(conversation)
            .bind(i64::from(l.per_hour)).bind(i64::from(l.per_day)).bind(i64::from(l.max_hops)).bind(updated_ms)
            .execute(c).await,
        None => sqlx::query("DELETE FROM ledger_system_limits WHERE owner_id=? AND conversation_id=?")
            .bind(owner).bind(conversation).execute(c).await,
    }.map_err(unavailable)?;
    Ok(())
}

impl Store {
    /// The limits in force in a conversation (any owner session; read-only).
    pub async fn ledger_system_limits(
        &self,
        credential: &str,
        owner: &OwnerId,
        conversation: &ConversationId,
    ) -> Result<LedgerSystemLimitsView> {
        let mut tx = self.ledger_owner_scope(credential, owner, false).await?;
        crate::conversation_resources::owned(&mut tx, owner, conversation).await?;
        let (limits, overridden) =
            limits_in(&mut tx, &owner.to_string(), &conversation.to_string()).await?;
        tx.commit().await.map_err(unavailable)?;
        Ok(LedgerSystemLimitsView {
            limits,
            overridden,
            defaults: LedgerSystemLimits::DEFAULT,
        })
    }

    /// Set (`Some`) or clear (`None`, back to the defaults) the owner's
    /// override. Only the owner's own browser session may change it.
    pub async fn set_ledger_system_limits(
        &self,
        credential: &str,
        owner: &OwnerId,
        conversation: &ConversationId,
        limits: Option<&LedgerSystemLimits>,
    ) -> Result<LedgerSystemLimitsView> {
        if limits.is_some_and(|l| !l.is_valid()) || conversation.0.is_nil() {
            return Err(ResourceError::Invalid);
        }
        let mut tx = self.ledger_owner_scope(credential, owner, true).await?;
        crate::conversation_resources::owned(&mut tx, owner, conversation).await?;
        write_limits(
            &mut tx,
            &owner.to_string(),
            &conversation.to_string(),
            limits,
            now_ms(),
        )
        .await?;
        let (limits, overridden) =
            limits_in(&mut tx, &owner.to_string(), &conversation.to_string()).await?;
        tx.commit().await.map_err(unavailable)?;
        Ok(LedgerSystemLimitsView {
            limits,
            overridden,
            defaults: LedgerSystemLimits::DEFAULT,
        })
    }
}
