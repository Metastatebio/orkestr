//! Core runs the schedule and subscription state of installed watchers and
//! hooks. Nothing here executes a capability: a trusted runner claims work,
//! performs it elsewhere and reports the outcome. Every effect is recorded
//! once under an idempotency key, and only an `active` current install holds a
//! schedule or a subscription. While lock operations stay disabled no row can
//! become `active`, so this module is inert in production.
use super::{schedule, *};
use crate::operator_alerts::record_core_alert;
use orkestr_v2_contracts::{
    capability::{CapabilityKind, EventName, ManifestV1, WatcherOverlap, WatcherTrigger},
    operator_alerts::{AlertEvent, Severity},
};
use sqlx::Row;
use uuid::Uuid;

pub const HOOK_ATTEMPTS: i64 = 5;
const HOOK_LEASE_MS: i64 = 60_000;
const HOOK_BACKOFF_MS: i64 = 5_000;
const HOOK_BACKOFF_MAX_MS: i64 = 5 * 60_000;
const PAYLOAD_MAX: usize = 16 * 1024;
const ACTIVE: &str = "current_install=1 AND lifecycle='active'";

#[derive(Debug, PartialEq, Eq)]
pub struct EventReceipt {
    pub seq: i64,
    pub duplicate: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct RunnerSync {
    pub schedules_created: usize,
    pub schedules_released: usize,
    pub subscriptions_created: usize,
    pub subscriptions_released: usize,
    pub refused_schedules: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchClaim {
    pub capability_seq: i64,
    pub run_id: Uuid,
    pub scheduled_at_ms: i64,
    pub attempt: i64,
    /// The runner must stop and report by this time or Core treats the attempt as failed.
    pub deadline_at_ms: i64,
    pub effect_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookDelivery {
    pub capability_seq: i64,
    pub event_seq: i64,
    pub event_name: String,
    pub payload: String,
    pub attempt: i64,
    pub effect_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOutcome {
    Succeeded,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Completion {
    /// The effect was recorded and the schedule or cursor advanced.
    Applied,
    /// An earlier report already recorded this effect; nothing changed.
    Duplicate,
    /// The capability was disabled, replaced or the attempt timed out.
    Released,
    RetryAt(i64),
    DeadLettered,
}

#[derive(FromRow)]
struct Timer {
    capability_seq: i64,
    owner_id: String,
    manifest: String,
    next_run_at_ms: i64,
    state: String,
    scheduled_at_ms: Option<i64>,
    attempt: i64,
    deadline_at_ms: Option<i64>,
    retry_at_ms: Option<i64>,
    queued: bool,
}

fn rank(severity: Severity) -> u8 {
    match severity {
        Severity::Info | Severity::Ok => 0,
        Severity::Warn => 1,
        Severity::Crit => 2,
    }
}

fn manifest_of(text: &str) -> Result<CapabilityManifest> {
    serde_json::from_str(text).map_err(unavailable)
}

fn watcher(manifest: &ManifestV1) -> Result<&WatcherTrigger> {
    match &manifest.kind {
        CapabilityKind::Watcher { trigger, .. } => Ok(trigger),
        _ => Err(ResourceError::Unavailable),
    }
}

struct Raise<'a> {
    owner: &'a str,
    manifest: &'a ManifestV1,
    name: &'a str,
    event_id: String,
    title: String,
    what: String,
    /// Dead letters and exhausted retries must reach the owner route. Routine
    /// degraded states follow the capability's own route and digest default.
    urgent: bool,
}

async fn raise(tx: &mut Transaction<'_, Sqlite>, alert: Raise<'_>, now: i64) -> Result<()> {
    let default = alert.manifest.alert_route.default;
    let severity = if alert.urgent && rank(default) < rank(Severity::Warn) {
        Severity::Warn
    } else if matches!(default, Severity::Ok) {
        Severity::Info
    } else {
        default
    };
    let event = AlertEvent {
        source: format!("capability:{}", alert.manifest.id.as_str()),
        name: alert.name.to_owned(),
        event_id: alert.event_id,
        severity,
        action_item: rank(severity) > 0,
        case_id: None,
        title: alert.title,
        what: Some(alert.what),
        impact: None,
        action: Some(format!(
            "Owner route: {}",
            alert.manifest.owner.thread.as_str()
        )),
        link: None,
        occurred_at: Some(now),
        first_seen: None,
    };
    record_core_alert(tx, alert.owner, &event, now)
        .await
        .map_err(unavailable)?;
    Ok(())
}

fn short(text: &str) -> String {
    let line: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(200)
        .collect();
    if line.trim().is_empty() {
        "no detail".into()
    } else {
        line
    }
}

async fn record_effect(
    tx: &mut Transaction<'_, Sqlite>,
    key: &str,
    seq: i64,
    kind: &str,
    now: i64,
) -> Result<bool> {
    let inserted = sqlx::query(
        "INSERT INTO capability_effects(effect_key,capability_seq,kind,at_ms) VALUES(?,?,?,?)
         ON CONFLICT(effect_key) DO NOTHING",
    )
    .bind(key)
    .bind(seq)
    .bind(kind)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(unavailable)?
    .rows_affected();
    sqlx::query("UPDATE capability_versions SET last_run_at_ms=? WHERE seq=?")
        .bind(now)
        .bind(seq)
        .execute(&mut **tx)
        .await
        .map_err(unavailable)?;
    Ok(inserted == 1)
}

impl Store {
    /// Appends one typed event. A repeated `(owner, name, key)` is a duplicate
    /// and keeps the original sequence; reusing a key for other bytes is refused.
    pub async fn publish_capability_event(
        &self,
        owner: &OwnerId,
        name: &str,
        key: &str,
        payload: &serde_json::Value,
    ) -> Result<EventReceipt> {
        serde_json::from_value::<EventName>(serde_json::Value::String(name.into()))
            .map_err(|_| ResourceError::Invalid)?;
        if key.is_empty() || key.len() > 128 || key.chars().any(char::is_control) {
            return Err(ResourceError::Invalid);
        }
        let body = json(payload)?;
        if !payload.is_object() || body.len() > PAYLOAD_MAX {
            return Err(ResourceError::Invalid);
        }
        let sha = crate::digest(&body);
        let mut tx = self.registry_write().await?;
        let existing: Option<(i64, String)> = sqlx::query_as(
            "SELECT seq,payload_sha256 FROM capability_events WHERE owner_id=? AND event_name=? AND event_key=?",
        )
        .bind(owner.to_string())
        .bind(name)
        .bind(key)
        .fetch_optional(&mut *tx)
        .await
        .map_err(unavailable)?;
        let receipt = match existing {
            Some((seq, previous)) if previous == sha => EventReceipt {
                seq,
                duplicate: true,
            },
            Some(_) => return Err(ResourceError::Conflict("capability_event_key_reuse")),
            None => {
                let seq = sqlx::query(
                    "INSERT INTO capability_events(owner_id,event_name,event_key,payload,payload_sha256,at_ms)
                     VALUES(?,?,?,?,?,?)",
                )
                .bind(owner.to_string())
                .bind(name)
                .bind(key)
                .bind(&body)
                .bind(&sha)
                .bind(now_ms())
                .execute(&mut *tx)
                .await
                .map_err(unavailable)?
                .last_insert_rowid();
                EventReceipt {
                    seq,
                    duplicate: false,
                }
            }
        };
        self.commit_registry_write(tx).await?;
        Ok(receipt)
    }

    /// Creates schedules and subscriptions for active current installs and
    /// releases every one whose capability is no longer active and current.
    /// Safe to repeat; a restart simply calls it again.
    pub async fn sync_capability_runner(&self, now: i64) -> Result<RunnerSync> {
        let mut tx = self.registry_write().await?;
        let mut report = RunnerSync::default();
        let rows: Vec<(i64, String, String)> = sqlx::query_as(&format!(
            "SELECT seq,owner_id,manifest FROM capability_versions WHERE {ACTIVE} ORDER BY seq"
        ))
        .fetch_all(&mut *tx)
        .await
        .map_err(unavailable)?;
        for (seq, owner, text) in rows {
            let manifest = manifest_of(&text)?;
            let manifest = manifest.v1();
            match &manifest.kind {
                CapabilityKind::Watcher { trigger, .. } => {
                    let present: bool = sqlx::query_scalar(
                        "SELECT EXISTS(SELECT 1 FROM capability_watch_timers WHERE capability_seq=?)",
                    )
                    .bind(seq)
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(unavailable)?;
                    if present {
                        continue;
                    }
                    let Some(next) = schedule::next_fire(trigger.schedule.as_str(), now) else {
                        report.refused_schedules += 1;
                        raise(
                            &mut tx,
                            Raise {
                                owner: &owner,
                                manifest,
                                name: "schedule_unsupported",
                                event_id: format!("{seq}"),
                                title: format!("{} has no schedule Core can run", manifest.id.as_str()),
                                what: "The watcher schedule is outside the supported calendar subset, so it is not scheduled.".into(),
                                urgent: true,
                            },
                            now,
                        )
                        .await?;
                        continue;
                    };
                    sqlx::query("INSERT INTO capability_watch_timers(capability_seq,next_run_at_ms) VALUES(?,?)")
                        .bind(seq)
                        .bind(next)
                        .execute(&mut *tx)
                        .await
                        .map_err(unavailable)?;
                    report.schedules_created += 1;
                }
                CapabilityKind::Hook { .. } => {
                    let created = sqlx::query(
                        "INSERT INTO capability_hook_cursors(capability_seq,last_seq)
                         SELECT ?,coalesce(max(seq),0) FROM capability_events WHERE owner_id=?
                         ON CONFLICT(capability_seq) DO NOTHING",
                    )
                    .bind(seq)
                    .bind(&owner)
                    .execute(&mut *tx)
                    .await
                    .map_err(unavailable)?
                    .rows_affected();
                    report.subscriptions_created += created as usize;
                }
                _ => {}
            }
        }
        let inactive =
            format!("capability_seq NOT IN (SELECT seq FROM capability_versions WHERE {ACTIVE})");
        report.schedules_released = sqlx::query(&format!(
            "DELETE FROM capability_watch_timers WHERE {inactive}"
        ))
        .execute(&mut *tx)
        .await
        .map_err(unavailable)?
        .rows_affected() as usize;
        report.subscriptions_released = sqlx::query(&format!(
            "DELETE FROM capability_hook_cursors WHERE {inactive}"
        ))
        .execute(&mut *tx)
        .await
        .map_err(unavailable)?
        .rows_affected() as usize;
        sqlx::query(&format!(
            "DELETE FROM capability_hook_failures WHERE state='retry' AND {inactive}"
        ))
        .execute(&mut *tx)
        .await
        .map_err(unavailable)?;
        self.commit_registry_write(tx).await?;
        Ok(report)
    }

    /// Hands out due watcher runs. Overlap, retry and deadline are decided here
    /// from durable rows, so a restart reproduces the same decisions.
    pub async fn claim_watcher_runs(&self, now: i64) -> Result<Vec<WatchClaim>> {
        let mut tx = self.registry_write().await?;
        let timers: Vec<Timer> = sqlx::query_as(
            "SELECT t.*,v.owner_id,v.manifest FROM capability_watch_timers t
             JOIN capability_versions v ON v.seq=t.capability_seq ORDER BY t.capability_seq",
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(unavailable)?;
        let mut claims = Vec::new();
        for timer in timers {
            let manifest = manifest_of(&timer.manifest)?;
            let manifest = manifest.v1();
            let trigger = watcher(manifest)?;
            let expression = trigger.schedule.as_str();
            let upcoming = |after: i64| schedule::next_fire(expression, after).unwrap_or(i64::MAX);
            match timer.state.as_str() {
                "running" => {
                    if timer.deadline_at_ms.is_some_and(|at| at <= now) {
                        fail_attempt(&mut tx, &timer, manifest, now, "deadline exceeded").await?;
                    } else if timer.next_run_at_ms <= now {
                        let queue = matches!(trigger.overlap, WatcherOverlap::Queue);
                        sqlx::query(
                            "UPDATE capability_watch_timers SET next_run_at_ms=?, queued=queued|? WHERE capability_seq=?",
                        )
                        .bind(upcoming(now))
                        .bind(queue)
                        .bind(timer.capability_seq)
                        .execute(&mut *tx)
                        .await
                        .map_err(unavailable)?;
                    }
                }
                "retry" => {
                    if timer.retry_at_ms.is_some_and(|at| at <= now) {
                        claims.push(
                            start(
                                &mut tx,
                                &timer,
                                trigger,
                                timer.scheduled_at_ms.unwrap_or(now),
                                timer.attempt + 1,
                                now,
                                timer.next_run_at_ms,
                            )
                            .await?,
                        );
                    } else if timer.next_run_at_ms <= now {
                        sqlx::query("UPDATE capability_watch_timers SET next_run_at_ms=? WHERE capability_seq=?")
                            .bind(upcoming(now))
                            .bind(timer.capability_seq)
                            .execute(&mut *tx)
                            .await
                            .map_err(unavailable)?;
                    }
                }
                _ if timer.next_run_at_ms <= now => {
                    claims.push(
                        start(
                            &mut tx,
                            &timer,
                            trigger,
                            timer.next_run_at_ms,
                            1,
                            now,
                            upcoming(now),
                        )
                        .await?,
                    );
                }
                _ => {}
            }
        }
        self.commit_registry_write(tx).await?;
        Ok(claims)
    }

    /// Reports one claimed watcher attempt. Only the holder of the live run id
    /// can record the effect, so a timed-out or replaced run cannot write.
    pub async fn finish_watcher_run(
        &self,
        run_id: Uuid,
        outcome: &RunOutcome,
        now: i64,
    ) -> Result<Completion> {
        let mut tx = self.registry_write().await?;
        let timer: Option<Timer> = sqlx::query_as(
            "SELECT t.*,v.owner_id,v.manifest FROM capability_watch_timers t
             JOIN capability_versions v ON v.seq=t.capability_seq WHERE t.run_id=? AND t.state='running'",
        )
        .bind(run_id.to_string())
        .fetch_optional(&mut *tx)
        .await
        .map_err(unavailable)?;
        let Some(timer) = timer else {
            self.commit_registry_write(tx).await?;
            return Ok(Completion::Released);
        };
        let manifest = manifest_of(&timer.manifest)?;
        let manifest = manifest.v1();
        let completion = match outcome {
            RunOutcome::Succeeded => {
                let key = format!(
                    "watch:{}:{}",
                    timer.capability_seq,
                    timer.scheduled_at_ms.unwrap_or_default()
                );
                let fresh =
                    record_effect(&mut tx, &key, timer.capability_seq, "watch", now).await?;
                let next = if timer.queued {
                    timer.next_run_at_ms.min(now)
                } else {
                    timer.next_run_at_ms
                };
                sqlx::query(
                    "UPDATE capability_watch_timers SET state='idle',run_id=NULL,scheduled_at_ms=NULL,attempt=0,
                     deadline_at_ms=NULL,retry_at_ms=NULL,queued=0,next_run_at_ms=? WHERE capability_seq=?",
                )
                .bind(next)
                .bind(timer.capability_seq)
                .execute(&mut *tx)
                .await
                .map_err(unavailable)?;
                resolve_health_alert(&mut tx, &timer.owner_id, manifest, "watcher_failed", now)
                    .await?;
                if fresh {
                    Completion::Applied
                } else {
                    Completion::Duplicate
                }
            }
            RunOutcome::Failed(reason) => {
                fail_attempt(&mut tx, &timer, manifest, now, reason).await?
            }
        };
        self.commit_registry_write(tx).await?;
        Ok(completion)
    }

    /// Next undelivered event for each active hook subscriber, one per
    /// subscriber, in event order. A claim holds a short lease; an expired
    /// lease (for example after a restart) is claimed again.
    pub async fn claim_hook_deliveries(&self, now: i64, limit: usize) -> Result<Vec<HookDelivery>> {
        let mut tx = self.registry_write().await?;
        let cursors: Vec<(i64, i64, String, String)> = sqlx::query_as(
            "SELECT c.capability_seq,c.last_seq,v.owner_id,v.manifest FROM capability_hook_cursors c
             JOIN capability_versions v ON v.seq=c.capability_seq
             WHERE c.lease_until_ms IS NULL OR c.lease_until_ms<=? ORDER BY c.capability_seq",
        )
        .bind(now)
        .fetch_all(&mut *tx)
        .await
        .map_err(unavailable)?;
        let mut claims = Vec::new();
        for (seq, last, owner, text) in cursors {
            if claims.len() >= limit {
                break;
            }
            let manifest = manifest_of(&text)?;
            let CapabilityKind::Hook { subscribes, .. } = &manifest.v1().kind else {
                continue;
            };
            let Some(event) = next_event(&mut tx, &owner, last, subscribes).await? else {
                continue;
            };
            let failure: Option<(String, i64, Option<i64>)> = sqlx::query_as(
                "SELECT state,attempts,retry_at_ms FROM capability_hook_failures WHERE capability_seq=? AND event_seq=?",
            )
            .bind(seq)
            .bind(event.0)
            .fetch_optional(&mut *tx)
            .await
            .map_err(unavailable)?;
            let attempts = match failure {
                Some((state, _, _)) if state == "dead" => continue,
                Some((_, _, Some(at))) if at > now => continue,
                Some((_, attempts, _)) => attempts,
                None => 0,
            };
            sqlx::query(
                "UPDATE capability_hook_cursors SET lease_until_ms=? WHERE capability_seq=?",
            )
            .bind(now + HOOK_LEASE_MS)
            .bind(seq)
            .execute(&mut *tx)
            .await
            .map_err(unavailable)?;
            claims.push(HookDelivery {
                capability_seq: seq,
                event_seq: event.0,
                event_name: event.1,
                payload: event.2,
                attempt: attempts + 1,
                effect_key: format!("hook:{seq}:{}", event.0),
            });
        }
        self.commit_registry_write(tx).await?;
        Ok(claims)
    }

    /// Reports one delivery. Success records the effect and moves the
    /// subscriber's cursor in one transaction; the same report twice is a
    /// duplicate. The fifth failure dead-letters the event, moves the cursor
    /// past it and raises an alert on the capability's owner route.
    pub async fn complete_hook_delivery(
        &self,
        capability_seq: i64,
        event_seq: i64,
        outcome: &RunOutcome,
        now: i64,
    ) -> Result<Completion> {
        let mut tx = self.registry_write().await?;
        let cursor: Option<(i64, String, String)> = sqlx::query_as(
            "SELECT c.last_seq,v.owner_id,v.manifest FROM capability_hook_cursors c
             JOIN capability_versions v ON v.seq=c.capability_seq WHERE c.capability_seq=?",
        )
        .bind(capability_seq)
        .fetch_optional(&mut *tx)
        .await
        .map_err(unavailable)?;
        let Some((last, owner, text)) = cursor else {
            self.commit_registry_write(tx).await?;
            return Ok(Completion::Released);
        };
        if event_seq <= last {
            self.commit_registry_write(tx).await?;
            return Ok(Completion::Duplicate);
        }
        let manifest = manifest_of(&text)?;
        let manifest = manifest.v1();
        let CapabilityKind::Hook { subscribes, .. } = &manifest.kind else {
            return Err(ResourceError::Unavailable);
        };
        let next = next_event(&mut tx, &owner, last, subscribes).await?;
        let Some((expected, name, _)) = next.filter(|event| event.0 == event_seq) else {
            return Err(ResourceError::Conflict("capability_event_out_of_order"));
        };
        let completion = match outcome {
            RunOutcome::Succeeded => {
                record_effect(
                    &mut tx,
                    &format!("hook:{capability_seq}:{expected}"),
                    capability_seq,
                    "hook",
                    now,
                )
                .await?;
                advance(&mut tx, capability_seq, expected).await?;
                sqlx::query(
                    "DELETE FROM capability_hook_failures WHERE capability_seq=? AND event_seq=?",
                )
                .bind(capability_seq)
                .bind(expected)
                .execute(&mut *tx)
                .await
                .map_err(unavailable)?;
                resolve_health_alert(&mut tx, &owner, manifest, "hook_dead_letter", now).await?;
                Completion::Applied
            }
            RunOutcome::Failed(reason) => {
                let attempts: i64 = sqlx::query_scalar(
                    "SELECT coalesce((SELECT attempts FROM capability_hook_failures WHERE capability_seq=? AND event_seq=?),0)+1",
                )
                .bind(capability_seq)
                .bind(expected)
                .fetch_one(&mut *tx)
                .await
                .map_err(unavailable)?;
                let dead = attempts >= HOOK_ATTEMPTS;
                let retry_at = (!dead).then(|| {
                    now + (HOOK_BACKOFF_MS << (attempts - 1).min(8)).min(HOOK_BACKOFF_MAX_MS)
                });
                sqlx::query(
                    "INSERT INTO capability_hook_failures(capability_seq,event_seq,state,attempts,retry_at_ms,last_error,updated_at_ms)
                     VALUES(?,?,?,?,?,?,?)
                     ON CONFLICT(capability_seq,event_seq) DO UPDATE SET state=excluded.state,attempts=excluded.attempts,
                       retry_at_ms=excluded.retry_at_ms,last_error=excluded.last_error,updated_at_ms=excluded.updated_at_ms",
                )
                .bind(capability_seq)
                .bind(expected)
                .bind(if dead { "dead" } else { "retry" })
                .bind(attempts)
                .bind(retry_at)
                .bind(short(reason))
                .bind(now)
                .execute(&mut *tx)
                .await
                .map_err(unavailable)?;
                if let Some(at) = retry_at {
                    sqlx::query("UPDATE capability_hook_cursors SET lease_until_ms=NULL WHERE capability_seq=?")
                        .bind(capability_seq)
                        .execute(&mut *tx)
                        .await
                        .map_err(unavailable)?;
                    Completion::RetryAt(at)
                } else {
                    advance(&mut tx, capability_seq, expected).await?;
                    raise(
                        &mut tx,
                        Raise {
                            owner: &owner,
                            manifest,
                            name: "hook_dead_letter",
                            event_id: format!("{capability_seq}:{expected}"),
                            title: format!("{} dead-lettered {name}", manifest.id.as_str()),
                            what: format!(
                                "Event {expected} failed {attempts} deliveries: {}",
                                short(reason)
                            ),
                            urgent: true,
                        },
                        now,
                    )
                    .await?;
                    Completion::DeadLettered
                }
            }
        };
        self.commit_registry_write(tx).await?;
        Ok(completion)
    }

    /// Raises (or resolves) one alert per active watcher or hook whose health
    /// probe failed or went stale. Repeats of the same observation dedupe in
    /// the alert API; routine severity follows the capability's own route.
    pub async fn raise_capability_health_alerts(&self, now: i64) -> Result<usize> {
        let mut tx = self.registry_write().await?;
        let rows: Vec<VersionRow> = sqlx::query_as(&format!(
            "SELECT * FROM capability_versions WHERE {ACTIVE} ORDER BY seq"
        ))
        .fetch_all(&mut *tx)
        .await
        .map_err(unavailable)?;
        let mut raised = 0;
        for row in rows {
            let owner: String =
                sqlx::query_scalar("SELECT owner_id FROM capability_versions WHERE seq=?")
                    .bind(row.seq)
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(unavailable)?;
            let manifest = row.manifest()?;
            let manifest = manifest.v1();
            if !matches!(
                manifest.kind,
                CapabilityKind::Watcher { .. } | CapabilityKind::Hook { .. }
            ) {
                continue;
            }
            match row.status(manifest, now)?.health {
                CapabilityHealth::Failed | CapabilityHealth::Stale => {
                    raise(
                        &mut tx,
                        Raise {
                            owner: &owner,
                            manifest,
                            name: "health_failed",
                            event_id: format!(
                                "{}:{}",
                                row.seq,
                                row.health_observed_at_ms.unwrap_or_default()
                            ),
                            title: format!("{} health probe is not passing", manifest.id.as_str()),
                            what: "The latest health observation failed or is stale.".into(),
                            urgent: false,
                        },
                        now,
                    )
                    .await?;
                    raised += 1;
                }
                CapabilityHealth::Healthy => {
                    resolve_health_alert(&mut tx, &owner, manifest, "health_failed", now).await?;
                }
                _ => {}
            }
        }
        self.commit_registry_write(tx).await?;
        Ok(raised)
    }
}

async fn resolve_health_alert(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &str,
    manifest: &ManifestV1,
    name: &str,
    now: i64,
) -> Result<()> {
    let source = format!("capability:{}", manifest.id.as_str());
    let firing: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM operator_alerts WHERE owner_id=? AND source=? AND name=? AND state='firing')",
    )
    .bind(owner)
    .bind(&source)
    .bind(name)
    .fetch_one(&mut **tx)
    .await
    .map_err(unavailable)?;
    if firing {
        let event = AlertEvent {
            source,
            name: name.to_owned(),
            event_id: format!("resolved:{}", Uuid::new_v4()),
            severity: Severity::Ok,
            action_item: false,
            case_id: None,
            title: format!("{} recovered", manifest.id.as_str()),
            what: None,
            impact: None,
            action: None,
            link: None,
            occurred_at: Some(now),
            first_seen: None,
        };
        record_core_alert(tx, owner, &event, now)
            .await
            .map_err(unavailable)?;
    }
    Ok(())
}

async fn next_event(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &str,
    after: i64,
    names: &[EventName],
) -> Result<Option<(i64, String, String)>> {
    let marks = vec!["?"; names.len()].join(",");
    let sql = format!(
        "SELECT seq,event_name,payload FROM capability_events WHERE owner_id=? AND seq>? AND event_name IN ({marks}) ORDER BY seq LIMIT 1"
    );
    let mut query = sqlx::query(&sql).bind(owner).bind(after);
    for name in names {
        query = query.bind(name.as_str());
    }
    let row = query.fetch_optional(&mut **tx).await.map_err(unavailable)?;
    Ok(row.map(|row| (row.get(0), row.get(1), row.get(2))))
}

async fn advance(tx: &mut Transaction<'_, Sqlite>, seq: i64, to: i64) -> Result<()> {
    sqlx::query("UPDATE capability_hook_cursors SET last_seq=?,lease_until_ms=NULL WHERE capability_seq=? AND last_seq<?")
        .bind(to)
        .bind(seq)
        .bind(to)
        .execute(&mut **tx)
        .await
        .map_err(unavailable)?;
    Ok(())
}

async fn start(
    tx: &mut Transaction<'_, Sqlite>,
    timer: &Timer,
    trigger: &WatcherTrigger,
    scheduled: i64,
    attempt: i64,
    now: i64,
    next: i64,
) -> Result<WatchClaim> {
    let run_id = Uuid::new_v4();
    let deadline = now.saturating_add(millis(trigger.deadline.as_str()));
    sqlx::query(
        "UPDATE capability_watch_timers SET state='running',run_id=?,scheduled_at_ms=?,attempt=?,deadline_at_ms=?,
         retry_at_ms=NULL,next_run_at_ms=? WHERE capability_seq=?",
    )
    .bind(run_id.to_string())
    .bind(scheduled)
    .bind(attempt)
    .bind(deadline)
    .bind(next)
    .bind(timer.capability_seq)
    .execute(&mut **tx)
    .await
    .map_err(unavailable)?;
    Ok(WatchClaim {
        capability_seq: timer.capability_seq,
        run_id,
        scheduled_at_ms: scheduled,
        attempt,
        deadline_at_ms: deadline,
        effect_key: format!("watch:{}:{scheduled}", timer.capability_seq),
    })
}

/// A failed or timed-out attempt retries after the manifest backoff, or, with
/// retries exhausted, raises one urgent alert and waits for the next slot.
async fn fail_attempt(
    tx: &mut Transaction<'_, Sqlite>,
    timer: &Timer,
    manifest: &ManifestV1,
    now: i64,
    reason: &str,
) -> Result<Completion> {
    let trigger = watcher(manifest)?;
    let max = trigger
        .retry
        .as_ref()
        .map_or(1, |retry| i64::from(retry.max_attempts.get()));
    if let Some(retry) = trigger.retry.as_ref().filter(|_| timer.attempt < max) {
        let at = now.saturating_add(millis(retry.backoff.as_str()));
        sqlx::query(
            "UPDATE capability_watch_timers SET state='retry',run_id=NULL,deadline_at_ms=NULL,retry_at_ms=? WHERE capability_seq=?",
        )
        .bind(at)
        .bind(timer.capability_seq)
        .execute(&mut **tx)
        .await
        .map_err(unavailable)?;
        return Ok(Completion::RetryAt(at));
    }
    let scheduled = timer.scheduled_at_ms.unwrap_or_default();
    let next = if timer.queued {
        timer.next_run_at_ms.min(now)
    } else {
        timer.next_run_at_ms
    };
    sqlx::query(
        "UPDATE capability_watch_timers SET state='idle',run_id=NULL,scheduled_at_ms=NULL,attempt=0,deadline_at_ms=NULL,
         retry_at_ms=NULL,queued=0,next_run_at_ms=? WHERE capability_seq=?",
    )
    .bind(next)
    .bind(timer.capability_seq)
    .execute(&mut **tx)
    .await
    .map_err(unavailable)?;
    raise(
        tx,
        Raise {
            owner: &timer.owner_id,
            manifest,
            name: "watcher_failed",
            event_id: format!("{}:{scheduled}", timer.capability_seq),
            title: format!(
                "{} watcher failed after {} attempt(s)",
                manifest.id.as_str(),
                timer.attempt
            ),
            what: short(reason),
            urgent: true,
        },
        now,
    )
    .await?;
    Ok(Completion::DeadLettered)
}

#[cfg(test)]
mod tests;
