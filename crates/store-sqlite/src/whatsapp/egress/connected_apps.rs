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
}

/// See [`Store::whatsapp_owner_accounts`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct OwnerAccounts {
    pub ids: Vec<String>,
    /// Orkestr created the group, so its creator is a sending account. In any
    /// other group the creator can be another person.
    pub created_here: bool,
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
                    CAST(round(unixepoch(e.occurred_at,'subsec')*1000) AS INTEGER) AS admitted_ms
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
        .fetch_all(&self.pool)
        .await
        .map_err(db)
    }

    /// Whose accounts are the owner's in this chat.
    ///
    /// The owner role alone is no proof: a chat someone else runs names him as
    /// its owner. A chat created on Core, in turn, may name no number at all. So
    /// an account counts when more than half of the sending account's chats that
    /// name owner numbers name this one.
    pub async fn whatsapp_owner_accounts(&self, binding_id: &str) -> Result<OwnerAccounts> {
        let mut conn = self.pool.acquire().await.map_err(db)?;
        let ids = sqlx::query_scalar(
            "WITH named AS (SELECT DISTINCT a.binding_id,a.sender_id
               FROM whatsapp_ingress_bindings here
               JOIN whatsapp_ingress_bindings b
                 ON b.account_id=here.account_id AND b.owner_id=here.owner_id
                AND b.state='enabled'
               JOIN whatsapp_ingress_aliases a ON a.binding_id=b.binding_id
               WHERE here.binding_id=? AND a.role='owner' AND a.active=1
                 AND instr(a.sender_id,'@')>0)
             SELECT sender_id FROM named GROUP BY sender_id
             HAVING count(*)*2>(SELECT count(DISTINCT binding_id) FROM named)",
        )
        .bind(binding_id)
        .fetch_all(&mut *conn)
        .await
        .map_err(db)?;
        let created_here = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM whatsapp_ingress_bindings b
             JOIN whatsapp_chat_provisions p ON p.owner_id=b.owner_id AND p.chat_id=b.chat_id
             WHERE b.binding_id=?)",
        )
        .bind(binding_id)
        .fetch_one(&mut *conn)
        .await
        .map_err(db)?;
        Ok(OwnerAccounts { ids, created_here })
    }
}
