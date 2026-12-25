//! What a leaf shows people in their chats: which messages Core took (the
//! read receipt) and whether an answer is being worked on ("typing…").
//!
//! The leaf asks for this every few seconds. Nothing is written: both signals
//! are best effort and derive from the ingress and run rows alone.
use super::*;
use sqlx::Row;

/// Every message accepted this recently is listed; the leaf marks each once.
const ACCEPTED_FOR_S: i64 = 3_600;
/// The answer fits one control frame: half of it for the message IDs.
const ACCEPTED_BYTES: usize =
    orkestr_v2_contracts::whatsapp_transport::ingress::MAX_CONTROL_BYTES / 2;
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
            "WITH RECURSIVE bound AS MATERIALIZED (
               SELECT b.binding_id,b.chat_id,b.chat_kind,b.owner_id,b.conversation_id,
                 -- Messages are accepted in sequence: the list starts after the
                 -- last one that is too old, so only recent rows are read.
                 coalesce((SELECT o.sequence FROM whatsapp_ingress_events o
                   JOIN events a ON a.id=o.accepted_event_id
                   WHERE o.binding_id=b.binding_id
                     AND unixepoch(a.occurred_at)<=unixepoch()-?2
                   ORDER BY o.sequence DESC LIMIT 1),'') AS after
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
                  SELECT e.provider_message_id FROM whatsapp_ingress_events e
                  WHERE e.binding_id=b.binding_id AND e.sequence>b.after
                    AND e.kind='message' AND e.state='admitted' AND e.from_me=0
                  ORDER BY e.sequence DESC) recent) AS accepted,
               EXISTS(SELECT 1 FROM asked s
                      JOIN whatsapp_ingress_events e ON e.message_id=s.message_id
                      WHERE s.binding_id=b.binding_id AND e.binding_id=b.binding_id)
               AND coalesce((SELECT unixepoch(n.occurred_at) FROM events n
                             WHERE n.conversation_id=b.conversation_id
                             ORDER BY n.sequence DESC LIMIT 1),0)>unixepoch()-?3 AS working
             FROM bound b ORDER BY b.binding_id",
        )
        .bind(account)
        .bind(ACCEPTED_FOR_S)
        .bind(STALLED_AFTER_S)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        let mut chats = Vec::new();
        let mut room = ACCEPTED_BYTES;
        for row in rows {
            let mut accepted: Vec<String> =
                serde_json::from_str(row.get("accepted")).map_err(|_| StoreError::Unavailable)?;
            accepted.retain(|id| {
                let left = room.checked_sub(id.len() + 3);
                room = left.unwrap_or(0);
                left.is_some()
            });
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
