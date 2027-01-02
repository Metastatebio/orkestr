//! Every active chat takes part: not archived, not hidden and not restricted,
//! and a WhatsApp chat once its owner is connected to it, before any message.
//! Core takes it in by itself; only the owner's opt-out keeps one out.
use super::policy::{Joining, Policy};
use super::*;
use crate::ledger::{system_limits::write_limits, task_center::visible};

/// At most so many chats in one pass; the next pass takes the rest.
const PASS: usize = 25;

/// A chat this young keeps its first messages: they came with the chat, not
/// before the list knew it.
const NEW_MS: i64 = 60 * 60 * 1000;

/// `updated_ms` of limits nobody chose; a choice carries its time.
const NOT_CHOSEN: i64 = 0;

/// The conversations of `?1` (or only `?2`) that take no part, and whether that is his choice.
const OUTSIDE: &str = "SELECT v.conversation_id,v.name,coalesce(p.opted_out,0) AS opted_out
 FROM visible v
 LEFT JOIN ledger_enrollments n ON n.owner_id=?1 AND n.conversation_id=v.conversation_id
 LEFT JOIN ledger_enrollment_policy p ON p.owner_id=?1 AND p.conversation_id=v.conversation_id
 WHERE (n.conversation_id IS NULL OR p.opted_out=1)
   AND NOT EXISTS(SELECT 1 FROM restricted_threads r WHERE r.owner_id=?1
     AND r.conversation_id=v.conversation_id AND r.enabled=1)
   AND (EXISTS(SELECT 1 FROM whatsapp_ingress_bindings b
       JOIN whatsapp_ingress_aliases a ON a.binding_id=b.binding_id AND a.role='owner' AND a.active=1
       WHERE b.owner_id=?1 AND b.conversation_id=v.conversation_id AND b.state='enabled')
     OR NOT EXISTS(SELECT 1 FROM whatsapp_ingress_bindings b WHERE b.conversation_id=v.conversation_id)
       AND NOT EXISTS(SELECT 1 FROM whatsapp_chat_provisions w
         WHERE w.owner_id=?1 AND w.conversation_id=v.conversation_id))
   AND (?2 IS NULL OR v.conversation_id=?2)
 ORDER BY v.conversation_id";

/// Id, name and whether the owner opted out.
pub(in crate::ledger) async fn outside(
    c: &mut Conn,
    owner: &str,
    only: Option<&str>,
) -> Result<Vec<(String, String, bool)>> {
    sqlx::query_as(&visible(OUTSIDE))
        .bind(owner)
        .bind(only)
        .fetch_all(c)
        .await
        .map_err(unavailable)
}

impl Store {
    /// Take in chats that are still missing (internal background pass).
    /// One that fails does not keep the others out; it stays in `outside`.
    pub async fn ledger_take_in_chats(&self) -> Result<u32> {
        if self.authority.is_some() {
            return Err(ResourceError::Unauthorized);
        }
        let mut read = self.pool.begin().await.map_err(unavailable)?;
        let owners: Vec<String> = sqlx::query_scalar("SELECT id FROM owners")
            .fetch_all(&mut *read)
            .await
            .map_err(unavailable)?;
        let mut missing = Vec::new();
        for owner in owners {
            for (conversation, _, opted_out) in outside(&mut read, &owner, None).await? {
                if !opted_out {
                    missing.push((owner.clone(), conversation));
                }
            }
        }
        read.commit().await.map_err(unavailable)?;
        let mut taken = 0;
        for (owner, conversation) in missing.into_iter().take(PASS) {
            match self.take_in_chat(&owner, &conversation).await {
                Ok(joined) => taken += u32::from(joined),
                Err(error) => eprintln!(
                    "orkestr-v2-server ledger_take_in failed conversation={conversation} error={error:?}"
                ),
            }
        }
        Ok(taken)
    }

    /// False when the chat no longer qualifies or the owner opted out since the
    /// scan: the write lock is held before that is read again.
    pub(super) async fn take_in_chat(&self, owner: &str, conversation: &str) -> Result<bool> {
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(unavailable)?;
        let still = outside(&mut tx, owner, Some(conversation)).await?;
        if still.iter().all(|(_, _, opted_out)| *opted_out) {
            return Ok(false);
        }
        take_in(&mut tx, owner, conversation, now_ms()).await?;
        tx.commit().await.map_err(unavailable)?;
        Ok(true)
    }
}

/// Without automatic continuations and without a footer under its messages,
/// unless the owner chose them: being in the list changes nothing in the chat.
/// A new WhatsApp chat made here has no look to keep: it starts with the footer.
async fn take_in(c: &mut Conn, owner: &str, conversation: &str, now: i64) -> Result<()> {
    let first: Option<i64> = sqlx::query_scalar(
        "SELECT CAST(round(unixepoch(e.occurred_at,'subsec')*1000) AS INTEGER) FROM events e
         WHERE e.conversation_id=? AND e.kind='message_accepted' ORDER BY e.sequence LIMIT 1",
    )
    .bind(conversation)
    .fetch_optional(&mut *c)
    .await
    .map_err(unavailable)?;
    let new = first.filter(|first| now - first < NEW_MS);
    // A question binds only answers that came after this time.
    let since = new.map_or(now, |first| first - 1);
    let inserted = sqlx::query(
        "INSERT OR IGNORE INTO ledger_enrollments(owner_id,conversation_id,enrolled_ms) VALUES(?,?,?)",
    )
    .bind(owner)
    .bind(conversation)
    .bind(since)
    .execute(&mut *c)
    .await
    .map_err(unavailable)?
    .rows_affected();
    if inserted == 0 {
        return Ok(());
    }
    // Limits the owner has set stay as they are.
    let own: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM ledger_system_limits
         WHERE owner_id=? AND conversation_id=? AND updated_ms<>?)",
    )
    .bind(owner)
    .bind(conversation)
    .bind(NOT_CHOSEN)
    .fetch_one(&mut *c)
    .await
    .map_err(unavailable)?;
    let made_here: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM whatsapp_chat_provisions WHERE owner_id=? AND conversation_id=?)",
    )
    .bind(owner)
    .bind(conversation)
    .fetch_one(&mut *c)
    .await
    .map_err(unavailable)?;
    let joining = Joining {
        new: new.is_some(),
        // It joins before its first message, as soon as its owner is connected.
        footer: made_here && (first.is_none() || new.is_some()),
        caps_zero: !own,
    };
    Policy::taken_in(c, owner, conversation, joining, now).await?;
    if own {
        return Ok(());
    }
    let none = LedgerSystemLimits {
        per_hour: 0,
        per_day: 0,
        max_hops: 0,
    };
    write_limits(c, owner, conversation, Some(&none), NOT_CHOSEN).await
}
