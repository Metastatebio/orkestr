//! Refused ingress messages, as the refusal answerer reads them.
use super::*;
use orkestr_v2_contracts::whatsapp_transport::ingress::RefusalReason;
use sqlx::Row;

/// One message Core ingress refused, with what its answer depends on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IngressRefusal {
    pub sequence: u64,
    pub provider_message_id: String,
    pub reason: RefusalReason,
    /// The provider reported media for the message.
    pub expects_media: bool,
    /// The binding accepts attachments.
    pub attachments_enabled: bool,
}

impl Store {
    /// The refused messages of `binding_id` after `after` (a binding
    /// sequence), in order.
    pub async fn whatsapp_ingress_refusals(
        &self,
        owner: &OwnerId,
        binding_id: &str,
        after: u64,
        limit: u32,
    ) -> Result<Vec<IngressRefusal>> {
        let rows = sqlx::query(
            "SELECT e.sequence,e.provider_message_id,e.reason,e.expects_media,b.attachments_enabled
             FROM whatsapp_ingress_events e
             JOIN whatsapp_ingress_bindings b ON b.binding_id=e.binding_id
             WHERE e.binding_id=? AND b.owner_id=? AND e.kind='message' AND e.state='refused'
               AND e.sequence>? ORDER BY e.sequence LIMIT ?",
        )
        .bind(binding_id)
        .bind(owner.to_string())
        .bind(encode(after)?)
        .bind(i64::from(limit.min(256)))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.into_iter()
            .map(|row| {
                let reason: String = row.get("reason");
                Ok(IngressRefusal {
                    sequence: counter(row.get("sequence"))?,
                    provider_message_id: row.get("provider_message_id"),
                    reason: serde_json::from_value(serde_json::Value::String(reason))
                        .map_err(|_| StoreError::Unavailable)?,
                    expects_media: row.get("expects_media"),
                    attachments_enabled: row.get("attachments_enabled"),
                })
            })
            .collect()
    }

    /// The alias state of `sender_id` in the enabled binding `binding_id`:
    /// `Some(true)` active, `Some(false)` revoked, `None` unknown.
    pub async fn whatsapp_ingress_sender(
        &self,
        binding_id: &str,
        sender_id: &str,
    ) -> Result<Option<bool>> {
        sqlx::query_scalar(
            "SELECT a.active FROM whatsapp_ingress_aliases a
             JOIN whatsapp_ingress_bindings b ON b.binding_id=a.binding_id
             WHERE a.binding_id=? AND a.sender_id=? AND b.state='enabled'",
        )
        .bind(binding_id)
        .bind(sender_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)
    }
}
