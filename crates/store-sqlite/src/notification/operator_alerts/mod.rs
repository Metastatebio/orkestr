use crate::ledger::alert_start;
use crate::*;
use orkestr_v2_contracts::operator_alerts::{
    AlertEvent, AlertSnapshot, AlertState, AlertTotals, OperatorAlert, Severity, BATCH_MAX,
    COPIED_PREFIX, LIST_MAX,
};
use orkestr_v2_contracts::task_center::TaskCenterConversation;

mod ended;
mod named;
pub mod rollback;
mod seen;
mod validation;

const RECEIPT_RETENTION_MS: i64 = 30 * 24 * 60 * 60 * 1000;
const RETENTION_MS: i64 = 14 * 24 * 60 * 60 * 1000;
/// A warning that nobody repeats for this long closes; see `close_quiet`.
const QUIET_MS: i64 = 7 * 24 * 60 * 60 * 1000;
const HOUR_MS: i64 = 60 * 60 * 1000;
pub const WRITE_LIMIT: i64 = 1200;
const RETAIN_MAX: i64 = 2000;
/// SQL: an item copied from a mailbox or GitHub (`COPIED_PREFIX`).
const COPIED: &str = "substr(source,1,6)='inbox:'";
/// SQL: a warning about one message or request that asks the owner for nothing. Core closes it
/// when it knows how that ended (`ended`), never for its age.
const ONE_MESSAGE: &str = "(source IN ('v2-window-queue-withdrawn','v2-window-queue-deferred',
    'v2-window-open-failed','root-request-undelivered') AND action_item=0)";

/// SQL: a problem of Orkestr itself, not a copy or a warning about one message.
pub(crate) fn own() -> String {
    format!("(NOT {COPIED} AND NOT {ONE_MESSAGE})")
}

/// SQL: an entry the Inbox shows. A critical one always.
pub(crate) fn listed() -> String {
    format!("(severity='crit' OR {})", own())
}

/// SQL: an open entry that asks the owner for an action.
pub(crate) fn needs_owner() -> String {
    let listed = listed();
    format!("(state='firing' AND action_item=1 AND severity IN ('warn','crit') AND {listed})")
}

/// SQL: an open entry that is listed however many there are.
fn kept() -> String {
    format!("(state='firing' AND severity='crit' OR {})", needs_owner())
}

/// SQL: what the Inbox lists of owner `?1`, whose mark is `?2`, in the order in which it fits. First
/// what is kept, then what he has not seen, oldest opening first. `LIMIT {}` of it is shown.
fn ranked() -> String {
    format!(
        "SELECT a.*, coalesce(m.marker,0) AS opened FROM operator_alerts a
         LEFT JOIN sidebar_read_marks m ON m.owner_id=a.owner_id AND m.entry_key='inbox:open:'||a.id
         WHERE a.owner_id=?1 AND {}
         ORDER BY a.state,{} DESC,coalesce(m.marker,0)>?2 AND a.state='firing' DESC,
           CASE WHEN m.marker>?2 AND a.state='firing' THEN m.marker END,a.last_seen DESC,a.id",
        listed(),
        kept()
    )
}

/// SQL: how many entries owner `?1` is shown.
fn shown() -> String {
    format!(
        "max({LIST_MAX},(SELECT count(*) FROM operator_alerts WHERE owner_id=?1 AND {}))",
        kept()
    )
}

#[derive(Debug)]
pub enum WriteError {
    Unauthorized,
    RateLimited,
    Store(StoreError),
}

impl From<StoreError> for WriteError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

impl Store {
    pub async fn write_operator_alerts(
        &self,
        bearer: &str,
        events: &[AlertEvent],
    ) -> std::result::Result<usize, WriteError> {
        let now = crate::conversation_resources::now_ms();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let owner: String = sqlx::query_scalar(
            "SELECT owner_id FROM service_credentials WHERE token_hash=? AND purpose='alerts'
             AND conversation_scope IS NULL AND revoked=0 AND expires_at>unixepoch()",
        )
        .bind(digest(bearer))
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
        .ok_or(WriteError::Unauthorized)?;

        if events.is_empty() || events.len() > BATCH_MAX {
            return Err(StoreError::Invalid.into());
        }
        sqlx::query("DELETE FROM operator_alert_receipts WHERE owner_id=? AND received_ms<?")
            .bind(&owner)
            .bind(now - RECEIPT_RETENTION_MS)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        let recent: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM operator_alert_receipts WHERE owner_id=? AND received_ms>?",
        )
        .bind(&owner)
        .bind(now - HOUR_MS)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        let mut accepted = 0;
        let mut copied = Vec::new();
        for event in events {
            let action_item = validation::validate(event, now)?;
            let inserted = sqlx::query(
                "INSERT INTO operator_alert_receipts(owner_id,event_key,received_ms) VALUES(?,?,?)
                 ON CONFLICT(owner_id,event_key) DO NOTHING",
            )
            .bind(&owner)
            .bind(event_key(event))
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(db)?
            .rows_affected();
            if inserted == 0 {
                continue;
            }
            accepted += 1;
            if recent + accepted as i64 > WRITE_LIMIT {
                return Err(WriteError::RateLimited);
            }
            upsert(&mut tx, &owner, event, action_item, now).await?;
            if event.source.starts_with(COPIED_PREFIX) {
                copied.push(event);
            }
        }
        crate::timers::mail_start::record(&mut tx, &owner, &copied, now).await;
        if accepted != 0 {
            prune(&mut tx, &owner, now).await?;
        }
        tx.commit().await.map_err(db)?;
        Ok(accepted)
    }

    pub async fn operator_alerts(
        &self,
        browser: &str,
    ) -> std::result::Result<AlertSnapshot, WriteError> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let owner: String = sqlx::query_scalar(
            "SELECT owner_id FROM auth_sessions WHERE token_hash=? AND kind='browser' AND expires_at>unixepoch()",
        )
        .bind(digest(browser))
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
        .ok_or(WriteError::Unauthorized)?;
        let listed = listed();
        let (firing_action, firing, resolved): (u32, u32, u32) = sqlx::query_as(&format!(
            "SELECT count(*) FILTER(WHERE {}),
                    count(*) FILTER(WHERE state='firing'), count(*) FILTER(WHERE state='resolved')
             FROM operator_alerts WHERE owner_id=? AND {listed}",
            needs_owner()
        ))
        .bind(&owner)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        let seen = seen::read(&mut tx, &owner).await?;
        let rows = sqlx::query(&format!(
            "SELECT * FROM ({} LIMIT {}) ORDER BY state,last_seen DESC,id",
            ranked(),
            shown()
        ))
        .bind(&owner)
        .bind(seen)
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        let fixing = alert_start::fixing(&mut tx, &owner)
            .await
            .map_err(|_| StoreError::Unavailable)?;
        let named = named::read(&mut tx, &owner).await?;
        tx.commit().await.map_err(db)?;
        Ok(AlertSnapshot {
            seen,
            truncated: (firing + resolved) as usize > rows.len(),
            totals: AlertTotals {
                firing_action,
                firing,
                resolved,
            },
            alerts: rows
                .into_iter()
                .map(|row| read_alert(row, &fixing, &named))
                .collect(),
        })
    }
}

/// Records an alert raised by Core itself inside the caller's transaction. The
/// same validation, per-event dedupe and upsert apply as for scoped producers.
/// Returns false when this exact event was already recorded.
pub(crate) async fn record_core_alert(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    owner: &str,
    event: &AlertEvent,
    now: i64,
) -> Result<bool> {
    let action_item = validation::validate(event, now)?;
    let inserted = sqlx::query(
        "INSERT INTO operator_alert_receipts(owner_id,event_key,received_ms) VALUES(?,?,?)
         ON CONFLICT(owner_id,event_key) DO NOTHING",
    )
    .bind(owner)
    .bind(event_key(event))
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(db)?
    .rows_affected();
    if inserted == 0 {
        return Ok(false);
    }
    upsert(tx, owner, event, action_item, now).await?;
    prune(tx, owner, now).await?;
    Ok(true)
}

fn event_key(event: &AlertEvent) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    for field in [&event.source, &event.name, &event.event_id] {
        hash.update(field.as_bytes());
        // Validated single-line text excludes the separator.
        hash.update([0]);
    }
    hash.finalize().to_vec()
}

async fn upsert(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    owner: &str,
    event: &AlertEvent,
    action_item: bool,
    now: i64,
) -> Result<()> {
    let at = event.occurred_at.unwrap_or(now);
    let severity = event.severity.as_str();
    let before = situation(tx, owner, event).await?;
    sqlx::query(include_str!("upsert.sql"))
        .bind(Uuid::new_v4().to_string())
        .bind(owner)
        .bind(&event.source)
        .bind(&event.name)
        .bind(severity)
        .bind(severity)
        .bind(action_item)
        .bind(&event.case_id)
        .bind(&event.title)
        .bind(&event.what)
        .bind(&event.impact)
        .bind(&event.action)
        .bind(&event.link)
        .bind(event.first_seen.unwrap_or(at))
        .bind(at)
        .bind(severity)
        .bind(at)
        .bind(now)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    // An older report changes nothing, also not the chat.
    let counts = before.as_ref().is_none_or(|before| at >= before.3);
    if let Some((id, true, critical, _)) = situation(tx, owner, event).await? {
        let opened = match &before {
            Some((_, true, was_critical, _)) => critical && !*was_critical,
            _ => true,
        };
        if opened {
            seen::open(tx, owner, &id, now).await?;
        }
        if counts && event.severity.is_problem() {
            let began = before.is_none_or(|before| !before.1);
            named::write(
                tx,
                owner,
                &id,
                event.chat.as_ref(),
                event.name_only,
                began,
                now,
            )
            .await?;
            alert_start::start(tx, owner, &id, now).await;
        }
    }
    Ok(())
}

/// The id of this event's alert, whether it fires, whether it is critical and its last report.
async fn situation(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    owner: &str,
    event: &AlertEvent,
) -> Result<Option<(String, bool, bool, i64)>> {
    sqlx::query_as(
        "SELECT id,state='firing',severity='crit',last_seen FROM operator_alerts WHERE owner_id=? AND source=? AND name=?",
    )
    .bind(owner)
    .bind(&event.source)
    .bind(&event.name)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)
}

/// Many monitors never report a recovery. Core closes a warning or notice that
/// was not received again for `QUIET_MS`. Never a crit, never one that asks the
/// owner for an action, none of Core's own, which Core resolves itself, and none
/// about one message: its age says nothing about how it ended.
async fn close_quiet(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    owner: &str,
    now: i64,
) -> Result<()> {
    sqlx::query(&format!(
        "UPDATE operator_alerts SET state='resolved',severity='ok',resolved_at=?1
         WHERE owner_id=?2 AND state='firing' AND severity<>'crit' AND action_item=0
           AND updated_ms<?3 AND source NOT LIKE 'capability:%' AND source NOT LIKE 'core:%'
           AND NOT {ONE_MESSAGE}"
    ))
    .bind(now)
    .bind(owner)
    .bind(now - QUIET_MS)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

async fn prune(tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>, owner: &str, now: i64) -> Result<()> {
    close_quiet(tx, owner, now).await?;
    let expired = sqlx::query(
        "DELETE FROM operator_alerts WHERE owner_id=? AND state='resolved' AND resolved_at<?",
    )
    .bind(owner)
    .bind(now - RETENTION_MS)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    let surplus = sqlx::query(&format!(
        "DELETE FROM operator_alerts WHERE id IN (SELECT id FROM operator_alerts WHERE owner_id=?
         ORDER BY severity<>'crit',{COPIED},state,last_seen DESC,id LIMIT -1 OFFSET ?)",
    ))
    .bind(owner)
    .bind(RETAIN_MAX)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    if expired.rows_affected() + surplus.rows_affected() > 0 {
        seen::prune(tx, owner).await?;
        named::prune(tx, owner).await?;
    }
    Ok(())
}

type Chats = [(String, String, String)];

/// The chat of an alert in a list of (alert, chat, its name).
fn chat_of(chats: &Chats, alert: &str) -> Option<TaskCenterConversation> {
    let (_, id, name) = chats.iter().find(|(of, ..)| of == alert)?;
    Some(TaskCenterConversation {
        id: ConversationId(id.parse().ok()?),
        title: Some(name.clone()),
    })
}

fn read_alert(row: sqlx::sqlite::SqliteRow, fixing: &Chats, named: &Chats) -> OperatorAlert {
    let id: String = row.get("id");
    let severity = match row.get::<&str, _>("severity") {
        "info" => Severity::Info,
        "warn" => Severity::Warn,
        "crit" => Severity::Crit,
        _ => Severity::Ok,
    };
    OperatorAlert {
        fixing: chat_of(fixing, &id),
        named: chat_of(named, &id),
        id,
        source: row.get("source"),
        name: row.get("name"),
        severity,
        state: if row.get::<&str, _>("state") == "firing" {
            AlertState::Firing
        } else {
            AlertState::Resolved
        },
        action_item: row.get("action_item"),
        case_id: row.get("case_id"),
        title: row.get("title"),
        what: row.get("what"),
        impact: row.get("impact"),
        action: row.get("action"),
        link: row.get("link"),
        first_seen: row.get("first_seen"),
        last_seen: row.get("last_seen"),
        count: row.get::<i64, _>("count") as u64,
        resolved_at: row.get("resolved_at"),
        updated_ms: row.get("updated_ms"),
        opened: row.get("opened"),
    }
}

#[cfg(test)]
mod ended_tests;
#[cfg(test)]
mod tests;
