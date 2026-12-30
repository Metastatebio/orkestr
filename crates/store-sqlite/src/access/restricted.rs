//! Restricted threads no longer exist. What their stored rows still decide: such
//! a conversation stays closed to ordinary work, and approvals still pending
//! reach the owner.
use crate::conversation_resources::{now_ms, unavailable, ResourceError};
use crate::Store;
use orkestr_v2_contracts::{ConversationId, OwnerId};
use sqlx::Row;
use uuid::Uuid;

type Result<T> = std::result::Result<T, ResourceError>;

impl Store {
    /// Whether this conversation was set up as a restricted thread. The function no longer
    /// exists; such a conversation must never start ordinary work.
    pub async fn is_restricted_conversation(&self, conversation: &ConversationId) -> Result<bool> {
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM restricted_threads WHERE conversation_id=? AND enabled=1",
        )
        .bind(conversation.to_string())
        .fetch_one(&self.pool)
        .await
        .map_err(unavailable)?;
        Ok(n == 1)
    }
}

/// A pending approval: work in a restricted thread is blocked until the owner
/// decides it. The Web Push notifier ("needs you") follows these.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingApproval {
    pub id: String,
    pub owner_id: OwnerId,
    pub conversation_id: ConversationId,
    pub created_at_ms: i64,
}

fn pending_row(r: &sqlx::sqlite::SqliteRow) -> Option<PendingApproval> {
    Some(PendingApproval {
        id: r.get("id"),
        owner_id: OwnerId(Uuid::parse_str(&r.get::<String, _>("owner_id")).ok()?),
        conversation_id: ConversationId(
            Uuid::parse_str(&r.get::<String, _>("conversation_id")).ok()?,
        ),
        created_at_ms: r.get("created_at_ms"),
    })
}

const PENDING_APPROVALS_AFTER: &str =
    "SELECT a.id,t.owner_id,a.conversation_id,a.created_at_ms FROM restricted_approvals a
     JOIN restricted_threads t ON t.conversation_id=a.conversation_id
     WHERE a.state='pending' AND (a.created_at_ms,a.id)>(?,?) AND a.expires_at_ms>?
     ORDER BY a.created_at_ms,a.id LIMIT ?";

impl Store {
    /// Approvals still pending that were created after `after` (by creation
    /// time, then id), oldest first. Approvals expiring at or before the poll
    /// time are excluded.
    pub async fn pending_approvals_after(
        &self,
        after: Option<(i64, &str)>,
        limit: i64,
    ) -> Result<Vec<PendingApproval>> {
        self.pending_approvals_after_at(after, limit, now_ms())
            .await
    }

    async fn pending_approvals_after_at(
        &self,
        after: Option<(i64, &str)>,
        limit: i64,
        now: i64,
    ) -> Result<Vec<PendingApproval>> {
        let (at, id) = after.unwrap_or((i64::MIN, ""));
        let rows = sqlx::query(PENDING_APPROVALS_AFTER)
            .bind(at)
            .bind(id)
            .bind(now)
            .bind(limit)
            .fetch_all(&self.pool)
            .await
            .map_err(unavailable)?;
        Ok(rows.iter().filter_map(pending_row).collect())
    }

    /// Whether this approval still waits for the owner (not decided, not expired).
    pub async fn restricted_approval_pending(&self, id: &str) -> Result<bool> {
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM restricted_approvals WHERE id=? AND state='pending' AND expires_at_ms>?",
        )
        .bind(id)
        .bind(now_ms())
        .fetch_one(&self.pool)
        .await
        .map_err(unavailable)?;
        Ok(n == 1)
    }

    /// The owner's approvals still pending, newest first: what "needs you"
    /// after a notification tap.
    pub async fn owner_pending_approvals(
        &self,
        owner: &OwnerId,
        limit: i64,
    ) -> Result<Vec<PendingApproval>> {
        let rows = sqlx::query(
            "SELECT a.id,t.owner_id,a.conversation_id,a.created_at_ms FROM restricted_approvals a
             JOIN restricted_threads t ON t.conversation_id=a.conversation_id
             WHERE t.owner_id=? AND a.state='pending' AND a.expires_at_ms>?
             ORDER BY a.created_at_ms DESC,a.id LIMIT ?",
        )
        .bind(owner.to_string())
        .bind(now_ms())
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(unavailable)?;
        Ok(rows.iter().filter_map(pending_row).collect())
    }
}

#[cfg(test)]
#[path = "restricted_poll_tests.rs"]
mod poll_tests;
