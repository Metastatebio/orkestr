//! Append-only archived history attached to an owned native conversation.
//! Never writes messages, events, inbox, outbox or execution rows.
//! Retires: W4-09 (archived history from the older runtime)
mod digest;
mod read;
#[cfg(test)]
mod tests;

use crate::{history_import::HistoryError, Store};
pub use digest::{archived_checksum_next, archived_message_canonical, archived_message_digest};
use orkestr_v2_contracts::*;
pub(crate) use read::{selected_mcp_source, MCP_VISIBLE_ARCHIVE};
use sqlx::{Row, Sqlite, Transaction};

type Result<T> = std::result::Result<T, HistoryError>;
const MCP_ACTIVE: &str = "mcp-visibility-v1:active";
const MCP_STAGED: &str = "mcp-visibility-v1:staged/";
const MCP_SEALED: &str = "mcp-visibility-v1:sealed";
fn unavailable(error: impl std::any::Any) -> HistoryError {
    crate::store_diagnostics::unavailable(&error, concat!(module_path!(), "::unavailable"));
    HistoryError::Unavailable
}

struct Source {
    row: i64,
    cursor: i64,
    count: i64,
    checksum: String,
    sealed: bool,
}

impl Store {
    /// Authenticates the exact credential for `owner` and checks conversation
    /// ownership inside the caller's transaction.
    async fn archived_transaction(
        &self,
        credential: &str,
        owner: &OwnerId,
        conversation: &ConversationId,
        write: bool,
    ) -> Result<Transaction<'_, Sqlite>> {
        if self.authority.is_some() || credential.is_empty() || credential.len() > 1024 {
            return Err(HistoryError::Unauthorized);
        }
        if conversation.0.is_nil() {
            return Err(HistoryError::Invalid);
        }
        let mut tx = self
            .pool
            .begin_with(if write { "BEGIN IMMEDIATE" } else { "BEGIN" })
            .await
            .map_err(unavailable)?;
        let sessions: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM auth_sessions WHERE token_hash=? AND owner_id=? AND expires_at>unixepoch()",
        )
        .bind(crate::digest(credential))
        .bind(owner.to_string())
        .fetch_one(&mut *tx)
        .await
        .map_err(unavailable)?;
        if sessions != 1 {
            return Err(HistoryError::Unauthorized);
        }
        let owned: i64 =
            sqlx::query_scalar("SELECT count(*) FROM conversations WHERE id=? AND owner_id=?")
                .bind(conversation.to_string())
                .bind(owner.to_string())
                .fetch_one(&mut *tx)
                .await
                .map_err(unavailable)?;
        if owned != 1 {
            return Err(HistoryError::NotFound);
        }
        Ok(tx)
    }

    /// One atomic batch. Same content is a duplicate; changed content, a taken
    /// position or a gap-filling late arrival is quarantined, never overwritten.
    pub async fn import_archived_history(
        &self,
        credential: &str,
        owner: &OwnerId,
        conversation: &ConversationId,
        request: &ArchivedImportRequest,
    ) -> Result<ArchivedImportReceipt> {
        if !request.is_valid() {
            return Err(HistoryError::Invalid);
        }
        let staged = request.source_instance.strip_prefix(MCP_STAGED);
        if request.source_instance == MCP_ACTIVE
            || staged.is_some_and(|snapshot| {
                snapshot != request.snapshot_id
                    || snapshot.len() > 160
                    || request
                        .messages
                        .iter()
                        .any(|m| m.v1_source_kind().is_none())
            })
        {
            return Err(HistoryError::Invalid);
        }
        let mut tx = self
            .archived_transaction(credential, owner, conversation, true)
            .await?;
        let mut source = source(&mut tx, owner, conversation, request).await?;
        let (mut inserted, mut duplicates, mut quarantined) = (0u32, 0u32, Vec::new());
        for message in &request.messages {
            let digest = archived_message_digest(message);
            let by_id = sqlx::query("SELECT content_digest,source_kind FROM archived_history_messages WHERE source_row=? AND source_message_id=?")
                .bind(source.row).bind(&message.source_message_id)
                .fetch_optional(&mut *tx).await.map_err(unavailable)?;
            let reason = match by_id {
                Some(row)
                    if row.get::<String, _>("content_digest") == digest
                        && (staged.is_none()
                            || row.get::<Option<&str>, _>("source_kind")
                                == message.source_kind.as_deref()) =>
                {
                    duplicates += 1;
                    continue;
                }
                _ if staged.is_some() && source.sealed => return Err(HistoryError::Conflict),
                Some(_) => "content_changed",
                None => {
                    let taken: i64 = sqlx::query_scalar("SELECT count(*) FROM archived_history_messages WHERE source_row=? AND source_position=?")
                        .bind(source.row).bind(message.source_position)
                        .fetch_one(&mut *tx).await.map_err(unavailable)?;
                    if taken != 0 {
                        "position_conflict"
                    } else if message.source_position <= source.cursor {
                        "out_of_order"
                    } else {
                        insert(&mut tx, &source, message, &digest, &request.snapshot_id).await?;
                        source.cursor = message.source_position;
                        source.count += 1;
                        source.checksum = archived_checksum_next(&source.checksum, &digest);
                        inserted += 1;
                        continue;
                    }
                }
            };
            let payload = serde_json::to_string(message).map_err(unavailable)?;
            sqlx::query("INSERT OR IGNORE INTO archived_history_quarantine(source_row,source_message_id,source_position,reason,content_digest,payload,snapshot_id) VALUES(?,?,?,?,?,?,?)")
                .bind(source.row).bind(&message.source_message_id).bind(message.source_position)
                .bind(reason).bind(&digest).bind(payload).bind(&request.snapshot_id)
                .execute(&mut *tx).await.map_err(unavailable)?;
            quarantined.push(ArchivedQuarantine {
                source_message_id: message.source_message_id.clone(),
                source_position: message.source_position,
                reason: reason.into(),
            });
        }
        if !source.sealed {
            sqlx::query("UPDATE archived_history_sources SET cursor=?,message_count=?,checksum=?,last_snapshot_id=? WHERE row_sequence=?")
                .bind(source.cursor).bind(source.count).bind(&source.checksum)
                .bind(&request.snapshot_id).bind(source.row)
                .execute(&mut *tx).await.map_err(unavailable)?;
        }
        let status = read::source_status(&mut tx, source.row).await?;
        tx.commit().await.map_err(unavailable)?;
        Ok(ArchivedImportReceipt {
            conversation_id: conversation.clone(),
            inserted,
            duplicates,
            quarantined,
            source: status,
        })
    }

    /// Activate a complete snapshot, including an empty one, in the same
    /// transaction that verifies the archive projection used by MCP.
    pub async fn select_archived_mcp_refresh(
        &self,
        credential: &str,
        owner: &OwnerId,
        conversation: &ConversationId,
        request: &ArchivedMcpRefresh,
    ) -> Result<ArchivedMcpSelection> {
        if !request.is_valid() {
            return Err(HistoryError::Invalid);
        }
        let mut tx = self
            .archived_transaction(credential, owner, conversation, true)
            .await?;
        let owner_id = owner.to_string();
        let conversation_id = conversation.to_string();
        let thread = &request.source_thread_id;
        let linked: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM conversation_lineage WHERE owner_id=? AND conversation_id=? AND source_thread_id=?)",
        )
        .bind(&owner_id).bind(&conversation_id).bind(thread)
        .fetch_one(&mut *tx).await.map_err(unavailable)?;
        if !linked {
            return Err(HistoryError::NotFound);
        }
        let archived = source(
            &mut tx,
            owner,
            conversation,
            &ArchivedImportRequest {
                source_instance: format!("{MCP_STAGED}{}", request.snapshot_id),
                source_thread_id: thread.clone(),
                snapshot_id: request.snapshot_id.clone(),
                messages: Vec::new(),
            },
        )
        .await?;
        let status = read::source_status(&mut tx, archived.row).await?;
        if status.message_count != request.message_count || status.checksum != request.checksum {
            return Err(HistoryError::Conflict);
        }
        // The reserved metadata row is owner/conversation/thread scoped. A
        // replay can reselect a sealed snapshot independent of insertion order.
        sqlx::query(
            "INSERT INTO archived_history_sources(owner_id,conversation_id,source_instance,source_thread_id,last_snapshot_id)
             VALUES(?,?,?,?,?) ON CONFLICT(owner_id,conversation_id,source_instance,source_thread_id)
             DO UPDATE SET last_snapshot_id=excluded.last_snapshot_id",
        )
        .bind(&owner_id).bind(&conversation_id).bind(MCP_ACTIVE).bind(thread).bind(&status.source_instance)
        .execute(&mut *tx).await.map_err(unavailable)?;
        let selected = selected_mcp_source(&mut tx, &owner_id, &conversation_id, thread).await?;
        if selected != Some(archived.row) {
            return Err(HistoryError::Conflict);
        }
        let (visible_count, visible_checksum) = read::mcp_checksum(&mut tx, archived.row).await?;
        if visible_count != request.visible_count || visible_checksum != request.visible_checksum {
            return Err(HistoryError::Conflict);
        }
        sqlx::query("UPDATE archived_history_sources SET last_snapshot_id=? WHERE row_sequence=?")
            .bind(MCP_SEALED)
            .bind(archived.row)
            .execute(&mut *tx)
            .await
            .map_err(unavailable)?;
        tx.commit().await.map_err(unavailable)?;
        Ok(ArchivedMcpSelection {
            source: status,
            visible_count,
            visible_checksum,
        })
    }
}

async fn source(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &OwnerId,
    conversation: &ConversationId,
    request: &ArchivedImportRequest,
) -> Result<Source> {
    sqlx::query("INSERT OR IGNORE INTO archived_history_sources(owner_id,conversation_id,source_instance,source_thread_id,last_snapshot_id) VALUES(?,?,?,?,?)")
        .bind(owner.to_string()).bind(conversation.to_string())
        .bind(&request.source_instance).bind(&request.source_thread_id).bind(&request.snapshot_id)
        .execute(&mut **tx).await.map_err(unavailable)?;
    let row = sqlx::query("SELECT row_sequence,cursor,message_count,checksum,last_snapshot_id FROM archived_history_sources WHERE owner_id=? AND conversation_id=? AND source_instance=? AND source_thread_id=?")
        .bind(owner.to_string()).bind(conversation.to_string())
        .bind(&request.source_instance).bind(&request.source_thread_id)
        .fetch_one(&mut **tx).await.map_err(unavailable)?;
    Ok(Source {
        row: row.get("row_sequence"),
        cursor: row.get("cursor"),
        count: row.get("message_count"),
        checksum: row.get("checksum"),
        sealed: request.source_instance.starts_with(MCP_STAGED)
            && row.get::<&str, _>("last_snapshot_id") == MCP_SEALED,
    })
}

async fn insert(
    tx: &mut Transaction<'_, Sqlite>,
    source: &Source,
    message: &ArchivedMessage,
    digest: &str,
    snapshot: &str,
) -> Result<()> {
    let attachments = serde_json::to_string(&message.attachments).map_err(unavailable)?;
    sqlx::query("INSERT INTO archived_history_messages(source_row,source_message_id,source_position,source_cursor,role,phase,state,source_kind,created_at,updated_at,text,attachments,content_digest,snapshot_id) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)")
        .bind(source.row).bind(&message.source_message_id).bind(message.source_position)
        .bind(message.source_cursor).bind(&message.role).bind(&message.phase).bind(&message.state)
        .bind(&message.source_kind).bind(&message.created_at).bind(&message.updated_at)
        .bind(&message.text).bind(attachments).bind(digest).bind(snapshot)
        .execute(&mut **tx).await.map_err(unavailable)?;
    Ok(())
}
