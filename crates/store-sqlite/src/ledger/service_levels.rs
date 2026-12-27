//! Service levels of the last 28 days, counted from what Core already stores.
use super::*;
use crate::operator_alerts::record_core_alert;
use crate::production_runtime::cut_release::occurred_ms;
use orkestr_v2_contracts::operator_alerts::{AlertEvent, Severity};
use orkestr_v2_contracts::task_center::{ServiceCount, ServiceLevel, ServiceLevels};

const WINDOW_MS: i64 = 28 * 24 * 60 * 60 * 1000;
const STUCK_MS: i64 = 10 * 60 * 1000;
const SOURCE: &str = "core:service-levels";

/// `value`: ?1 owner, ?2 start of the window, ?3 ten minutes ago.
struct Level {
    name: &'static str,
    title: &'static str,
    limit: f64,
    percent: bool,
    value: String,
}

fn levels() -> [Level; 4] {
    [
        Level {
            name: "answer_recorded",
            title: "Answers recorded within 10 seconds",
            limit: 99.0,
            percent: true,
            // A web answer is recorded by the click itself and has no message.
            value: format!(
                "SELECT 100.0*sum(e.id IS NULL OR r.created_ms-{}<=10000)/count(*)
                 FROM ledger_responses r
                 LEFT JOIN events e ON e.message_id=r.source_message_id AND e.kind='message_accepted'
                 WHERE r.owner_id=?1 AND r.actor='owner' AND r.validation='accepted' AND r.created_ms>=?2",
                occurred_ms("e")
            ),
        },
        Level {
            name: "answered_still_open",
            title: "Requests still open 10 minutes after the answer",
            limit: 0.0,
            percent: false,
            value: "SELECT CAST(count(*) AS REAL) FROM ledger_requests
                    WHERE owner_id=?1 AND state='response_received' AND updated_ms<?3".into(),
        },
        Level {
            name: "events_waiting",
            title: "Events without a start after 10 minutes",
            limit: 0.0,
            percent: false,
            // A timer may space its starts; an event inside that space is not late.
            value: "SELECT CAST(count(*) AS REAL) FROM timer_trigger_events e
                    JOIN timer_policies p ON p.owner_id=e.owner_id AND p.namespace=e.namespace
                    WHERE e.owner_id=?1 AND e.state='pending'
                      AND e.received_ms<?3-1000*coalesce(json_extract(p.trigger_json,'$.min_interval_s'),0)".into(),
        },
        Level {
            name: "mail_started",
            title: "Chats started within 7 minutes of a mail",
            limit: 95.0,
            percent: true,
            value: "SELECT 100.0*sum(coalesce(c.due_ms-e.received_ms<=420000,0))/count(*)
                    FROM timer_trigger_events e
                    LEFT JOIN dormant_timer_claims c ON c.claim_id=e.claim_id
                    WHERE e.owner_id=?1 AND e.source='email' AND e.state<>'pending' AND e.received_ms>=?2".into(),
        },
    ]
}

// A changed timer cancels its old claims, also those that ran: these still count.
const COUNTS: &str = "
 SELECT 'open_requests','all',count(*) FROM ledger_requests WHERE owner_id=?1 AND state='open'
 UNION ALL
 SELECT 'oldest_open_request_seconds','all',coalesce((?4-min(created_ms))/1000,0)
  FROM ledger_requests WHERE owner_id=?1 AND state='open'
 UNION ALL
 SELECT 'answers',channel,count(*) FROM ledger_responses
  WHERE owner_id=?1 AND actor='owner' AND validation='accepted' AND created_ms>=?2 GROUP BY channel
 UNION ALL
 SELECT 'events',state,count(*) FROM timer_trigger_events WHERE owner_id=?1 AND received_ms>=?2 GROUP BY state
 UNION ALL
 SELECT 'timer_runs',coalesce(o.kind,'no_result'),count(*) FROM dormant_timer_claims c
  LEFT JOIN timer_outcomes o ON o.claim_id=c.claim_id
  WHERE c.owner_id=?1 AND c.due_ms>=?2 AND (c.cancelled=0 OR o.claim_id IS NOT NULL) GROUP BY 2
 UNION ALL
 SELECT 'deep_runs',r.state,count(*) FROM production_runs r JOIN events e ON e.id=r.event_id
  WHERE r.owner_id=?1 AND r.role='deep'
    AND e.occurred_at>=strftime('%Y-%m-%dT%H:%M:%SZ',?2/1000,'unixepoch') GROUP BY r.state";

impl Store {
    /// Measure every level in one read, then open an inbox entry for a level
    /// that is broken and close it when the level is met again. A level that
    /// cannot be read changes nothing.
    pub async fn check_service_levels(&self) -> Result<Option<ServiceLevels>> {
        let now = now_ms();
        let mut tx = self.pool.begin().await.map_err(unavailable)?;
        let Some(owner) = sqlx::query_scalar::<_, String>("SELECT id FROM owners LIMIT 1")
            .fetch_optional(&mut *tx)
            .await
            .map_err(unavailable)?
        else {
            return Ok(None);
        };
        let mut measured = Vec::new();
        for level in levels() {
            let value = sqlx::query_scalar(&level.value)
                .bind(&owner)
                .bind(now - WINDOW_MS)
                .bind(now - STUCK_MS)
                .fetch_one(&mut *tx)
                .await
                .map_err(unavailable)?;
            measured.push(ServiceLevel {
                name: level.name.into(),
                title: level.title.into(),
                value,
                limit: level.limit,
                percent: level.percent,
            });
        }
        let counts = sqlx::query_as::<_, (String, String, i64)>(COUNTS)
            .bind(&owner)
            .bind(now - WINDOW_MS)
            .bind(now - STUCK_MS)
            .bind(now)
            .fetch_all(&mut *tx)
            .await
            .map_err(unavailable)?;
        let open: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM operator_alerts WHERE owner_id=? AND source=? AND state='firing'",
        )
        .bind(&owner)
        .bind(SOURCE)
        .fetch_all(&mut *tx)
        .await
        .map_err(unavailable)?;
        tx.commit().await.map_err(unavailable)?;

        let changed: Vec<_> = measured
            .iter()
            .filter(|level| level.met().unwrap_or(true) == open.contains(&level.name))
            .map(|level| entry(level, now))
            .collect();
        if !changed.is_empty() {
            let mut tx = self
                .pool
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(unavailable)?;
            for event in &changed {
                record_core_alert(&mut tx, &owner, event, now)
                    .await
                    .map_err(unavailable)?;
            }
            tx.commit().await.map_err(unavailable)?;
        }
        Ok(Some(ServiceLevels {
            read_ms: now,
            levels: measured,
            counts: counts
                .into_iter()
                .map(|(what, outcome, value)| ServiceCount {
                    what,
                    outcome,
                    value,
                })
                .collect(),
        }))
    }
}

fn entry(level: &ServiceLevel, now: i64) -> AlertEvent {
    let unit = if level.percent { " %" } else { "" };
    AlertEvent {
        source: SOURCE.into(),
        name: level.name.clone(),
        event_id: now.to_string(),
        severity: if level.met() == Some(false) {
            Severity::Warn
        } else {
            Severity::Ok
        },
        action_item: false,
        case_id: None,
        title: format!("Service level missed: {}", level.title),
        what: level.value.map(|value| {
            format!(
                "Measured {value:.1}{unit} over 28 days. The level is {:.0}{unit}.",
                level.limit
            )
        }),
        impact: None,
        action: Some("Nothing to do here. This closes by itself when the level is met.".into()),
        link: None,
        occurred_at: Some(now),
        first_seen: None,
    }
}
