//! Archiving a chat: it leaves the list, its WhatsApp link goes off and its
//! timers stop. The app has no way back.
//!
//! The state is the chat's `sidebar_hidden_entries` row, whose reason starts
//! with [`ARCHIVED_REASON`]. A Core start accepts the paused link only while
//! that row exists.
use crate::conversation_resources::{now_ms, owned, unavailable, ResourceError};
use crate::timers::{pause_conversation_in, FOREVER_MS};
use crate::Store;
use orkestr_v2_contracts::{ConversationArchive, ConversationId, OwnerId};
use sqlx::{Sqlite, SqliteConnection, Transaction};
use std::collections::BTreeSet;

/// Start of the reason of an archived chat's hidden row.
pub(crate) const ARCHIVED_REASON: &str = "Archived by the owner; ";
pub(crate) const ARCHIVED_CONFLICT: &str = "conversation_archived";

/// Whether the chat is archived, by the owner's button or by the older mark
/// of a chat Orkestr created.
pub(crate) async fn archived_in(
    tx: &mut SqliteConnection,
    owner: &str,
    conversation: &str,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM whatsapp_chat_provisions
             WHERE owner_id=?1 AND conversation_id=?2 AND archived=1)
         OR EXISTS(SELECT 1 FROM sidebar_hidden_entries
             WHERE owner_id=?1 AND entry_key='v2:'||?2 AND substr(reason,1,length(?3))=?3)",
    )
    .bind(owner)
    .bind(conversation)
    .bind(ARCHIVED_REASON)
    .fetch_one(tx)
    .await
}

/// The bindings of an account that are off because their chat is archived.
pub(crate) async fn archived_links_in(
    tx: &mut SqliteConnection,
    account: &str,
) -> sqlx::Result<BTreeSet<String>> {
    Ok(sqlx::query_scalar(
        "SELECT b.binding_id FROM whatsapp_ingress_bindings b
         JOIN sidebar_hidden_entries h ON h.owner_id=b.owner_id
          AND h.entry_key='v2:'||b.conversation_id
         WHERE b.account_id=? AND b.state='paused' AND substr(h.reason,1,length(?))=?",
    )
    .bind(account)
    .bind(ARCHIVED_REASON)
    .bind(ARCHIVED_REASON)
    .fetch_all(tx)
    .await?
    .into_iter()
    .collect())
}

impl Store {
    /// The account's bindings that are off because their chat is archived.
    pub async fn archived_whatsapp_links(
        &self,
        account: &str,
    ) -> Result<BTreeSet<String>, ResourceError> {
        let mut connection = self.pool.acquire().await.map_err(unavailable)?;
        archived_links_in(&mut connection, account)
            .await
            .map_err(unavailable)
    }

    /// Whether the chat is archived and whether its WhatsApp link is on
    /// (`None`: it has none).
    pub async fn conversation_archive(
        &self,
        credential: &str,
        owner: &OwnerId,
        conversation: &ConversationId,
    ) -> Result<ConversationArchive, ResourceError> {
        let mut tx = self.sidebar_scope(credential, owner, false).await?;
        owned(&mut tx, owner, conversation).await?;
        let value = state(&mut tx, owner, conversation).await?;
        tx.commit().await.map_err(unavailable)?;
        Ok(value)
    }

    /// Archive a chat; repeating it changes nothing.
    pub async fn archive_conversation(
        &self,
        credential: &str,
        owner: &OwnerId,
        conversation: &ConversationId,
    ) -> Result<ConversationArchive, ResourceError> {
        let mut tx = self.sidebar_scope(credential, owner, true).await?;
        owned(&mut tx, owner, conversation).await?;
        let (owner_id, id) = (owner.to_string(), conversation.to_string());
        // A message already handed to the leaf may still go out and settles
        // as usual; nothing else leaves any more.
        for sql in [
            "UPDATE whatsapp_ingress_bindings SET state='paused'
             WHERE owner_id=? AND conversation_id=? AND state='enabled'",
            "UPDATE whatsapp_sends SET state='refused',retry_at_ms=NULL,
             updated_ms=max(updated_ms,unixepoch()*1000)
             WHERE state IN ('queued','retry_wait') AND binding_id IN
               (SELECT binding_id FROM whatsapp_ingress_bindings
                WHERE owner_id=? AND conversation_id=?)",
        ] {
            sqlx::query(sql)
                .bind(&owner_id)
                .bind(&id)
                .execute(&mut *tx)
                .await
                .map_err(unavailable)?;
        }
        pause_conversation_in(&mut tx, owner, &id, Some(FOREVER_MS))
            .await
            .map_err(unavailable)?;
        sqlx::query(
            "INSERT INTO sidebar_hidden_entries(owner_id,entry_key,reason,hidden_at_ms)
             VALUES(?,'v2:'||?,?||'WhatsApp and timers stopped',?)
             ON CONFLICT(owner_id,entry_key) DO UPDATE SET reason=excluded.reason",
        )
        .bind(&owner_id)
        .bind(&id)
        .bind(ARCHIVED_REASON)
        .bind(now_ms())
        .execute(&mut *tx)
        .await
        .map_err(unavailable)?;
        let value = state(&mut tx, owner, conversation).await?;
        tx.commit().await.map_err(unavailable)?;
        Ok(value)
    }
}

async fn state(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &OwnerId,
    conversation: &ConversationId,
) -> Result<ConversationArchive, ResourceError> {
    let (owner, conversation) = (owner.to_string(), conversation.to_string());
    let archived = archived_in(&mut *tx, &owner, &conversation)
        .await
        .map_err(unavailable)?;
    let whatsapp_link = sqlx::query_scalar(
        "SELECT max(state='enabled') FROM whatsapp_ingress_bindings
         WHERE owner_id=? AND conversation_id=? AND state<>'revoked'",
    )
    .bind(&owner)
    .bind(&conversation)
    .fetch_one(&mut **tx)
    .await
    .map_err(unavailable)?;
    let name = sqlx::query_scalar(
        "SELECT coalesce((SELECT name FROM conversation_directory
         WHERE owner_id=? AND conversation_id=?),'')",
    )
    .bind(&owner)
    .bind(&conversation)
    .fetch_one(&mut **tx)
    .await
    .map_err(unavailable)?;
    Ok(ConversationArchive {
        name,
        archived,
        whatsapp_link,
    })
}

#[cfg(test)]
#[path = "archive_tests.rs"]
mod tests;
