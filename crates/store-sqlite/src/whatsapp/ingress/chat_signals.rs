//! What a leaf shows people in their chats: which messages Core took (the
//! read receipt) and whether an answer is being worked on ("typing…").
//!
//! The leaf asks for this every few seconds. Nothing is written: both signals
//! are best effort and derive from the ingress and run rows alone.
use super::*;
use sqlx::Row;

/// Accepted messages this recent are listed; the leaf marks each one once.
const ACCEPTED_FOR_S: i64 = 3_600;
/// At most this many of a chat's latest ingress events are looked at.
const ACCEPTED_LIMIT: i64 = 32;
/// Work without any new event in the conversation for this long no longer
/// counts. Runs of more than an hour have shown pauses of up to 10 minutes.
const STALLED_AFTER_S: i64 = 900;

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ChatSignal {
    pub chat_id: String,
    pub chat_kind: String,
    /// Provider IDs of the messages Core durably accepted, newest first.
    pub accepted: Vec<String>,
    /// A message of this chat waits for its answer: it is queued, or the Deep
    /// run that took it is alive. Timer and internal turns do not count.
    pub working: bool,
}

impl Store {
    /// Every enabled chat of the account that has something to show.
    pub async fn whatsapp_chat_signals(&self, account: &str) -> Result<Vec<ChatSignal>> {
        let rows = sqlx::query(
            "WITH RECURSIVE bound AS (
               SELECT b.binding_id,b.chat_id,b.chat_kind,b.owner_id,b.conversation_id
               FROM whatsapp_ingress_bindings b
               JOIN whatsapp_transport_accounts a ON a.account_id=b.account_id
               WHERE b.account_id=?1 AND b.state='enabled' AND a.enabled=1),
             asked(binding_id,conversation_id,message_id) AS (
               SELECT b.binding_id,b.conversation_id,i.message_id
               FROM bound b CROSS JOIN reasoning_inbox i
               WHERE i.conversation_id=b.conversation_id AND i.state IN ('queued','claimed')
               UNION
               SELECT b.binding_id,b.conversation_id,i.message_id
               FROM bound b CROSS JOIN production_runs r CROSS JOIN reasoning_inbox i
               WHERE r.owner_id=b.owner_id AND r.conversation_id=b.conversation_id
                 AND r.role='deep' AND r.state IN ('starting','running')
                 AND r.lease_deadline_ms>unixepoch('now','subsec')*1000
                 AND i.conversation_id=r.conversation_id AND i.sequence>=r.scope_sequence
                 AND i.admitted_run_id=r.id
               UNION
               SELECT s.binding_id,s.conversation_id,t.retry_of
               FROM asked s CROSS JOIN message_retries t ON t.message_id=s.message_id)
             SELECT b.chat_id,b.chat_kind,
               (SELECT json_group_array(recent.provider_message_id) FROM (
                  SELECT e.* FROM whatsapp_ingress_events e
                  WHERE e.binding_id=b.binding_id ORDER BY e.sequence DESC LIMIT ?2) recent
                WHERE recent.kind='message' AND recent.state='admitted' AND recent.from_me=0
                  AND recent.observed_at_ms>printf('%019d',(unixepoch()-?3)*1000)) AS accepted,
               EXISTS(SELECT 1 FROM asked s
                      JOIN whatsapp_ingress_events e ON e.message_id=s.message_id
                      WHERE s.binding_id=b.binding_id AND e.binding_id=b.binding_id)
               AND coalesce((SELECT unixepoch(n.occurred_at) FROM events n
                             WHERE n.conversation_id=b.conversation_id
                             ORDER BY n.sequence DESC LIMIT 1),0)>unixepoch()-?4 AS working
             FROM bound b ORDER BY b.binding_id",
        )
        .bind(account)
        .bind(ACCEPTED_LIMIT)
        .bind(ACCEPTED_FOR_S)
        .bind(STALLED_AFTER_S)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        let mut chats = Vec::new();
        for row in rows {
            let accepted: Vec<String> =
                serde_json::from_str(row.get("accepted")).map_err(|_| StoreError::Unavailable)?;
            let working = row.get("working");
            if working || !accepted.is_empty() {
                chats.push(ChatSignal {
                    chat_id: row.get("chat_id"),
                    chat_kind: row.get("chat_kind"),
                    accepted,
                    working,
                });
            }
        }
        Ok(chats)
    }
}
