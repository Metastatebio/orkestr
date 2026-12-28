//! The one cheap read that tells the egress producer which bindings have
//! work, so it drives only those.
use super::*;

/// One egress binding's work fingerprint.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EgressWork {
    pub binding_id: String,
    /// Changes whenever a source the producer reads may have changed: the
    /// conversation's event sequence (messages, run observations,
    /// acceptances), pending posts, ledger events, the
    /// ingress sequences (captured commands), the egress policy revision and
    /// the route state (sender owner, binding generation and state).
    pub fingerprint: String,
    /// Work whose outputs depend on the clock is live: a running Deep run, a
    /// proposal awaiting acceptance, an unresolved execution window or a
    /// queued or claimed input (acknowledgements, heartbeats, deadlines).
    pub live: bool,
    /// Inputs queued in the conversation (the debug footer's `q:`).
    pub queued: i64,
    pub runs: RunLeases,
}

/// Whether a conversation is being worked on, from its run leases: the one
/// place that says so, whoever started the run (a WhatsApp message, a timer,
/// an update continuation, a parallel turn).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RunLeases {
    /// A starting or running Deep run holds a valid lease.
    pub alive: bool,
    /// When a lease of a recent Deep run last ends or ended.
    pub last_deadline_ms: Option<i64>,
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
                WHERE q.conversation_id=b.conversation_id AND q.state='queued') AS queued,
               EXISTS(SELECT 1 FROM production_runs r
                      WHERE r.owner_id=b.owner_id AND r.conversation_id=b.conversation_id
                        AND r.role='deep' AND r.state IN ('starting','running')
                        AND r.lease_deadline_ms>unixepoch('now','subsec')*1000) AS alive,
               (SELECT max(recent.deadline) FROM (
                  SELECT * FROM (SELECT r.lease_deadline_ms AS deadline FROM production_runs r
                  WHERE r.owner_id=b.owner_id AND r.conversation_id=b.conversation_id
                    AND r.role='deep' ORDER BY r.scope_sequence DESC LIMIT 4)
                  UNION ALL
                  -- The last turn can be of an older input: a timer the owner passed.
                  SELECT r.lease_deadline_ms FROM session_bindings s CROSS JOIN production_runs r
                    ON r.rowid=(SELECT n.rowid FROM production_runs n WHERE n.session_id=s.id
                                ORDER BY n.binding_generation DESC,n.rowid DESC LIMIT 1)
                  WHERE s.owner_id=b.owner_id AND s.conversation_id=b.conversation_id
                    AND s.role='deep' AND s.deep_slot=0 AND s.state!='retired') recent) AS last_deadline_ms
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
                runs: RunLeases {
                    alive: row.get("alive"),
                    last_deadline_ms: row.get("last_deadline_ms"),
                },
            })
            .collect())
    }

    /// The latest messages people wrote in the conversation, oldest first,
    /// as stored (Legacy intakes carry bracketed context lines in front).
    /// Timers, tool results and operator notes are left out.
    pub async fn whatsapp_recent_chat_texts(
        &self,
        owner: &str,
        conversation: &str,
        limit: u16,
    ) -> Result<Vec<String>> {
        let mut texts: Vec<String> = sqlx::query_scalar(
            "SELECT m.text FROM messages m JOIN message_authors a ON a.message_id=m.id
             WHERE m.owner_id=? AND m.conversation_id=? AND a.author IN ('owner','member')
               AND (m.request_key GLOB '????????-????-????-????-????????????'
                    OR m.request_key GLOB 'whatsapp-ingress:*')
             ORDER BY m.sequence DESC LIMIT ?",
        )
        .bind(owner)
        .bind(conversation)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        texts.reverse();
        Ok(texts)
    }
}
