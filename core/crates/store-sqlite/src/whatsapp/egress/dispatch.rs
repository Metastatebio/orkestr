use super::*;

/// The next send of one binding that may be dispatched now. The read carries
/// no authority: the sender still reserves every attempt through
/// `begin_whatsapp_attempt`, which repeats every fence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DispatchCandidate {
    pub send_id: String,
    pub scope: SendScope,
    pub owner_id: String,
    pub conversation_id: String,
}

impl Store {
    /// At most one candidate per binding of a Core-owned account: its lowest
    /// queued or due send, when no earlier send of the binding is queued,
    /// in flight, waiting to retry or an unreleased ambiguous send.
    ///
    /// `held` names bindings the caller holds back (for example without an
    /// enrolled policy). Their sends stay queued and never change, so they
    /// would fill the page for ever; excluding them lets the page reach the
    /// bindings behind them.
    pub async fn whatsapp_dispatch_candidates(
        &self,
        account_id: &str,
        limit: u16,
        held: &[String],
    ) -> Result<Vec<DispatchCandidate>> {
        if !valid_id(account_id)
            || !(1..=MAX_LEDGER_PAGE).contains(&limit)
            || held.iter().any(|binding| !valid_id(binding))
        {
            return Err(RuntimeStoreError::InvalidInput);
        }
        let held = serde_json::to_string(held).map_err(|_| RuntimeStoreError::InvalidInput)?;
        let rows = sqlx::query(
            "SELECT s.send_id,s.binding_id,s.account_id,s.chat_id,s.chat_kind,s.owner_id,s.conversation_id
             FROM whatsapp_sends s JOIN whatsapp_sender_accounts a USING(account_id)
             WHERE s.account_id=? AND a.owner_kind='core'
               AND s.binding_id NOT IN (SELECT value FROM json_each(?))
               AND (s.state='queued' OR (s.state='retry_wait' AND s.retry_at_ms<=unixepoch()*1000))
               AND NOT EXISTS(SELECT 1 FROM whatsapp_sends p
                   WHERE p.binding_id=s.binding_id AND p.sequence<s.sequence
                     AND (p.state IN ('queued','in_flight','retry_wait')
                          OR (p.state='terminal_unknown' AND NOT EXISTS(
                              SELECT 1 FROM whatsapp_send_evidence
                              WHERE evidence_id='unknown-released:' || p.send_id))))
             ORDER BY s.updated_ms,s.binding_id,s.sequence LIMIT ?",
        )
        .bind(account_id)
        .bind(held)
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(rows
            .iter()
            .map(|row| DispatchCandidate {
                send_id: row.get("send_id"),
                scope: scope(row),
                owner_id: row.get("owner_id"),
                conversation_id: row.get("conversation_id"),
            })
            .collect())
    }
}
