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
    shadow: bool,
    #[sqlx(default)]
    target: Option<String>,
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
        "{SELECT} WHERE {ACTIVE} AND t.capability_seq=? AND t.generation=? AND t.run_id=? AND t.shadow=?"
    ))
    .bind(id.capability_seq)
    .bind(id.generation.to_string())
    .bind(id.attempt_id.to_string())
    .bind(id.shadow)
    .fetch_optional(&mut **tx)
    .await
    .map_err(unavailable)
}

fn next(trigger: &WatcherTrigger, now: i64) -> Result<i64> {
    schedule::next_fire(trigger.schedule.as_str(), now)
        .ok_or(ResourceError::Conflict("capability_schedule_unsupported"))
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
    timer.next_run_at_ms = next(trigger, now)?;
    sqlx::query(
        "UPDATE capability_watch_timers SET next_run_at_ms=?,queued_at_ms=? WHERE capability_seq=? AND generation=?",
    )
    .bind(timer.next_run_at_ms)
    .bind(timer.queued_at_ms)
    .bind(timer.capability_seq)
    .bind(&timer.generation)
    .execute(&mut **tx)
    .await
    .map_err(unavailable)?;
    Ok(())
}

pub(super) async fn reap(
    store: &Store,
    tx: &mut Transaction<'_, Sqlite>,
    owner: &str,
    now: i64,
    qualified: &str,
) -> Result<()> {
    let timers: Vec<Timer> = sqlx::query_as(&format!(
        "SELECT t.*,v.owner_id,v.manifest,json_extract(q.value,'$.target') target
         FROM capability_watch_timers t JOIN capability_versions v ON v.seq=t.capability_seq
         {QUALIFIED} WHERE {ACTIVE} AND v.owner_id=?2 AND t.shadow=0 AND (t.deadline_at_ms<=?3 OR (
            t.retry_at_ms<=?4 AND EXISTS(
              SELECT 1 FROM capability_effects e
              WHERE e.effect_key=printf('%d:%s:%d',t.capability_seq,t.generation,t.scheduled_at_ms)
                AND e.unconfirmed_at_ms IS NULL AND e.shadow=0)))
         ORDER BY coalesce(t.deadline_at_ms,t.retry_at_ms),t.capability_seq LIMIT ?5"
    ))
    .bind(qualified)
    .bind(owner)
    .bind(now)
    .bind(now.saturating_sub(EFFECT_REPLAY_GRACE_MS))
    .bind(BATCH)
    .fetch_all(&mut **tx)
    .await
    .map_err(unavailable)?;
    for mut timer in timers {
        let manifest = manifest_of(&timer.manifest)?;
        capture_overlap(tx, &mut timer, watcher(manifest.v1())?, now).await?;
        if timer.deadline_at_ms.is_some() {
            expire(store, tx, &timer, manifest.v1(), now).await?;
        } else if !reconcile_receipt(store, tx, &timer, manifest.v1(), now).await? {
            exhaust(
                store,
                tx,
                &timer,
                manifest.v1(),
                now,
                FailureCode::EffectUnconfirmed,
            )
            .await?;
        }
    }
    Ok(())
}

// Keep the read-only poll and the transactional claim on the same readiness predicate.
const DUE: &str = "(t.next_run_at_ms<=clock.now OR t.retry_at_ms<=clock.now OR
    (t.scheduled_at_ms IS NULL AND t.queued_at_ms IS NOT NULL) OR
    (t.deadline_at_ms<=clock.now AND (t.shadow=1 OR NOT EXISTS(
        SELECT 1 FROM capability_dispatch_bindings d
        JOIN capability_audit a ON a.seq=d.receipt_seq
        WHERE d.run_id=t.run_id AND d.watcher_activation=t.generation AND a.outcome='running'
    ))))";

pub(super) async fn dispatch_due(
    tx: &mut Transaction<'_, Sqlite>,
    seq: i64,
    now: i64,
) -> Result<bool> {
    sqlx::query_scalar(&format!(
        "SELECT EXISTS(SELECT 1 FROM capability_watch_timers t CROSS JOIN (SELECT ?2 AS now) clock
         WHERE t.capability_seq=?1 AND t.shadow=0 AND {DUE})"
    ))
    .bind(seq)
    .bind(now)
    .fetch_one(&mut **tx)
    .await
    .map_err(unavailable)
}

pub(super) async fn claim(
    store: &Store,
    tx: &mut Transaction<'_, Sqlite>,
    owner: &str,
    now: i64,
    shadow: bool,
    qualified: &str,
    capability_seq: Option<i64>,
) -> Result<Vec<WatchClaim>> {
    let timers: Vec<Timer> = sqlx::query_as(&format!(
        "SELECT t.*,v.owner_id,v.manifest,json_extract(q.value,'$.target') target
         FROM capability_watch_timers t JOIN capability_versions v ON v.seq=t.capability_seq
         {OPTIONAL_QUALIFIED} CROSS JOIN (SELECT ?4 AS now) clock WHERE {ACTIVE} AND v.owner_id=?2
         AND t.shadow=?3 AND (t.shadow=1 OR q.key IS NOT NULL) AND (?6 IS NULL OR t.capability_seq=?6) AND
           {DUE}
         ORDER BY min(next_run_at_ms,coalesce(deadline_at_ms,next_run_at_ms),
           coalesce(retry_at_ms,next_run_at_ms),coalesce(queued_at_ms,next_run_at_ms)),t.capability_seq LIMIT ?5"
    ))
    .bind(qualified)
    .bind(owner)
    .bind(shadow)
    .bind(now)
    .bind(BATCH)
    .bind(capability_seq)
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
                expire(store, tx, &timer, manifest, now).await?;
                continue;
            }
            if reconcile_receipt(store, tx, &timer, manifest, now).await? {
                continue;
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
            timer.next_run_at_ms = next(trigger, now)?;
            (scheduled, 1)
        };
        let attempt_id = Uuid::new_v4();
        let deadline = now.saturating_add(millis(trigger.deadline.as_str()));
        sqlx::query(
            "UPDATE capability_watch_timers SET run_id=?,scheduled_at_ms=?,attempt=?,deadline_at_ms=?,
             retry_at_ms=NULL,next_run_at_ms=?,queued_at_ms=? WHERE capability_seq=? AND generation=?",
        )
        .bind(attempt_id.to_string())
        .bind(scheduled)
        .bind(attempt)
        .bind(deadline)
        .bind(timer.next_run_at_ms)
        .bind(timer.queued_at_ms)
        .bind(timer.capability_seq)
        .bind(&timer.generation)
        .execute(&mut **tx)
        .await
        .map_err(unavailable)?;
        claims.push(WatchClaim {
            id: ClaimId {
                capability_seq: timer.capability_seq,
                generation: parsed_uuid(&timer.generation)?,
                attempt_id,
                kind: ClaimKind::Watcher,
                shadow,
            },
            scheduled_at_ms: scheduled,
            attempt,
            deadline_at_ms: deadline,
        });
    }
    Ok(claims)
}

pub(super) async fn complete(
    store: &Store,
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
        expire(store, tx, &timer, manifest, now).await?;
        return Ok(Completion::Released);
    }
    match result {
        RunOutcome::Succeeded => {
            effects::require_committed(tx, id, timer.scheduled_at_ms).await?;
            succeed(tx, &timer, manifest, now).await?;
            Ok(Completion::Applied)
        }
        RunOutcome::Failed(code) => fail(store, tx, &timer, manifest, now, code).await,
    }
}

async fn expire(
    store: &Store,
    tx: &mut Transaction<'_, Sqlite>,
    timer: &Timer,
    manifest: &ManifestV1,
    now: i64,
) -> Result<()> {
    // A dispatch attempt keeps the firing fenced until Root proves the
    // service stopped. Legacy/shadow firings do not have a broker receipt.
    if !timer.shadow && sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM capability_dispatch_bindings d
            JOIN capability_audit a ON a.seq=d.receipt_seq
            JOIN capability_watch_timers t ON t.run_id=d.run_id AND t.generation=d.watcher_activation
            WHERE t.capability_seq=? AND a.outcome='running')",
    ).bind(timer.capability_seq).fetch_one(&mut **tx).await.map_err(unavailable)? {
        return Ok(());
    }
    if !reconcile_receipt(store, tx, timer, manifest, now).await? {
        fail(
            store,
            tx,
            timer,
            manifest,
            now,
            FailureCode::DeadlineExceeded,
        )
        .await?;
    }
    Ok(())
}

async fn reconcile_receipt(
    store: &Store,
    tx: &mut Transaction<'_, Sqlite>,
    timer: &Timer,
    manifest: &ManifestV1,
    now: i64,
) -> Result<bool> {
    let Some(slot) = timer.scheduled_at_ms.filter(|_| !timer.shadow) else {
        return Ok(false);
    };
    match effects::receipt(tx, timer.capability_seq, &timer.generation, slot).await? {
        effects::Receipt::Committed(at) => succeed(tx, timer, manifest, at).await?,
        effects::Receipt::Prepared(target)
            if timer.target.as_ref().is_some_and(|id| id != &target) =>
        {
            exhaust(store, tx, timer, manifest, now, FailureCode::TargetChanged).await?;
        }
        effects::Receipt::Unconfirmed => {
            exhaust(
                store,
                tx,
                timer,
                manifest,
                now,
                FailureCode::EffectUnconfirmed,
            )
            .await?;
        }
        _ => return Ok(false),
    }
    Ok(true)
}

pub(super) async fn succeed(
    tx: &mut Transaction<'_, Sqlite>,
    timer: &Timer,
    manifest: &ManifestV1,
    now: i64,
) -> Result<()> {
    idle(tx, timer, now).await?;
    if !timer.shadow {
        alerts::resolve(tx, &timer.owner_id, manifest, "watcher_failed", now).await?;
    }
    Ok(())
}

async fn idle(tx: &mut Transaction<'_, Sqlite>, timer: &Timer, now: i64) -> Result<()> {
    sqlx::query(
        "UPDATE capability_watch_timers SET run_id=NULL,scheduled_at_ms=NULL,attempt=0,
         deadline_at_ms=NULL,retry_at_ms=NULL WHERE capability_seq=? AND generation=?",
    )
    .bind(timer.capability_seq)
    .bind(&timer.generation)
    .execute(&mut **tx)
    .await
    .map_err(unavailable)?;
    if !timer.shadow {
        record_last_run(tx, timer.capability_seq, now).await?;
    }
    Ok(())
}

pub(super) async fn fail(
    store: &Store,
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
            "UPDATE capability_watch_timers SET run_id=NULL,deadline_at_ms=NULL,retry_at_ms=? WHERE capability_seq=? AND generation=?",
        )
        .bind(at)
        .bind(timer.capability_seq)
        .bind(&timer.generation)
        .execute(&mut **tx)
        .await
        .map_err(unavailable)?;
        return Ok(Completion::RetryAt(at));
    }
    exhaust(store, tx, timer, manifest, now, code).await
}

async fn exhaust(
    store: &Store,
    tx: &mut Transaction<'_, Sqlite>,
    timer: &Timer,
    manifest: &ManifestV1,
    now: i64,
    code: FailureCode,
) -> Result<Completion> {
    let slot = timer.scheduled_at_ms.ok_or(ResourceError::Unavailable)?;
    let status = effects::terminal_receipt(
        store,
        tx,
        timer.capability_seq,
        &timer.generation,
        slot,
        timer.shadow,
        now,
    )
    .await?;
    if let effects::Receipt::Committed(at) = status {
        succeed(tx, timer, manifest, at).await?;
        return Ok(Completion::Applied);
    }
    let uncertain = matches!(status, effects::Receipt::Unconfirmed);
    let event_id = format!("{}:{slot}", timer.generation);
    effects::abandon(tx, timer.capability_seq, &timer.generation, slot, now).await?;
    idle(tx, timer, now).await?;
    alerts::raise(
        tx,
        &timer.owner_id,
        timer.capability_seq,
        manifest,
        alerts::Incident {
            name: if uncertain {
                "effect_unconfirmed"
            } else {
                "watcher_failed"
            },
            id: &event_id,
            summary: if uncertain {
                "Core could not confirm the target receipt"
            } else {
                "Watcher attempts exhausted"
            },
            detail: if uncertain {
                FailureCode::EffectUnconfirmed.as_str()
            } else {
                code.as_str()
            },
            urgent: true,
        },
        timer.shadow,
        now,
    )
    .await?;
    Ok(if uncertain {
        Completion::EffectUnconfirmed
    } else {
        Completion::DeadLettered
    })
}
