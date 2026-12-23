//! Which owner API messages are host tool results, from Core's own records.
//!
//! A host result starts a turn whose answer belongs in the chat, while the
//! result itself never does. The Legacy adapter tells them apart by a record
//! only Root can read. Core has the same facts in its store: the broker's
//! service credential, the agent author, the reserved request key and the
//! fence to the run of this conversation that asked for the operation.
use super::*;

/// Admission facts of one host result.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HostResult {
    pub admitted_ms: i64,
    /// The asking binding is the only enabled chat of the conversation.
    pub only_chat: bool,
}

impl Store {
    /// `message_id` as a host result of `conversation`, or `None` for any
    /// other message.
    pub async fn whatsapp_host_result(
        &self,
        owner: &str,
        conversation: &str,
        binding_id: &str,
        message_id: &str,
    ) -> Result<Option<HostResult>> {
        let row = sqlx::query(
            "SELECT CAST(round(unixepoch(e.occurred_at,'subsec')*1000) AS INTEGER) AS admitted_ms,
                    EXISTS(SELECT 1 FROM whatsapp_egress_bindings b
                           WHERE b.binding_id=?3 AND b.owner_id=m.owner_id
                             AND b.conversation_id=m.conversation_id AND b.enabled=1)
                    AND NOT EXISTS(SELECT 1 FROM whatsapp_egress_bindings b
                           WHERE b.binding_id!=?3 AND b.owner_id=m.owner_id
                             AND b.conversation_id=m.conversation_id AND b.enabled=1) AS only_chat
             FROM messages m
             JOIN events e ON e.message_id=m.id AND e.kind='message_accepted'
             JOIN message_authors a ON a.message_id=m.id AND a.author='v1_agent'
             JOIN message_request_sources s ON s.message_id=m.id AND s.owner_id=m.owner_id
              AND s.session_kind='service_browser' AND s.service_credential_id IS NOT NULL
             JOIN source_admission_fences f ON f.message_id=m.id
             JOIN production_runs r ON r.id=f.source_run_id AND r.owner_id=m.owner_id
              AND r.conversation_id=m.conversation_id
             WHERE m.id=?4 AND m.owner_id=?1 AND m.conversation_id=?2
               AND m.request_key GLOB 'automatic-host-result-????????-????-????-????-????????????*'",
        )
        .bind(owner)
        .bind(conversation)
        .bind(binding_id)
        .bind(message_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        Ok(row.map(|row| HostResult {
            admitted_ms: row.get("admitted_ms"),
            only_chat: row.get("only_chat"),
        }))
    }
}
