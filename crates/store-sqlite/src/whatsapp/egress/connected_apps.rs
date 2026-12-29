//! Messages a connected app (an assistant the owner signed in, such as
//! ChatGPT) wrote into a conversation, for the conversation's one chat.
//!
//! The request key names the app's grant, and the grant its label. A voice
//! key's notes come the same way and stay out: the voice app tells its answers
//! itself.
use super::{host_results::ONLY_CHAT, *};

/// One message of a connected app the chat may be shown.
#[derive(Clone, Debug, Eq, PartialEq, sqlx::FromRow)]
pub struct ConnectedAppMessage {
    pub message_id: String,
    pub admitted_ms: i64,
    /// The label of the app's connection.
    pub app: String,
    /// The app asked for WhatsApp delivery itself, so [`super::delegated`]
    /// sends the answer.
    pub answer_registered: bool,
}

impl Store {
    /// The connected apps' messages admitted since `since`. Empty without a
    /// start, and unless `binding_id` is the conversation's only enabled chat.
    pub async fn whatsapp_connected_app_messages(
        &self,
        owner: &str,
        conversation: &str,
        binding_id: &str,
        since: Option<i64>,
    ) -> Result<Vec<ConnectedAppMessage>> {
        let Some(since) = since else {
            return Ok(Vec::new());
        };
        sqlx::query_as(&format!(
            "SELECT m.id AS message_id,g.client_name AS app,
                    CAST(round(unixepoch(e.occurred_at,'subsec')*1000) AS INTEGER) AS admitted_ms,
                    EXISTS(SELECT 1 FROM automatic_reply_inputs p
                       WHERE p.owner_id=m.owner_id AND p.conversation_id=m.conversation_id
                         AND p.source_namespace=?5 AND p.source_identity=m.id) AS answer_registered
             FROM messages m
             JOIN events e ON e.message_id=m.id AND e.kind='message_accepted'
             JOIN message_authors a ON a.message_id=m.id AND a.author='v1_agent'
             JOIN delegated_agent_grants g ON g.owner_id=m.owner_id
              AND substr(m.request_key,5,length(g.agent_id)+1)=g.agent_id||':'
             WHERE m.owner_id=?1 AND m.conversation_id=?2
               AND m.request_key>='mcp:' AND m.request_key<'mcp;'
               AND g.client_name NOT GLOB '* voice key'
               AND unixepoch(e.occurred_at,'subsec')*1000>=?4
               AND {ONLY_CHAT}"
        ))
        .bind(owner)
        .bind(conversation)
        .bind(binding_id)
        .bind(since)
        .bind(delegated::SOURCE)
        .fetch_all(&self.pool)
        .await
        .map_err(db)
    }

    /// The accounts that are the owner's in this chat: his own and the one
    /// Core sends with, as its owner aliases name them.
    pub async fn whatsapp_owner_accounts(&self, binding_id: &str) -> Result<Vec<String>> {
        sqlx::query_scalar(
            "SELECT sender_id FROM whatsapp_ingress_aliases
             WHERE binding_id=? AND role='owner' AND active=1",
        )
        .bind(binding_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db)
    }
}
