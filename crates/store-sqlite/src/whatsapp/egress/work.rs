//! The one cheap read that tells the egress producer which bindings have
//! work, so it drives only those.
use super::*;

/// One egress binding's work fingerprint.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EgressWork {
    pub binding_id: String,
    /// Changes whenever a source the producer reads may have changed: the
    /// conversation's event sequence (messages, run observations,
    /// acceptances), pending posts and timer digests, ledger events, the
    /// ingress sequences (captured commands), the egress policy revision and
    /// the route state (sender owner, binding generation and state).
    pub fingerprint: String,
    /// Work whose outputs depend on the clock is live: a running Deep run, a
    /// proposal awaiting acceptance, an unresolved execution window or a
    /// queued or claimed input (acknowledgements, heartbeats, deadlines).
    pub live: bool,
    /// Inputs queued in the conversation (the debug footer's `q:`).
    pub queued: i64,
}

impl Store {
    /// Every egress binding of `account` with its work fingerprint, in one
    /// autocommit statement over indexed aggregates. It opens no transaction.
    pub async fn whatsapp_egress_work(&self, account: &str) -> Result<Vec<EgressWork>> {
        let rows = sqlx::query(
            "SELECT b.binding_id,
               coalesce(a.owner_kind,'')||'|'||b.enabled||'|'||b.generation||'|'||i.state||'|'||
               i.grant_generation||'|'||i.allocated_sequence||'|'||i.settled_through||'|'||
               coalesce((SELECT p.revision FROM whatsapp_egress_policies p
                         WHERE p.binding_id=b.binding_id),0)||'|'||
               coalesce((SELECT max(e.sequence) FROM events e
                         WHERE e.conversation_id=b.conversation_id),0)||'|'||
               (SELECT count(*)||':'||coalesce(max(c.created_ms),0) FROM conversation_posts c
                WHERE c.owner_id=b.owner_id AND c.conversation_id=b.conversation_id
                  AND c.delivered_ms IS NULL)||'|'||
               (SELECT count(*) FROM timer_digests d
                WHERE d.owner_id=b.owner_id AND d.conversation_id=b.conversation_id
                  AND d.delivered_ms IS NULL)||'|'||
               coalesce((SELECT max(l.sequence) FROM ledger_events l
                         WHERE l.owner_id=b.owner_id AND l.conversation_id=b.conversation_id),0)
               AS fingerprint,
               EXISTS(SELECT 1 FROM production_runs r
                      WHERE r.owner_id=b.owner_id AND r.conversation_id=b.conversation_id
                        AND r.role='deep' AND r.state IN ('starting','running'))
               OR EXISTS(SELECT 1 FROM production_runs r
                      WHERE r.owner_id=b.owner_id AND r.conversation_id=b.conversation_id
                        AND r.state='awaiting_acceptance')
               OR EXISTS(SELECT 1 FROM execution_windows w
                      WHERE w.owner_id=b.owner_id AND w.conversation_id=b.conversation_id
                        AND w.state!='closed')
               OR EXISTS(SELECT 1 FROM reasoning_inbox q
                      WHERE q.conversation_id=b.conversation_id AND q.state IN ('queued','claimed'))
               AS live,
               (SELECT count(*) FROM reasoning_inbox q
                WHERE q.conversation_id=b.conversation_id AND q.state='queued') AS queued
             FROM whatsapp_egress_bindings b
             JOIN whatsapp_ingress_bindings i ON i.binding_id=b.binding_id
             LEFT JOIN whatsapp_sender_accounts a ON a.account_id=b.account_id
             WHERE b.account_id=?
             ORDER BY b.binding_id",
        )
        .bind(account)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(rows
            .iter()
            .map(|row| EgressWork {
                binding_id: row.get("binding_id"),
                fingerprint: row.get("fingerprint"),
                live: row.get::<i64, _>("live") != 0,
                queued: row.get("queued"),
            })
            .collect())
    }
}
