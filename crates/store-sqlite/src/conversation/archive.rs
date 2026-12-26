//! Reading the state of an archived chat: its WhatsApp link is paused and its
//! `sidebar_hidden_entries` reason starts with [`ARCHIVED_REASON`].
//!
//! Nothing here archives a chat. A Core start has to understand the state
//! before any release writes it, so that going back one release stays safe.
use crate::conversation_resources::{unavailable, ResourceError};
use crate::Store;
use sqlx::SqliteConnection;
use std::collections::BTreeSet;

/// Start of the reason of an archived chat's hidden row.
pub(crate) const ARCHIVED_REASON: &str = "Archived by the owner; ";
pub(crate) const ARCHIVED_CONFLICT: &str = "conversation_archived";

/// Whether the owner archived the chat.
pub(crate) async fn archived_in(
    tx: &mut SqliteConnection,
    owner: &str,
    conversation: &str,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sidebar_hidden_entries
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
}
