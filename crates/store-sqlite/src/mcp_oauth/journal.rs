//! Owner-scoped thread-bridge invalidations and cursor handoff.
use super::{is_hash, secret_hash, V1_THREADS};
use crate::{db, Store};
use orkestr_v2_application::{Result, StoreError};
use serde::{Deserialize, Serialize};
use sqlx::{Row, SqliteConnection};
use uuid::Uuid;

const RETAINED_CHANGES: i64 = 10_000;
const LAST_CURSOR: i64 = 9_007_199_254_740_991;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct V1Journal {
    /// The owner-specific epoch that V1 returns in every cursor.
    pub epoch: String,
    /// Last cursor excluded from the exported window (zero for a full export).
    pub after: i64,
    pub current: i64,
    pub changes: Vec<JournalChange>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum ChangeKind {
    #[serde(rename = "message.created")]
    Created,
    #[serde(rename = "message.updated")]
    Updated,
    #[serde(rename = "message.deleted")]
    Deleted,
}

impl ChangeKind {
    fn value(self) -> &'static str {
        match self {
            Self::Created => "message.created",
            Self::Updated => "message.updated",
            Self::Deleted => "message.deleted",
        }
    }

    fn from_row(value: &str) -> Self {
        match value {
            "message.created" => Self::Created,
            "message.updated" => Self::Updated,
            "message.deleted" => Self::Deleted,
            _ => unreachable!("checked journal kind"),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct JournalChange {
    pub cursor: i64,
    pub thread_id: String,
    pub message_id: String,
    #[serde(rename = "type")]
    pub kind: ChangeKind,
    pub origin_agent_id: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JournalPage {
    pub events: Vec<JournalEvent>,
    pub cursor: String,
    pub current_cursor: String,
    pub has_more: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JournalEvent {
    pub cursor: String,
    pub thread_id: String,
    pub message_id: String,
    #[serde(rename = "type")]
    pub kind: ChangeKind,
    pub origin_agent_id: Option<String>,
}

fn identifier(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

// V1's requestedMessageId allows namespaced IDs in addition to generated UUIDs.
fn message_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 160
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
}

async fn insert(conn: &mut SqliteConnection, owner: &str, change: &JournalChange) -> Result<()> {
    sqlx::query(
        "INSERT INTO mcp_bridge_changes(owner_id,cursor,thread_id,message_id,kind,origin_agent_id)
         VALUES (?,?,?,?,?,?)",
    )
    .bind(owner)
    .bind(change.cursor)
    .bind(&change.thread_id)
    .bind(&change.message_id)
    .bind(change.kind.value())
    .bind(&change.origin_agent_id)
    .execute(conn)
    .await
    .map_err(db)?;
    Ok(())
}

pub(super) async fn import(
    conn: &mut SqliteConnection,
    owner: &str,
    source: &V1Journal,
) -> Result<u32> {
    let count = source.changes.len() as i64;
    if !is_hash(&source.epoch)
        || source.after < 0
        || !(source.after..=LAST_CURSOR).contains(&source.current)
        || source.current - source.after != count
        || source.changes.iter().enumerate().any(|(i, event)| {
            event.cursor != source.after + i as i64 + 1
                || !identifier(&event.thread_id, 128)
                || !message_identifier(&event.message_id)
                || !event
                    .origin_agent_id
                    .as_deref()
                    .is_none_or(|id| identifier(id, 100))
        })
    {
        return Err(StoreError::Invalid);
    }
    let digest = secret_hash(&serde_json::to_string(source).map_err(|_| StoreError::Invalid)?);
    let known: Option<Option<String>> =
        sqlx::query_scalar("SELECT import_digest FROM mcp_bridge_journal WHERE owner_id=?")
            .bind(owner)
            .fetch_optional(&mut *conn)
            .await
            .map_err(db)?;
    if let Some(known) = known {
        return if known.as_deref() == Some(&digest) {
            Ok(0)
        } else {
            Err(StoreError::Conflict)
        };
    }
    let floor = source.after.max(source.current - RETAINED_CHANGES);
    sqlx::query(
        "INSERT INTO mcp_bridge_journal(owner_id,epoch,cursor,retention_floor,import_digest)
         VALUES (?,?,?,?,?)",
    )
    .bind(owner)
    .bind(&source.epoch)
    .bind(source.current)
    .bind(floor)
    .bind(digest)
    .execute(&mut *conn)
    .await
    .map_err(db)?;
    for change in source.changes.iter().skip((floor - source.after) as usize) {
        insert(conn, owner, change).await?;
    }
    Ok((source.current - floor) as u32)
}

async fn start(conn: &mut SqliteConnection, owner: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO mcp_bridge_journal(owner_id,epoch,cursor,retention_floor)
         VALUES (?,?,0,0) ON CONFLICT(owner_id) DO NOTHING",
    )
    .bind(owner)
    .bind(secret_hash(&Uuid::new_v4().to_string()))
    .execute(conn)
    .await
    .map_err(db)?;
    Ok(())
}

/// Append in the same transaction as the visible change.
pub(crate) async fn record(
    conn: &mut SqliteConnection,
    owner: &str,
    thread_id: &str,
    message_id: &str,
    kind: ChangeKind,
    origin_agent_id: Option<&str>,
) -> Result<()> {
    start(conn, owner).await?;
    let (cursor, floor): (i64, i64) = sqlx::query_as(
        "UPDATE mcp_bridge_journal SET cursor=cursor+1,retention_floor=max(retention_floor,cursor+1-?)
         WHERE owner_id=? RETURNING cursor,retention_floor",
    )
    .bind(RETAINED_CHANGES)
    .bind(owner)
    .fetch_one(&mut *conn)
    .await
    .map_err(db)?;
    insert(
        conn,
        owner,
        &JournalChange {
            cursor,
            thread_id: thread_id.into(),
            message_id: message_id.into(),
            kind,
            origin_agent_id: origin_agent_id.map(str::to_owned),
        },
    )
    .await?;
    sqlx::query("DELETE FROM mcp_bridge_changes WHERE owner_id=? AND cursor<=?")
        .bind(owner)
        .bind(floor)
        .execute(conn)
        .await
        .map_err(db)?;
    Ok(())
}

pub(crate) async fn installed(tx: &mut SqliteConnection) -> Result<bool> {
    // Historical stores can admit inputs before migration 0144 creates the journal.
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='mcp_bridge_journal')",
    )
    .fetch_one(tx)
    .await
    .map_err(db)
}

pub(crate) async fn native_source(
    tx: &mut SqliteConnection,
    owner: &str,
    conversation: &str,
) -> Result<Option<String>> {
    sqlx::query_scalar(&format!(
        "SELECT l.source_thread_id FROM {V1_THREADS} l
        JOIN mcp_bridge_journal j ON j.owner_id=l.owner_id
        WHERE l.owner_id=? AND l.conversation_id=?",
    ))
    .bind(owner)
    .bind(conversation)
    .fetch_optional(tx)
    .await
    .map_err(db)
}

/// Feed native changes only for owners whose bridge journal has started.
pub(crate) async fn record_native(
    tx: &mut SqliteConnection,
    owner: &str,
    conversation: &str,
    message: &str,
    kind: ChangeKind,
) -> Result<()> {
    if !installed(tx).await? {
        return Ok(());
    }
    let source = native_source(tx, owner, conversation).await?;
    if let Some(thread) = source {
        record(tx, owner, &thread, message, kind, None).await?;
    }
    Ok(())
}

impl Store {
    /// Returns Conflict if the caller must reset its cursor. Permission
    /// filtering follows the unfiltered page boundary, as in V1.
    pub async fn mcp_bridge_journal(
        &self,
        owner: &str,
        cursor: &str,
        limit: u32,
    ) -> Result<JournalPage> {
        if !(1..=100).contains(&limit) {
            return Err(StoreError::Invalid);
        }
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        start(&mut tx, owner).await?;
        let (epoch, current, floor): (String, i64, i64) = sqlx::query_as(
            "SELECT epoch,cursor,retention_floor FROM mcp_bridge_journal WHERE owner_id=?",
        )
        .bind(owner)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        let after = if cursor.is_empty() {
            floor
        } else {
            let Some(sequence) = cursor
                .strip_prefix(&epoch)
                .and_then(|s| s.strip_prefix(':'))
            else {
                return Err(StoreError::Conflict);
            };
            sequence
                .bytes()
                .all(|b| b.is_ascii_digit())
                .then(|| sequence.parse::<i64>().ok())
                .flatten()
                .filter(|value| (floor..=current).contains(value))
                .ok_or(StoreError::Conflict)?
        };
        let rows = sqlx::query(
            "SELECT cursor, thread_id, message_id, kind, origin_agent_id FROM mcp_bridge_changes
             WHERE owner_id=? AND cursor>? ORDER BY cursor LIMIT ?",
        )
        .bind(owner)
        .bind(after)
        .bind(limit + 1)
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        let events: Vec<JournalEvent> = rows
            .iter()
            .take(limit as usize)
            .map(|row| JournalEvent {
                cursor: format!("{epoch}:{}", row.get::<i64, _>("cursor")),
                thread_id: row.get("thread_id"),
                message_id: row.get("message_id"),
                kind: ChangeKind::from_row(row.get("kind")),
                origin_agent_id: row.get("origin_agent_id"),
            })
            .collect();
        tx.commit().await.map_err(db)?;
        Ok(JournalPage {
            cursor: events
                .last()
                .map(|event| event.cursor.clone())
                .unwrap_or_else(|| format!("{epoch}:{after}")),
            current_cursor: format!("{epoch}:{current}"),
            has_more: rows.len() > limit as usize,
            events,
        })
    }
}
