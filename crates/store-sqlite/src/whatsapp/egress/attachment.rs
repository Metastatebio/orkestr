use super::*;

/// A leaf request for the exact attachment frozen on its current attempt.
pub struct AttachmentClaim<'a> {
    pub scope: &'a SendScope,
    pub attempt_id: &'a str,
    pub descriptor: &'a serde_json::Value,
}

impl Store {
    /// Authorize a media response under the same writer fence as dispatch.
    /// The callback may only release verified bytes on the authenticated peer.
    pub async fn with_whatsapp_attachment<E>(
        &self,
        credential: &str,
        producer: &AutomaticReplyProducer,
        peer: &SenderPeer,
        claim: &AttachmentClaim<'_>,
        release: impl FnOnce(&FileCustody) -> std::result::Result<(), E>,
    ) -> Result<std::result::Result<(), E>> {
        let mut tx = self.begin_writer().await?;
        let row = sqlx::query(
            "SELECT s.*, f.source_reference_id,f.object_key,f.content_ref,f.byte_length,f.sha256
             FROM whatsapp_send_attempts a
             JOIN whatsapp_sends s USING(send_id)
             JOIN whatsapp_send_files f USING(send_id)
             JOIN attachment_objects o ON o.reference_id=f.source_reference_id
             WHERE a.attempt_id=? AND a.account_id=? AND a.sender_epoch=? AND a.state='in_flight'
               AND s.state='in_flight' AND o.removed=0",
        )
        .bind(claim.attempt_id)
        .bind(&peer.account_id)
        .bind(peer.epoch)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
        .ok_or(RuntimeStoreError::Fenced)?;
        sender::dispatch_authority(
            self,
            &mut tx,
            credential,
            producer,
            peer,
            row.get("send_id"),
        )
        .await?;
        let action: serde_json::Value = serde_json::from_str(row.get("action_json"))
            .map_err(|_| RuntimeStoreError::Unavailable)?;
        if scope(&row) != *claim.scope || action.get("attachment") != Some(claim.descriptor) {
            return Err(RuntimeStoreError::Fenced);
        }
        let custody = FileCustody {
            source_reference_id: row.get("source_reference_id"),
            object_key: row.get("object_key"),
            content_ref: row.get("content_ref"),
            byte_length: row.get("byte_length"),
            sha256: row.get("sha256"),
        };
        let outcome = release(&custody);
        tx.commit().await.map_err(db)?;
        Ok(outcome)
    }
}
