//! Which owner API messages are host tool results, from Core's own records.
//!
//! A host result starts a turn whose answer belongs in the chat, while the
//! result itself never does. Core admits one only through the host tool
//! broker, and its store proves that: the broker's own service credential
//! (the owner names it at issue; a service cannot change it), the operation
//! Core itself recorded for this conversation, the agent author and the
//! fence to a run of this conversation.
use super::*;

/// The kind of the answers to host results ([`parse_effect`]).
pub const HOST_RESULT_ANSWER: &str = "host_result_answer";

/// One host result the chat may still get an answer to.
#[derive(Clone, Debug, Eq, PartialEq, sqlx::FromRow)]
pub struct HostResult {
    pub message_id: String,
    pub admitted_ms: i64,
}

impl Store {
    /// The host results of `conversation` admitted at or after `from_ms`
    /// whose answers may be sent to `binding_id`. Empty unless that binding
    /// is the conversation's only enabled chat. Discovery and the send gate
    /// both decide by this one read.
    pub async fn whatsapp_host_results(
        &self,
        owner: &str,
        conversation: &str,
        binding_id: &str,
        from_ms: i64,
    ) -> Result<Vec<HostResult>> {
        sqlx::query_as(
            "SELECT m.id AS message_id,
                    CAST(round(unixepoch(e.occurred_at,'subsec')*1000) AS INTEGER) AS admitted_ms
             FROM messages m
             JOIN events e ON e.message_id=m.id AND e.kind='message_accepted'
             JOIN message_authors a ON a.message_id=m.id AND a.author='v1_agent'
             JOIN message_request_sources s ON s.message_id=m.id AND s.owner_id=m.owner_id
              AND s.session_kind='service_browser'
             JOIN service_credentials k ON k.id=s.service_credential_id AND k.owner_id=m.owner_id
              AND k.label GLOB 'orkestr-service/root-source/*'
             JOIN managed_operations o ON o.id=substr(m.request_key,23,36)
              AND o.owner_id=m.owner_id AND o.conversation_id=m.conversation_id
              AND o.operation='root_request_submit'
             JOIN source_admission_fences f ON f.message_id=m.id
             JOIN production_runs r ON r.id=f.source_run_id AND r.owner_id=m.owner_id
              AND r.conversation_id=m.conversation_id
             WHERE m.owner_id=?1 AND m.conversation_id=?2
               AND m.request_key>='automatic-host-result-' AND m.request_key<'automatic-host-result.'
               AND unixepoch(e.occurred_at,'subsec')*1000>=?4
               AND EXISTS(SELECT 1 FROM whatsapp_egress_bindings b
                          WHERE b.binding_id=?3 AND b.owner_id=?1
                            AND b.conversation_id=?2 AND b.enabled=1)
               AND NOT EXISTS(SELECT 1 FROM whatsapp_egress_bindings b
                          WHERE b.binding_id!=?3 AND b.owner_id=?1
                            AND b.conversation_id=?2 AND b.enabled=1)",
        )
        .bind(owner)
        .bind(conversation)
        .bind(binding_id)
        .bind(from_ms)
        .fetch_all(&self.pool)
        .await
        .map_err(db)
    }

    /// Whether a part of this send's export already left Core: the rest of
    /// a message on its way is not cut off.
    pub async fn whatsapp_export_started(&self, send_id: &str) -> Result<bool> {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM whatsapp_export_parts p
               JOIN whatsapp_export_parts q ON q.plan_id=p.plan_id
               JOIN whatsapp_sends s ON s.send_id=q.send_id
             WHERE p.send_id=? AND s.state NOT IN ('queued','retry_wait','refused'))",
        )
        .bind(send_id)
        .fetch_one(&self.pool)
        .await
        .map_err(db)
    }
}
