//! Payload reads/removal never grant runtime or effect authority.
use super::*;
use orkestr_v2_contracts::{ConversationId, PayloadId, ProviderPayload, RunId};
impl Store {
    /// The HTTP boundary supplies its authenticated owner; never trust a body owner.
    pub async fn provider_payload(
        &self,
        owner: &OwnerId,
        conversation: &ConversationId,
        id: &PayloadId,
    ) -> Result<ProviderPayload> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        crate::runtime::scope(&mut tx, owner, conversation).await?;
        if let Some(context) = &self.authority {
            if context.owner != *owner {
                return Err(RuntimeStoreError::Unauthorized);
            }
            context.authenticate(&mut tx).await?;
        }
        let row = sqlx::query("SELECT p.run_id,p.text FROM production_payloads p JOIN production_observations o ON o.event_id=p.event_id AND o.kind='progress' WHERE p.id=? AND p.owner_id=? AND p.conversation_id=?")
            .bind(id.to_string()).bind(owner.to_string()).bind(conversation.to_string())
            .fetch_optional(&mut *tx).await.map_err(db)?.ok_or(RuntimeStoreError::NotFound)?;
        Ok(ProviderPayload {
            payload_id: id.clone(),
            conversation_id: conversation.clone(),
            run_id: RunId(row.get::<String, _>("run_id").parse().map_err(db)?),
            text: row.get("text"),
        })
    }
    /// Several payloads of one conversation in one transaction, under the same
    /// scope and authority checks as `provider_payload`. Unknown IDs are left
    /// out; the result keeps the requested order.
    pub async fn provider_payloads(
        &self,
        owner: &OwnerId,
        conversation: &ConversationId,
        ids: &[PayloadId],
    ) -> Result<Vec<ProviderPayload>> {
        if ids.is_empty() || ids.len() > orkestr_v2_contracts::PROVIDER_PAYLOAD_BATCH {
            return Err(RuntimeStoreError::InvalidInput);
        }
        let mut tx = self.pool.begin().await.map_err(db)?;
        crate::runtime::scope(&mut tx, owner, conversation).await?;
        if let Some(context) = &self.authority {
            if context.owner != *owner {
                return Err(RuntimeStoreError::Unauthorized);
            }
            context.authenticate(&mut tx).await?;
        }
        let mut found = Vec::with_capacity(ids.len());
        for id in ids {
            let row = sqlx::query("SELECT p.run_id,p.text FROM production_payloads p JOIN production_observations o ON o.event_id=p.event_id AND o.kind='progress' WHERE p.id=? AND p.owner_id=? AND p.conversation_id=?")
                .bind(id.to_string()).bind(owner.to_string()).bind(conversation.to_string())
                .fetch_optional(&mut *tx).await.map_err(db)?;
            if let Some(row) = row {
                found.push(ProviderPayload {
                    payload_id: id.clone(),
                    conversation_id: conversation.clone(),
                    run_id: RunId(row.get::<String, _>("run_id").parse().map_err(db)?),
                    text: row.get("text"),
                });
            }
        }
        Ok(found)
    }
    /// Idempotent logical removal. Canonical receipts/digests remain for replay.
    /// This is not a forensic-erasure promise for filesystem/WAL/backups.
    pub async fn remove_provider_payload(
        &self,
        owner: &OwnerId,
        conversation: &ConversationId,
        id: &PayloadId,
    ) -> Result<()> {
        let mut tx = self.begin_writer().await?;
        crate::runtime::scope(&mut tx, owner, conversation).await?;
        if let Some(context) = &self.authority {
            if context.owner != *owner {
                return Err(RuntimeStoreError::Unauthorized);
            }
            context.authenticate(&mut tx).await?;
        }
        use crate::mcp_oauth::journal::{self, ChangeKind};
        if journal::installed(&mut tx).await.map_err(db)? {
            let owner_id = owner.to_string();
            if let Some(thread) =
                journal::native_source(&mut tx, &owner_id, &conversation.to_string())
                    .await
                    .map_err(db)?
            {
                if let Some(message) =
                    super::accepted_results::accepted_visible_message_for_payload(
                        &mut tx,
                        owner,
                        conversation,
                        id,
                    )
                    .await
                    .map_err(db)?
                {
                    journal::record(
                        &mut tx,
                        &owner_id,
                        &thread,
                        &message,
                        ChangeKind::Deleted,
                        None,
                    )
                    .await
                    .map_err(db)?;
                }
            }
        }
        let changed = sqlx::query("UPDATE production_payloads SET text=NULL WHERE id=? AND owner_id=? AND conversation_id=? AND EXISTS(SELECT 1 FROM production_observations o WHERE o.event_id=production_payloads.event_id AND o.kind='progress')")
            .bind(id.to_string()).bind(owner.to_string()).bind(conversation.to_string()).execute(&mut *tx).await.map_err(db)?.rows_affected();
        if changed != 1 {
            return Err(RuntimeStoreError::NotFound);
        }
        tx.commit().await.map_err(db)?;
        Ok(())
    }
}
