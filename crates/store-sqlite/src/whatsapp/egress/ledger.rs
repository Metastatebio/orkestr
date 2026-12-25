//! What Core already queued for a binding, the WhatsApp inputs it admitted,
//! and withdrawal of unsent outputs.
//!
//! Every Core output is registered under a deterministic identity and queued
//! with the effect ID `whatsapp-egress:<kind>:<identity>`. Reading the sends
//! back by that identity lets the egress observers rebuild, after any
//! restart, which outputs exist, when they were queued and what the sender
//! has proven about them. Withdrawal refuses an output nobody has started to
//! send: the sender's attempt and the withdrawal share the writer lock, so an
//! output is either withdrawn whole or sent whole.

use super::*;

/// Effect IDs one lookup or withdrawal may name.
pub const MAX_EFFECTS: usize = 256;
/// Send rows one ledger page returns.
pub const MAX_LEDGER_PAGE: u16 = 500;
const EFFECT_PREFIX: &str = "whatsapp-egress:";

/// One queued part of a Core output and its delivery evidence.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EgressRecord {
    pub send_id: String,
    pub sequence: i64,
    /// `whatsapp_sends.source_effect_id`.
    pub effect: String,
    /// Output kind and identity parsed from the effect, when it has the
    /// `whatsapp-egress:<kind>:<identity>` form.
    pub kind: Option<String>,
    pub identity: Option<String>,
    pub source_namespace: String,
    pub source_identity: String,
    pub part_index: i64,
    pub output_parts: Option<i64>,
    pub state: String,
    pub created_ms: i64,
    pub updated_ms: i64,
    /// Whether the sender recorded any attempt for this part.
    pub attempted: bool,
    /// Earliest provider acceptance (or later receipt) observed.
    pub accepted_ms: Option<i64>,
    /// Earliest delivered or read receipt observed.
    pub delivered_ms: Option<i64>,
}

/// Split `whatsapp-egress:<kind>:<identity>`.
pub fn parse_effect(effect: &str) -> Option<(&str, &str)> {
    let rest = effect.strip_prefix(EFFECT_PREFIX)?;
    let (kind, identity) = rest.split_once(':')?;
    (!kind.is_empty() && !identity.is_empty()).then_some((kind, identity))
}

const RECORD_SELECT: &str =
    "SELECT s.send_id, s.sequence, s.source_effect_id, s.part_index, s.state,
       s.created_ms, s.updated_ms, i.source_namespace, i.source_identity,
       json_extract(i.provenance_json,'$.whatsapp_output_parts') AS output_parts,
       EXISTS(SELECT 1 FROM whatsapp_send_attempts a WHERE a.send_id=s.send_id) AS attempted,
       (SELECT min(e.observed_ms) FROM whatsapp_send_evidence e
          JOIN whatsapp_send_attempts a ON a.attempt_id=e.attempt_id
         WHERE a.send_id=s.send_id AND e.outcome IN ('accepted','delivered','read')) AS accepted_ms,
       (SELECT min(e.observed_ms) FROM whatsapp_send_evidence e
          JOIN whatsapp_send_attempts a ON a.attempt_id=e.attempt_id
         WHERE a.send_id=s.send_id AND e.outcome IN ('delivered','read')) AS delivered_ms
  FROM whatsapp_sends s JOIN automatic_reply_inputs i ON i.id=s.automatic_reply_input_id
 WHERE s.binding_id=? AND s.owner_id=? AND s.conversation_id=?";

fn record(row: &SqliteRow) -> EgressRecord {
    let effect: String = row.get("source_effect_id");
    let parsed =
        parse_effect(&effect).map(|(kind, identity)| (kind.to_owned(), identity.to_owned()));
    EgressRecord {
        send_id: row.get("send_id"),
        sequence: row.get("sequence"),
        kind: parsed.as_ref().map(|(kind, _)| kind.clone()),
        identity: parsed.map(|(_, identity)| identity),
        effect,
        source_namespace: row.get("source_namespace"),
        source_identity: row.get("source_identity"),
        part_index: row.get("part_index"),
        output_parts: row.get("output_parts"),
        state: row.get("state"),
        created_ms: row.get("created_ms"),
        updated_ms: row.get("updated_ms"),
        attempted: row.get("attempted"),
        accepted_ms: row.get("accepted_ms"),
        delivered_ms: row.get("delivered_ms"),
    }
}

/// A person's WhatsApp message Core admitted for a binding.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IngressInput {
    /// Core message ID and the accepted event: the source tuple of its runs.
    pub message_id: String,
    pub event_id: String,
    /// Conversation sequence of the message.
    pub sequence: i64,
    pub provider_message_id: String,
    /// `owner` or `member`.
    pub author_role: String,
    pub author_label: String,
    pub participant_id: String,
    pub observed_at_ms: i64,
    pub expects_media: bool,
}

fn valid_effects(effects: &[String]) -> Result<()> {
    if effects.len() > MAX_EFFECTS || effects.iter().any(|effect| !valid_id(effect)) {
        return Err(RuntimeStoreError::InvalidInput);
    }
    Ok(())
}

impl Store {
    /// The binding's queued parts after `after_sequence`, in send order. The
    /// producer must hold the conversation's enabled route.
    pub async fn whatsapp_egress_ledger(
        &self,
        credential: &str,
        producer: &AutomaticReplyProducer,
        route: &SendScope,
        after_sequence: i64,
        limit: u16,
    ) -> Result<Vec<EgressRecord>> {
        if after_sequence < 0 || !(1..=MAX_LEDGER_PAGE).contains(&limit) {
            return Err(RuntimeStoreError::InvalidInput);
        }
        let mut tx = self.pool.begin().await.map_err(db)?;
        self.whatsapp_route_producer_in(&mut tx, credential, producer)
            .await?;
        let (owner, conversation) = producer.owner_conversation();
        let rows = sqlx::query(&format!(
            "{RECORD_SELECT} AND s.sequence>? ORDER BY s.sequence LIMIT ?"
        ))
        .bind(route.binding_id.as_str())
        .bind(&owner)
        .bind(&conversation)
        .bind(after_sequence)
        .bind(i64::from(limit))
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        tx.rollback().await.map_err(db)?;
        Ok(rows.iter().map(record).collect())
    }

    /// The binding's queued parts of the named effects, in send order.
    pub async fn whatsapp_egress_outputs(
        &self,
        credential: &str,
        producer: &AutomaticReplyProducer,
        route: &SendScope,
        effects: &[String],
    ) -> Result<Vec<EgressRecord>> {
        valid_effects(effects)?;
        if effects.is_empty() {
            return Ok(Vec::new());
        }
        let mut tx = self.pool.begin().await.map_err(db)?;
        self.whatsapp_route_producer_in(&mut tx, credential, producer)
            .await?;
        let (owner, conversation) = producer.owner_conversation();
        let placeholders = vec!["?"; effects.len()].join(",");
        let sql = format!(
            "{RECORD_SELECT} AND s.source_effect_id IN ({placeholders}) ORDER BY s.sequence"
        );
        let mut query = sqlx::query(&sql)
            .bind(route.binding_id.as_str())
            .bind(&owner)
            .bind(&conversation);
        for effect in effects {
            query = query.bind(effect.as_str());
        }
        let rows = query.fetch_all(&mut *tx).await.map_err(db)?;
        tx.rollback().await.map_err(db)?;
        Ok(rows.iter().map(record).collect())
    }

    /// Withdraw the named outputs that nobody started to send: every part of
    /// the effect is still `queued` with no attempt row. Those parts become
    /// `refused` in one writer transaction; an effect with any part attempted
    /// or settled is left whole. Returns the withdrawn effects.
    pub async fn withdraw_whatsapp_outputs(
        &self,
        credential: &str,
        producer: &AutomaticReplyProducer,
        route: &SendScope,
        effects: &[String],
    ) -> Result<Vec<String>> {
        valid_effects(effects)?;
        if effects.is_empty() {
            return Ok(Vec::new());
        }
        let mut tx = self.begin_writer().await?;
        self.whatsapp_route_producer_in(&mut tx, credential, producer)
            .await?;
        let (owner, conversation) = producer.owner_conversation();
        let mut withdrawn = Vec::new();
        for effect in effects {
            if withdrawn.contains(effect) {
                continue;
            }
            let blocking: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM whatsapp_sends s
                  WHERE s.binding_id=? AND s.owner_id=? AND s.conversation_id=? AND s.source_effect_id=?
                    AND (s.state!='queued'
                         OR EXISTS(SELECT 1 FROM whatsapp_send_attempts a WHERE a.send_id=s.send_id))",
            )
            .bind(route.binding_id.as_str())
            .bind(&owner)
            .bind(&conversation)
            .bind(effect.as_str())
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
            if blocking != 0 {
                continue;
            }
            let changed = sqlx::query(
                "UPDATE whatsapp_sends SET state='refused',updated_ms=max(updated_ms,unixepoch()*1000)
                  WHERE binding_id=? AND owner_id=? AND conversation_id=? AND source_effect_id=?
                    AND state='queued'",
            )
            .bind(route.binding_id.as_str())
            .bind(&owner)
            .bind(&conversation)
            .bind(effect.as_str())
            .execute(&mut *tx)
            .await
            .map_err(db)?
            .rows_affected();
            if changed > 0 {
                withdrawn.push(effect.clone());
            }
        }
        tx.commit().await.map_err(db)?;
        Ok(withdrawn)
    }
}

impl Store {
    /// WhatsApp messages Core admitted for `binding_id` in the owner's
    /// conversation, after conversation sequence `after_sequence`, in order.
    pub async fn whatsapp_ingress_inputs(
        &self,
        credential: &str,
        (owner, conversation): (&str, &str),
        binding_id: &str,
        after_sequence: i64,
        limit: u16,
    ) -> Result<Vec<IngressInput>> {
        if after_sequence < 0 || !(1..=MAX_LEDGER_PAGE).contains(&limit) || !valid_id(binding_id) {
            return Err(RuntimeStoreError::InvalidInput);
        }
        let mut tx = self.pool.begin().await.map_err(db)?;
        let authorized: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM auth_sessions a JOIN conversations c ON c.owner_id=a.owner_id
               WHERE a.token_hash=? AND a.expires_at>unixepoch() AND a.owner_id=? AND c.id=?)",
        )
        .bind(crate::digest(credential))
        .bind(owner)
        .bind(conversation)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        if !authorized {
            return Err(RuntimeStoreError::Unauthorized);
        }
        let rows = sqlx::query(
            "SELECT e.message_id, e.accepted_event_id, m.sequence, e.provider_message_id, e.author_role,
                    e.author_label, e.participant_id, e.observed_at_ms, e.expects_media
               FROM whatsapp_ingress_events e
               JOIN whatsapp_ingress_bindings b ON b.binding_id=e.binding_id
               JOIN messages m ON m.id=e.message_id
              WHERE e.binding_id=? AND e.kind='message' AND e.state='admitted'
                AND b.owner_id=? AND b.conversation_id=? AND m.owner_id=? AND m.conversation_id=?
                AND e.accepted_event_id IS NOT NULL AND m.sequence>?
                AND NOT EXISTS (SELECT 1 FROM owner_input_retirements r
                    WHERE r.message_id=e.message_id AND r.reason='whatsapp_command')
              ORDER BY m.sequence LIMIT ?",
        )
        .bind(binding_id)
        .bind(owner)
        .bind(conversation)
        .bind(owner)
        .bind(conversation)
        .bind(after_sequence)
        .bind(i64::from(limit))
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        tx.rollback().await.map_err(db)?;
        rows.iter()
            .map(|row| {
                Ok(IngressInput {
                    message_id: row.get("message_id"),
                    event_id: row.get("accepted_event_id"),
                    sequence: row.get("sequence"),
                    provider_message_id: row.get("provider_message_id"),
                    author_role: row.get("author_role"),
                    author_label: row.get("author_label"),
                    participant_id: row.get("participant_id"),
                    observed_at_ms: row
                        .get::<String, _>("observed_at_ms")
                        .parse()
                        .map_err(|_| RuntimeStoreError::Unavailable)?,
                    expects_media: row.get("expects_media"),
                })
            })
            .collect()
    }
}

#[cfg(test)]
#[path = "ledger_tests.rs"]
mod tests;
