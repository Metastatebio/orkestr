//! What the browser notifier needs to know about chats and operator alerts:
//! which chats have a new finished answer the owner has not read or a new post
//! (a coordinator message or an operator alert), and which alerts need attention. Read-only; message text never leaves the database.
use crate::{db, sidebar_visibility::UNLISTED_CONVERSATIONS, Result, Store};
use orkestr_v2_contracts::{ConversationId, OwnerId};
use sqlx::Row;
use uuid::Uuid;

/// The state of the answers a chat accepted after a sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NewAnswer {
    /// Nothing the owner would see (no answer, or only silent `NO_REPLY`).
    None,
    /// Only a first reply so far; the full answer is still being worked on.
    Unfinished,
    /// The newest finished answer.
    Finished { sequence: i64, accepted_ms: i64 },
}

/// How far a chat has come.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatPosition {
    pub conversation: ConversationId,
    /// Its current event sequence.
    pub sequence: i64,
    /// When its newest post was written; 0 without posts.
    pub posted_ms: i64,
}

/// An alert that needs the owner's attention now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlertAttention {
    pub id: String,
    pub title: String,
    pub critical: bool,
}

/// Accepted owner-facing answers after ?3, a finished one first, then the
/// newest. Worker results are not answers. A Fast reply is finished only when
/// the Deep turn for the same input is over: a Deep `NO_REPLY` leaves the
/// Fast reply as the answer, any other Deep answer replaces it.
const NEW_ANSWER: &str = "
SELECT e.sequence, unixepoch(e.occurred_at)*1000 AS accepted_ms,
 (r.role='deep' OR NOT EXISTS(
    SELECT 1 FROM reasoning_inbox i WHERE i.event_id=r.event_id AND i.state IN ('queued','claimed'))
  AND NOT EXISTS(
    SELECT 1 FROM production_runs d WHERE d.owner_id=r.owner_id AND d.conversation_id=r.conversation_id
      AND d.role='deep' AND d.state IN ('starting','running','awaiting_acceptance','cancel_requested'))) AS finished
FROM events e
CROSS JOIN production_acceptances a ON a.event_id=e.id
CROSS JOIN production_runs r ON r.id=a.run_id
WHERE e.conversation_id=?1 AND e.owner_id=?2 AND e.sequence>?3 AND e.kind='execution_accepted'
  AND r.role IN ('fast','deep')
  AND coalesce((SELECT trim(p.text,char(32,9,10,13)) FROM production_payloads p
     CROSS JOIN production_observations o ON o.event_id=p.event_id AND o.kind='progress'
     WHERE p.run_id=a.run_id AND p.owner_id=a.owner_id
     ORDER BY o.run_sequence DESC LIMIT 1),'') NOT IN ('','NO_REPLY')
ORDER BY finished DESC, e.sequence DESC LIMIT 1";

fn uuid(value: &str) -> Result<Uuid> {
    value.parse().map_err(db)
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
        .map(|id| uuid(id).map(OwnerId))
        .collect()
    }

    /// How far every chat of the owner has come.
    pub async fn push_chat_positions(&self, owner: &OwnerId) -> Result<Vec<ChatPosition>> {
        sqlx::query_as::<_, (String, i64, i64)>(
            "SELECT d.conversation_id,c.sequence,coalesce((SELECT max(p.created_ms) FROM conversation_posts p
               WHERE p.owner_id=d.owner_id AND p.conversation_id=d.conversation_id),0) FROM conversation_directory d
             JOIN conversations c ON c.id=d.conversation_id AND c.owner_id=d.owner_id
             WHERE d.owner_id=?",
        )
        .bind(owner.to_string())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?
        .iter()
        .map(|(id, sequence, posted_ms)| {
            Ok(ChatPosition {
                conversation: ConversationId(uuid(id)?),
                sequence: *sequence,
                posted_ms: *posted_ms,
            })
        })
        .collect()
    }

    /// Whether an operator alert is among the chat's posts after `after`.
    pub async fn push_operator_posted(
        &self,
        owner: &OwnerId,
        conversation: &ConversationId,
        after: i64,
    ) -> Result<bool> {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM conversation_posts
             WHERE owner_id=? AND conversation_id=? AND created_ms>? AND author='operator')",
        )
        .bind(owner.to_string())
        .bind(conversation.to_string())
        .bind(after)
        .fetch_one(&self.pool)
        .await
        .map_err(db)
    }

    /// The answers this chat accepted after `after`.
    pub async fn push_new_answer(
        &self,
        owner: &OwnerId,
        conversation: &ConversationId,
        after: i64,
    ) -> Result<NewAnswer> {
        let row = sqlx::query(NEW_ANSWER)
            .bind(conversation.to_string())
            .bind(owner.to_string())
            .bind(after)
            .fetch_optional(&self.pool)
            .await
            .map_err(db)?;
        Ok(match row {
            None => NewAnswer::None,
            Some(row) if row.get::<bool, _>("finished") => NewAnswer::Finished {
                sequence: row.get("sequence"),
                accepted_ms: row.get("accepted_ms"),
            },
            Some(_) => NewAnswer::Unfinished,
        })
    }

    /// The chat's name when it is listed for the owner (not a hidden system
    /// chat or an archived one) and was not read up to `sequence` yet.
    pub async fn push_unread_name(
        &self,
        owner: &OwnerId,
        conversation: &ConversationId,
        sequence: i64,
    ) -> Result<Option<String>> {
        sqlx::query_scalar(&format!(
            "{UNLISTED_CONVERSATIONS}
             SELECT d.name FROM conversation_directory d
             WHERE d.owner_id=?1 AND d.conversation_id=?2
               AND d.conversation_id NOT IN (SELECT id FROM unlisted)
               AND NOT EXISTS(SELECT 1 FROM sidebar_read_marks m
                 WHERE m.owner_id=?1 AND m.entry_key='v2:'||?2 AND m.marker>=?3)"
        ))
        .bind(owner.to_string())
        .bind(conversation.to_string())
        .bind(sequence)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)
    }

    /// The name of one of the owner's chats, hidden or not.
    pub async fn push_conversation_name(
        &self,
        owner: &OwnerId,
        conversation: &ConversationId,
    ) -> Result<Option<String>> {
        sqlx::query_scalar(
            "SELECT name FROM conversation_directory WHERE owner_id=? AND conversation_id=?",
        )
        .bind(owner.to_string())
        .bind(conversation.to_string())
        .fetch_optional(&self.pool)
        .await
        .map_err(db)
    }

    /// Firing alerts the owner should see now: critical ones, and warnings
    /// that ask for an action.
    pub async fn push_alerts(&self, owner: &OwnerId) -> Result<Vec<AlertAttention>> {
        Ok(sqlx::query(
            "SELECT id,title,severity='crit' AS critical FROM operator_alerts
             WHERE owner_id=? AND state='firing' AND (severity='crit' OR (severity='warn' AND action_item=1))",
        )
        .bind(owner.to_string())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?
        .iter()
        .map(|row| AlertAttention {
            id: row.get("id"),
            title: row.get("title"),
            critical: row.get("critical"),
        })
        .collect())
    }
}

#[cfg(test)]
#[path = "push_activity_tests.rs"]
mod tests;
