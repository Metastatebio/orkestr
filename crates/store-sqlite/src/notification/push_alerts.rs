//! Operator alerts as the browser notifier needs them: posts by the operator
//! written into a chat, and firing alerts that need attention. Read-only and
//! incremental; titles and text never leave the database.
use crate::{db, Result, Store};
use orkestr_v2_contracts::{ConversationId, OwnerId};
use sqlx::Row;
use uuid::Uuid;

/// One post, in the order posts were stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredPost {
    /// Its place in that order; valid while this process runs.
    pub row: i64,
    pub owner_id: String,
    pub conversation: ConversationId,
    pub created_ms: i64,
    /// Written by operator tooling: an alert, not a coordinator message.
    pub operator: bool,
}

/// An alert that needs the owner's attention now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlertAttention {
    pub id: String,
    pub critical: bool,
}

impl Store {
    /// Owners with at least one subscribed live device.
    pub async fn push_owners(&self) -> Result<Vec<OwnerId>> {
        sqlx::query_scalar::<_, String>(
            "SELECT DISTINCT d.owner_id FROM push_subscriptions p JOIN browser_devices d ON d.id=p.device_id
             WHERE d.revoked_at IS NULL AND d.expires_at>unixepoch()",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db)?
        .iter()
        .map(|id| id.parse::<Uuid>().map(OwnerId).map_err(db))
        .collect()
    }

    /// The place of the newest post; 0 without posts.
    pub async fn last_post_row(&self) -> Result<i64> {
        sqlx::query_scalar("SELECT coalesce(max(rowid),0) FROM conversation_posts")
            .fetch_one(&self.pool)
            .await
            .map_err(db)
    }

    /// At most `limit` posts stored after `row`, oldest first.
    pub async fn posts_after_row(&self, row: i64, limit: i64) -> Result<Vec<StoredPost>> {
        sqlx::query(
            "SELECT rowid AS place,owner_id,conversation_id,created_ms,author='operator' AS operator
             FROM conversation_posts WHERE rowid>? ORDER BY rowid LIMIT ?",
        )
        .bind(row)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?
        .iter()
        .map(|row| {
            Ok(StoredPost {
                row: row.get("place"),
                owner_id: row.get("owner_id"),
                conversation: ConversationId(
                    row.get::<&str, _>("conversation_id").parse().map_err(db)?,
                ),
                created_ms: row.get("created_ms"),
                operator: row.get("operator"),
            })
        })
        .collect()
    }

    /// Firing alerts the owner should see now: critical ones, and warnings
    /// that ask for an action.
    pub async fn attention_alerts(&self, owner: &OwnerId) -> Result<Vec<AlertAttention>> {
        Ok(sqlx::query(
            "SELECT id,severity='crit' AS critical FROM operator_alerts
             WHERE owner_id=? AND state='firing' AND (severity='crit' OR (severity='warn' AND action_item=1))",
        )
        .bind(owner.to_string())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?
        .iter()
        .map(|row| AlertAttention {
            id: row.get("id"),
            critical: row.get("critical"),
        })
        .collect())
    }
}

#[cfg(test)]
#[path = "push_alerts_tests.rs"]
mod tests;
