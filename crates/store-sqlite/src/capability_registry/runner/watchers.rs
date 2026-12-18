use super::*;
use orkestr_v2_contracts::capability::WatcherOverlap;

#[derive(Debug, PartialEq, Eq)]
pub struct WatchClaim {
    pub id: ClaimId,
    pub scheduled_at_ms: i64,
    pub attempt: i64,
    pub deadline_at_ms: i64,
}

#[derive(FromRow)]
pub(super) struct Timer {
    pub(super) capability_seq: i64,
    pub(super) generation: String,
    owner_id: String,
    manifest: String,
    next_run_at_ms: i64,
    pub(super) scheduled_at_ms: Option<i64>,
    attempt: i64,
    pub(super) deadline_at_ms: Option<i64>,
    retry_at_ms: Option<i64>,
    queued_at_ms: Option<i64>,
}

const SELECT: &str = "SELECT t.*,v.owner_id,v.manifest FROM capability_watch_timers t
                      JOIN capability_versions v ON v.seq=t.capability_seq";

pub(super) async fn claimed(
    tx: &mut Transaction<'_, Sqlite>,
    id: ClaimId,
) -> Result<Option<Timer>> {
    sqlx::query_as(&format!(
        "{SELECT} WHERE {ACTIVE} AND t.capability_seq=? AND t.generation=? AND t.run_id=?"
    ))
    .bind(id.capability_seq)
    .bind(id.generation.to_string())
    .bind(id.attempt_id.to_string())
    .fetch_optional(&mut **tx)
    .await
    .map_err(unavailable)
}

fn next(trigger: &WatcherTrigger, now: i64) -> i64 {
    schedule::next_fire(trigger.schedule.as_str(), now).unwrap_or(i64::MAX)
}

async fn capture_overlap(
    tx: &mut Transaction<'_, Sqlite>,
    timer: &mut Timer,
    trigger: &WatcherTrigger,
    now: i64,
) -> Result<()> {
    if timer.next_run_at_ms > now {
        return Ok(());
    }
    if matches!(trigger.overlap, WatcherOverlap::Queue) {
        timer.queued_at_ms.get_or_insert(timer.next_run_at_ms);
    }
    timer.next_run_at_ms = next(trigger, now);
    sqlx::query(
        "UPDATE capability_watch_timers SET next_run_at_ms=?,queued_at_ms=? WHERE capability_seq=?",
    )
    .bind(timer.next_run_at_ms)
    .bind(timer.queued_at_ms)
    .bind(timer.capability_seq)
    .execute(&mut **tx)
    .await
    .map_err(unavailable)?;
    Ok(())
}

pub(super) async fn claim(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &str,
    now: i64,
) -> Result<Vec<WatchClaim>> {
    let timers: Vec<Timer> = sqlx::query_as(&format!(
        "{SELECT} WHERE {ACTIVE} AND v.owner_id=? AND
           (next_run_at_ms<=? OR deadline_at_ms<=? OR retry_at_ms<=? OR
             (scheduled_at_ms IS NULL AND queued_at_ms IS NOT NULL))
         ORDER BY min(next_run_at_ms,coalesce(deadline_at_ms,next_run_at_ms),
           coalesce(retry_at_ms,next_run_at_ms),coalesce(queued_at_ms,next_run_at_ms)),t.capability_seq LIMIT ?"
    ))
    .bind(owner)
    .bind(now)
    .bind(now)
    .bind(now)
    .bind(BATCH)
    .fetch_all(&mut **tx)
    .await
    .map_err(unavailable)?;
    let mut claims = Vec::new();
    for mut timer in timers {
        let manifest = manifest_of(&timer.manifest)?;
        let manifest = manifest.v1();
        let trigger = watcher(manifest)?;
        let (scheduled, attempt) = if let Some(scheduled) = timer.scheduled_at_ms {
            capture_overlap(tx, &mut timer, trigger, now).await?;
            if timer.deadline_at_ms.is_some_and(|at| at <= now) {
                fail(tx, &timer, manifest, now, FailureCode::DeadlineExceeded).await?;
            }
            if !timer.retry_at_ms.is_some_and(|at| at <= now) {
                continue;
            }
            (scheduled, timer.attempt + 1)
        } else if let Some(queued) = timer.queued_at_ms.take() {
            // The queued slot remains distinct from the next calendar slot.
            // If that slot has also elapsed, apply overlap to it.
            capture_overlap(tx, &mut timer, trigger, now).await?;
            (queued, 1)
        } else {
            let scheduled = timer.next_run_at_ms;
            timer.next_run_at_ms = next(trigger, now);
            (scheduled, 1)
        };
        let attempt_id = Uuid::new_v4();
        let deadline = now.saturating_add(millis(trigger.deadline.as_str()));
        sqlx::query(
            "UPDATE capability_watch_timers SET run_id=?,scheduled_at_ms=?,attempt=?,deadline_at_ms=?,
             retry_at_ms=NULL,next_run_at_ms=?,queued_at_ms=? WHERE capability_seq=?",
        )
        .bind(attempt_id.to_string())
        .bind(scheduled)
        .bind(attempt)
        .bind(deadline)
        .bind(timer.next_run_at_ms)
        .bind(timer.queued_at_ms)
        .bind(timer.capability_seq)
        .execute(&mut **tx)
        .await
        .map_err(unavailable)?;
        claims.push(WatchClaim {
            id: ClaimId {
                capability_seq: timer.capability_seq,
                generation: parsed_uuid(&timer.generation)?,
                attempt_id,
                kind: ClaimKind::Watcher,
            },
            scheduled_at_ms: scheduled,
            attempt,
            deadline_at_ms: deadline,
        });
    }
    Ok(claims)
}

pub(super) async fn complete(
    tx: &mut Transaction<'_, Sqlite>,
    id: ClaimId,
    result: RunOutcome,
    now: i64,
) -> Result<Completion> {
    let Some(mut timer) = claimed(tx, id).await? else {
        return Ok(Completion::Released);
    };
    let manifest = manifest_of(&timer.manifest)?;
    let manifest = manifest.v1();
    capture_overlap(tx, &mut timer, watcher(manifest)?, now).await?;
    if timer.deadline_at_ms.is_none_or(|at| at <= now) {
        fail(tx, &timer, manifest, now, FailureCode::DeadlineExceeded).await?;
        return Ok(Completion::Released);
    }
    match result {
        RunOutcome::Succeeded => {
            effects::require_committed(tx, id, timer.scheduled_at_ms).await?;
            idle(tx, timer.capability_seq, now).await?;
            alerts::resolve(tx, &timer.owner_id, manifest, "watcher_failed", now).await?;
            Ok(Completion::Applied)
        }
        RunOutcome::Failed(code) => fail(tx, &timer, manifest, now, code).await,
    }
}

async fn idle(tx: &mut Transaction<'_, Sqlite>, seq: i64, now: i64) -> Result<()> {
    sqlx::query(
        "UPDATE capability_watch_timers SET run_id=NULL,scheduled_at_ms=NULL,attempt=0,
         deadline_at_ms=NULL,retry_at_ms=NULL WHERE capability_seq=?",
    )
    .bind(seq)
    .execute(&mut **tx)
    .await
    .map_err(unavailable)?;
    sqlx::query("UPDATE capability_versions SET last_run_at_ms=? WHERE seq=?")
        .bind(now)
        .bind(seq)
        .execute(&mut **tx)
        .await
        .map_err(unavailable)?;
    Ok(())
}

async fn fail(
    tx: &mut Transaction<'_, Sqlite>,
    timer: &Timer,
    manifest: &ManifestV1,
    now: i64,
    code: FailureCode,
) -> Result<Completion> {
    let trigger = watcher(manifest)?;
    if let Some(retry) = trigger
        .retry
        .as_ref()
        .filter(|retry| timer.attempt < i64::from(retry.max_attempts.get()))
    {
        let at = now.saturating_add(millis(retry.backoff.as_str()));
        sqlx::query(
            "UPDATE capability_watch_timers SET run_id=NULL,deadline_at_ms=NULL,retry_at_ms=? WHERE capability_seq=?",
        )
        .bind(at)
        .bind(timer.capability_seq)
        .execute(&mut **tx)
        .await
        .map_err(unavailable)?;
        return Ok(Completion::RetryAt(at));
    }
    let slot = timer.scheduled_at_ms.ok_or(ResourceError::Unavailable)?;
    let event_id = format!("{}:{slot}", timer.generation);
    idle(tx, timer.capability_seq, now).await?;
    alerts::raise(
        tx,
        &timer.owner_id,
        manifest,
        "watcher_failed",
        &event_id,
        "Watcher attempts exhausted",
        code.as_str(),
        true,
        now,
    )
    .await?;
    Ok(Completion::DeadLettered)
}
