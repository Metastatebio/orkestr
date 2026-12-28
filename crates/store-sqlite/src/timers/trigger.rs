//! Event-triggered timer runs: a fitting mail or another event starts a run
//! instead of polling. The owner-side API only records a durable event; the
//! timer supervisor admits it under the same grant, Stop fence and pause rules
//! as a clock occurrence. Bursts coalesce into one run, optionally spaced by a
//! minimum interval.
use super::authority::{instruction_digest, store_clock};
use super::input::{self, TimerInputReceipt, TimerInputRequest};
use super::policy::{TriggerSource, FOREVER_MS};
use super::{policy, schedule, *};

/// The longest text one start may have.
const TEXT_MAX: usize = 32_768;

fn event_key_ok(key: &str) -> bool {
    valid(key, 128)
}

impl Store {
    /// Record an inbound event for every enabled trigger timer of the
    /// conversation that listens to `source`. Returns the number of timers that
    /// newly accepted it; a replay of the same `event_key` returns 0.
    pub async fn record_timer_trigger(
        &self,
        credential: &str,
        owner: &OwnerId,
        conversation: &ConversationId,
        source: TriggerSource,
        event_key: &str,
    ) -> Result<u32> {
        // Mail is recorded only from the Inbox, where the filter is applied.
        if !event_key_ok(event_key)
            || source == TriggerSource::Email
            || event_key.starts_with(super::mail_start::KEY)
        {
            return Err(HistoryError::Invalid);
        }
        let mut tx = self.timer_transaction(credential, owner, true).await?;
        target(&mut tx, owner, conversation).await?;
        let now_ms = store_clock(&mut tx).await?;
        let timers = sqlx::query("SELECT p.namespace,p.trigger_json FROM timer_policies p JOIN dormant_timers t ON t.owner_id=p.owner_id AND t.namespace=p.namespace WHERE p.owner_id=? AND t.conversation_id=? AND t.state='enabled' AND p.trigger_json IS NOT NULL")
            .bind(owner.to_string()).bind(conversation.to_string())
            .fetch_all(&mut *tx).await.map_err(unavailable)?;
        let mut accepted = 0;
        for timer in timers {
            let config: policy::TriggerConfig =
                serde_json::from_str(timer.get("trigger_json")).map_err(unavailable)?;
            if !config.sources.contains(&source) {
                continue;
            }
            let changed = sqlx::query("INSERT OR IGNORE INTO timer_trigger_events(owner_id,namespace,event_key,source,received_ms,state) VALUES(?,?,?,?,?,'pending')")
                .bind(owner.to_string()).bind(timer.get::<String, _>("namespace")).bind(event_key)
                .bind(source.text()).bind(now_ms)
                .execute(&mut *tx).await.map_err(unavailable)?
                .rows_affected();
            accepted += u32::try_from(changed).unwrap_or(0);
        }
        tx.commit().await.map_err(unavailable)?;
        Ok(accepted)
    }
}

/// Timers with pending events, for the supervisor's discovery pass. In random
/// order, so that timers that have to wait never keep the others out. The events
/// of a paused timer rest until the pause ends.
pub(crate) async fn pending_in(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &OwnerId,
    limit: u16,
    now_ms: i64,
) -> Result<Vec<Uuid>> {
    let rows: Vec<String> = sqlx::query_scalar("SELECT e.namespace FROM timer_trigger_events e INDEXED BY timer_trigger_events_pending
        CROSS JOIN dormant_timers t ON t.owner_id=e.owner_id AND t.namespace=e.namespace
        LEFT JOIN timer_policies p ON p.owner_id=e.owner_id AND p.namespace=e.namespace
        LEFT JOIN conversation_timer_pauses c ON c.owner_id=e.owner_id AND c.conversation_id=t.conversation_id
        WHERE e.owner_id=?1 AND e.state='pending'
          AND (t.state<>'enabled' OR max(COALESCE(p.pause_until_ms,0),COALESCE(c.pause_until_ms,0))<=?3)
        GROUP BY e.namespace ORDER BY random() LIMIT ?2")
        .bind(owner.to_string()).bind(i64::from(limit)).bind(now_ms)
        .fetch_all(&mut **tx).await.map_err(unavailable)?;
    rows.iter()
        .map(|id| Uuid::parse_str(id).map_err(unavailable))
        .collect()
}

async fn settle_all(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &OwnerId,
    namespace: Uuid,
    state: &str,
    claim: Option<Uuid>,
) -> Result<()> {
    sqlx::query("UPDATE timer_trigger_events INDEXED BY timer_trigger_events_pending SET state=?,claim_id=? WHERE owner_id=? AND namespace=? AND state='pending'")
        .bind(state).bind(claim.map(|c| c.to_string())).bind(owner.to_string()).bind(namespace.to_string())
        .execute(&mut **tx).await.map_err(unavailable)?;
    Ok(())
}

/// End the waiting mail of a timer whose filter changed.
pub(super) async fn drop_mail(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &OwnerId,
    namespace: Uuid,
) -> Result<()> {
    sqlx::query("UPDATE timer_trigger_events INDEXED BY timer_trigger_events_pending SET state='suppressed' WHERE owner_id=? AND namespace=? AND state='pending' AND source='email'")
        .bind(owner.to_string()).bind(namespace.to_string())
        .execute(&mut **tx).await.map_err(unavailable)?;
    Ok(())
}

/// Event starts of the last day, the longest minimum interval: how many, and the last.
pub(super) async fn recent_starts(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &OwnerId,
    namespace: Uuid,
    generation: i64,
    now_ms: i64,
) -> Result<(i64, Option<i64>)> {
    sqlx::query_as("SELECT count(*),max(due_ms) FROM dormant_timer_claims WHERE owner_id=? AND namespace=? AND generation=? AND due_ms>? AND request_key LIKE 'event:%'")
        .bind(owner.to_string()).bind(namespace.to_string()).bind(generation).bind(now_ms - 86_400_000)
        .fetch_one(&mut **tx).await.map_err(unavailable)
}

/// Admit one run for all pending events of a timer. `Ok(None)` means nothing
/// ran: events were suppressed (disabled, no grant) or wait for the end of a
/// pause, a skipped day or the minimum interval.
pub(crate) async fn admit_pending_in_transaction(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &OwnerId,
    namespace: Uuid,
    now_ms: i64,
) -> Result<Option<TimerInputReceipt>> {
    let current = row(tx, owner, namespace).await?;
    let timer = receipt(&current)?;
    let policy_row = policy::read_in(tx, owner, namespace).await?;
    let (Some(trigger), TimerState::Enabled) = (policy_row.trigger.as_ref(), timer.state) else {
        settle_all(tx, owner, namespace, "suppressed", None).await?;
        return Ok(None);
    };
    let grant = sqlx::query(
        "SELECT * FROM durable_timer_authorities WHERE owner_id=? AND namespace=? AND generation=?",
    )
    .bind(owner.to_string())
    .bind(namespace.to_string())
    .bind(timer.generation)
    .fetch_optional(&mut **tx)
    .await
    .map_err(unavailable)?;
    let Some(grant) = grant else {
        settle_all(tx, owner, namespace, "suppressed", None).await?;
        return Ok(None);
    };
    let instruction: String = grant.get("instruction");
    if instruction_digest(&instruction) != grant.get::<String, _>("instruction_digest")
        || grant.get::<String, _>("conversation_id") != current.get::<String, _>("conversation_id")
    {
        return Err(HistoryError::Conflict);
    }
    let instruction =
        instruction_update::effective_in(tx, owner, namespace, timer.generation, instruction)
            .await?;
    let conversation: String = current.get("conversation_id");
    let decoded = schedule::decode(current.get("schedule_json"))?;
    let supp = policy_pause::load(tx, owner, namespace, &decoded, Some(&conversation)).await?;
    // Nothing is lost: all events of a pause or a skipped day give one start after it.
    if supp.until >= FOREVER_MS || supp.blocks(now_ms) {
        return Ok(None);
    }
    let (starts, last) = recent_starts(tx, owner, namespace, timer.generation, now_ms).await?;
    if last.is_some_and(|at| now_ms.saturating_sub(at) < i64::from(trigger.min_interval_s) * 1000)
        || (trigger.mail.is_some() && starts >= super::mail_start::DAILY_MAX)
    {
        return Ok(None);
    }
    let events = sqlx::query("SELECT event_key,source,received_ms FROM timer_trigger_events INDEXED BY timer_trigger_events_pending WHERE owner_id=? AND namespace=? AND state='pending' ORDER BY received_ms,event_key")
        .bind(owner.to_string()).bind(namespace.to_string())
        .fetch_all(&mut **tx).await.map_err(unavailable)?;
    let Some(first) = events.first() else {
        return Ok(None);
    };
    let received: i64 = first.get("received_ms");
    let mails: Vec<&str> = events
        .iter()
        .filter(|event| event.get::<&str, _>("source") == TriggerSource::Email.text())
        .map(|event| event.get("event_key"))
        .collect();
    if !mails.is_empty() && now_ms.saturating_sub(received) < super::mail_start::GATHER_MS {
        return Ok(None);
    }
    let mail = match &trigger.mail {
        Some(filter) if !mails.is_empty() => {
            let room = TEXT_MAX.saturating_sub(instruction.len() + 2);
            Some(super::mail_start::note(tx, owner, &filter.account, &mails, room).await?)
        }
        _ => None,
    };
    let first_key: String = first.get("event_key");
    let source: String = first.get("source");
    let mut due = now_ms;
    loop {
        let taken: i64 = sqlx::query_scalar("SELECT count(*) FROM dormant_timer_claims WHERE owner_id=? AND namespace=? AND generation=? AND due_ms=?")
            .bind(owner.to_string()).bind(namespace.to_string()).bind(timer.generation).bind(due)
            .fetch_one(&mut **tx).await.map_err(unavailable)?;
        if taken == 0 {
            break;
        }
        due += 1;
    }
    let note = mail.unwrap_or_else(|| {
        let more = match events.len() {
            1 => String::new(),
            count => format!(" (+{} more since the last run)", count - 1),
        };
        format!("[Trigger: new inbound {source} event{more}]")
    });
    let text = format!("{instruction}\n\n{note}");
    // The instruction is never cut. The events wait until it is shorter.
    if text.len() > TEXT_MAX {
        return Err(HistoryError::Conflict);
    }
    let request = TimerInputRequest {
        claim: TimerClaimRequest {
            namespace,
            generation: timer.generation,
            due_ms: due,
            request_key: format!("event:{}:{}", timer.generation, &hash(&first_key)[..40]),
        },
        text,
    };
    let admitted = input::admit_event_in_transaction(tx, owner, &request, now_ms).await?;
    sqlx::query("UPDATE timer_trigger_events SET state='admitted',claim_id=? WHERE owner_id=? AND namespace=? AND event_key=?")
        .bind(admitted.claim.claim_id.to_string()).bind(owner.to_string()).bind(namespace.to_string()).bind(&first_key)
        .execute(&mut **tx).await.map_err(unavailable)?;
    settle_all(
        tx,
        owner,
        namespace,
        "coalesced",
        Some(admitted.claim.claim_id),
    )
    .await?;
    Ok(Some(admitted))
}
