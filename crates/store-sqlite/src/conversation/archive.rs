//! Archiving a chat: it leaves the list, its WhatsApp link goes off and its
//! timers stop. The app has no way back.
//!
//! The state is the chat's `sidebar_hidden_entries` row with one of two exact
//! reasons that only [`Store::archive_conversation`] writes. A Core start
//! accepts a paused link only with the one that says archiving paused it.
use crate::conversation_resources::{now_ms, owned, unavailable, ResourceError};
use crate::timers::{pause_conversation_in, FOREVER_MS};
use crate::Store;
use orkestr_v2_contracts::{ConversationArchive, ConversationId, OwnerId};
use sqlx::{Sqlite, SqliteConnection, Transaction};
use std::collections::BTreeSet;

/// Both reasons start with this; the release before this one reads only that.
/// Nobody else may write a reason with it.
pub(crate) const ARCHIVED_PREFIX: &str = "Archived by the owner; ";
/// Archiving switched the chat's WhatsApp link off.
const ARCHIVED_LINK: &str = "Archived by the owner; WhatsApp and timers stopped";
/// The chat had no link that was on.
const ARCHIVED_NO_LINK: &str = "Archived by the owner; timers stopped";

/// Conflict codes of archiving a chat.
pub mod conflicts {
    pub const ARCHIVED_CONFLICT: &str = "conversation_archived";
    /// A reply of the chat is partly sent; why its other parts still wait.
    pub const REPLY_SENDING: &str = "archive_reply_sending";
    pub const REPLY_DISCONNECTED: &str = "archive_whatsapp_disconnected";
    pub const REPLY_HELD: &str = "archive_sending_held";
}
pub(crate) use conflicts::*;
/// Longer than an unconfirmed file keeps the parts behind it waiting.
const HELD_AFTER_MS: i64 = 300_000;

/// The one question "is this chat archived?" as SQL over two column names: by
/// the owner's button or by the older mark of a chat Orkestr created.
pub(crate) fn archived_sql(owner: &str, conversation: &str) -> String {
    format!(
        "(EXISTS(SELECT 1 FROM whatsapp_chat_provisions archived_p
             WHERE archived_p.owner_id={owner} AND archived_p.conversation_id={conversation}
               AND archived_p.archived=1)
         OR EXISTS(SELECT 1 FROM sidebar_hidden_entries archived_h
             WHERE archived_h.owner_id={owner} AND archived_h.entry_key='v2:'||{conversation}
               AND archived_h.reason IN ('{ARCHIVED_LINK}','{ARCHIVED_NO_LINK}')))"
    )
}

/// [`archived_sql`] for one chat.
pub(crate) async fn archived_in(
    tx: &mut SqliteConnection,
    owner: &str,
    conversation: &str,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(&format!("SELECT {}", archived_sql("?1", "?2")))
        .bind(owner)
        .bind(conversation)
        .fetch_one(tx)
        .await
}

/// The bindings of an account that archiving their chat switched off.
pub(crate) async fn archived_links_in(
    tx: &mut SqliteConnection,
    account: &str,
) -> sqlx::Result<BTreeSet<String>> {
    Ok(sqlx::query_scalar(
        "SELECT b.binding_id FROM whatsapp_ingress_bindings b
         JOIN sidebar_hidden_entries h ON h.owner_id=b.owner_id
          AND h.entry_key='v2:'||b.conversation_id
         WHERE b.account_id=? AND b.state='paused' AND h.reason=?",
    )
    .bind(account)
    .bind(ARCHIVED_LINK)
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
        let marked: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM sidebar_hidden_entries
             WHERE owner_id=? AND entry_key='v2:'||? AND reason IN (?,?))",
        )
        .bind(&owner_id)
        .bind(&id)
        .bind(ARCHIVED_LINK)
        .bind(ARCHIVED_NO_LINK)
        .fetch_one(&mut *tx)
        .await
        .map_err(unavailable)?;
        if marked {
            return state(&mut tx, owner, conversation).await;
        }
        if let Some(reason) = partly_sent(&mut tx, &owner_id, &id)
            .await
            .map_err(unavailable)?
        {
            return Err(ResourceError::Conflict(reason));
        }
        // A message already handed to the leaf may still go out and settles
        // as usual; nothing else leaves any more.
        let mut changed = [0; 2];
        for (count, sql) in changed.iter_mut().zip([
            "UPDATE whatsapp_ingress_bindings SET state='paused'
             WHERE owner_id=? AND conversation_id=? AND state='enabled'",
            REFUSE_WAITING,
        ]) {
            *count = sqlx::query(sql)
                .bind(&owner_id)
                .bind(&id)
                .execute(&mut *tx)
                .await
                .map_err(unavailable)?
                .rows_affected();
        }
        pause_conversation_in(&mut tx, owner, &id, Some(FOREVER_MS))
            .await
            .map_err(unavailable)?;
        sqlx::query(
            "INSERT INTO sidebar_hidden_entries(owner_id,entry_key,reason,hidden_at_ms)
             VALUES(?,'v2:'||?,?,?)
             ON CONFLICT(owner_id,entry_key) DO UPDATE SET reason=excluded.reason",
        )
        .bind(&owner_id)
        .bind(&id)
        .bind(if changed[0] > 0 {
            ARCHIVED_LINK
        } else {
            ARCHIVED_NO_LINK
        })
        .bind(now_ms())
        .execute(&mut *tx)
        .await
        .map_err(unavailable)?;
        let value = state(&mut tx, owner, conversation).await?;
        tx.commit().await.map_err(unavailable)?;
        Ok(value)
    }
}

/// The first state list is the one of the `whatsapp_send_pending` index.
const REFUSE_WAITING: &str = "UPDATE whatsapp_sends SET state='refused',retry_at_ms=NULL,
     updated_ms=max(updated_ms,unixepoch()*1000)
     WHERE state IN ('queued','in_flight','retry_wait','terminal_unknown')
       AND state IN ('queued','retry_wait') AND binding_id IN
       (SELECT binding_id FROM whatsapp_ingress_bindings
        WHERE owner_id=? AND conversation_id=?)";

/// The chat's replies with a waiting part, then all parts of only those. The
/// state list of `w` is the one of the `whatsapp_send_pending` index, so the
/// chat's sent history is never read.
const PARTLY_SENT: &str = "WITH reply AS MATERIALIZED (
       SELECT DISTINCT i.state='enabled' AS linked,w.account_id,m.plan_id,
              CASE WHEN m.plan_id IS NULL THEN w.automatic_reply_input_id END AS input_id
       FROM whatsapp_ingress_bindings i
       CROSS JOIN whatsapp_sends w ON w.binding_id=i.binding_id
       LEFT JOIN whatsapp_export_parts m ON m.send_id=w.send_id
       WHERE i.owner_id=?1 AND i.conversation_id=?2
         AND w.state IN ('queued','in_flight','retry_wait','terminal_unknown')
         AND w.state<>'terminal_unknown'),
     part AS (
       SELECT r.*,s.state,s.updated_ms FROM reply r
       CROSS JOIN whatsapp_export_parts m ON m.plan_id=r.plan_id
       CROSS JOIN whatsapp_sends s ON s.send_id=m.send_id
       UNION ALL
       SELECT r.*,s.state,s.updated_ms FROM reply r
       CROSS JOIN whatsapp_sends s ON s.automatic_reply_input_id=r.input_id),
     partly AS (
       SELECT linked,account_id,max(updated_ms) AS moved_ms FROM part
       GROUP BY linked,account_id,plan_id,input_id
       HAVING sum(state IN ('in_flight','accepted','delivered','read','terminal_unknown'))>0
          AND sum(state IN ('queued','in_flight','retry_wait','accepted','delivered','read',
                            'terminal_unknown'))>1)
     SELECT min(linked),
            max((SELECT session_active FROM whatsapp_transport_accounts t
                 WHERE t.account_id=partly.account_id)),
            unixepoch()*1000-max(moved_ms)
     FROM partly HAVING count(*)>0";

/// Why a partly sent reply of the chat cannot be cut off now. Refusing its
/// other parts would leave an export no reversal can seal, and that blocks the
/// next cut of the whole account. A reply without a sent part can be refused.
/// Every link of the chat counts: one that is off holds its waiting parts.
async fn partly_sent(
    tx: &mut SqliteConnection,
    owner: &str,
    conversation: &str,
) -> sqlx::Result<Option<&'static str>> {
    let row: Option<(bool, bool, i64)> = sqlx::query_as(PARTLY_SENT)
        .bind(owner)
        .bind(conversation)
        .fetch_optional(tx)
        .await?;
    Ok(row.map(|(linked, connected, still_ms)| {
        if !linked {
            REPLY_HELD
        } else if !connected {
            REPLY_DISCONNECTED
        } else if still_ms > HELD_AFTER_MS {
            REPLY_HELD
        } else {
            REPLY_SENDING
        }
    }))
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
