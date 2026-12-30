//! Puts edited and removed messages into a test store.
use super::{db, revise_in, Result, E};
use crate::{digest, Store};
use orkestr_v2_contracts::*;
use sqlx::Row;

impl Store {
    /// Changes `message` and names the session of `credential` as the source of
    /// the notice, as in the rows the page and the WhatsApp adapter once wrote.
    pub(crate) async fn seed_revision(
        &self,
        credential: &str,
        owner: &OwnerId,
        conversation: &ConversationId,
        message: &MessageId,
        request: &MessageRevisionRequest,
    ) -> Result<MessageRevisionReceipt> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let receipt = revise_in(&mut tx, owner, conversation, message, request).await?;
        if receipt.duplicate {
            return Ok(receipt);
        }
        let hash = digest(credential);
        let session = sqlx::query(
            "SELECT kind,service_credential_id FROM auth_sessions WHERE token_hash=? AND owner_id=?",
        )
        .bind(&hash)
        .bind(owner.to_string())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
        .ok_or(E::NotFound)?;
        sqlx::query("INSERT INTO message_request_sources(message_id,owner_id,session_kind,credential_hash,service_credential_id) VALUES(?,?,?,?,?)")
            .bind(receipt.notice_message_id.to_string())
            .bind(owner.to_string())
            .bind(session.get::<String, _>("kind"))
            .bind(hash)
            .bind(session.get::<Option<String>, _>("service_credential_id"))
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        self.commit_inbox(tx, conversation).await.map_err(db)?;
        Ok(receipt)
    }
}
