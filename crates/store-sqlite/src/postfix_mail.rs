//! Durable Postfix custody. The dispatcher serializes delivery and route changes.
use crate::{db, Store};
use orkestr_v2_application::{Result, StoreError};
use serde::{Deserialize, Serialize};
use sqlx::Row;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Consumer {
    Legacy,
    Rust,
}

impl Consumer {
    fn as_str(self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::Rust => "rust",
        }
    }
}

/// Envelope values come from the Postfix pipe. The route and binding come from
/// the mailbox authority. The delivery key distinguishes Postfix queue entries
/// and recipients, and the dedupe key uses the mailbox's message identity.
pub struct Delivery<'a> {
    pub delivery_key: &'a str,
    pub dedupe_key: &'a str,
    pub queue_id: &'a str,
    pub smtp_sender: &'a str,
    pub recipient: &'a str,
    pub original_recipient: &'a str,
    pub route: &'a str,
    pub mailbox_id: &'a str,
    pub owner_id: &'a str,
    pub attachment_count: u8,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, sqlx::Type)]
#[sqlx(rename_all = "snake_case")]
pub enum AttachmentPolicy {
    None,
    Quarantined,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Reservation {
    Pending {
        consumer: Consumer,
        attachment_policy: AttachmentPolicy,
    },
    Accepted(Consumer),
}

fn bounded(value: &str, max: usize) -> bool {
    value.len() <= max && !value.chars().any(char::is_control)
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReaderMetadata {
    #[serde(skip_serializing_if = "Option::is_none")]
    message_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    date_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    subject: Option<String>,
}

impl ReaderMetadata {
    fn canonical_json(input: &str) -> Result<String> {
        // Bound decoding work and require a named-field object.
        if input.len() > 65_536 || !input.trim_start().starts_with('{') {
            return Err(StoreError::Invalid);
        }
        let metadata: Self = serde_json::from_str(input).map_err(|_| StoreError::Invalid)?;
        // Mail reader references are 24 lowercase hex digits. Sender and subject
        // budgets fit 500 and 300 characters respectively at four bytes each.
        if !metadata.message_ref.as_deref().is_none_or(|value| {
            value.len() == 24
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        }) || !metadata
            .from
            .as_deref()
            .is_none_or(|value| bounded(value, 2_000))
            || !metadata
                .subject
                .as_deref()
                .is_none_or(|value| bounded(value, 1_200))
        {
            return Err(StoreError::Invalid);
        }
        serde_json::to_string(&metadata).map_err(|_| StoreError::Invalid)
    }
}

impl Delivery<'_> {
    fn valid(&self) -> bool {
        !self.queue_id.is_empty()
            && self.queue_id.len() <= 64
            && self
                .queue_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric())
            && bounded(self.smtp_sender, 1024)
            && bounded(self.original_recipient, 1024)
            && [
                (self.delivery_key, 128),
                (self.dedupe_key, 256),
                (self.recipient, 1024),
                (self.route, 1024),
                (self.mailbox_id, 256),
                (self.owner_id, 256),
            ]
            .into_iter()
            .all(|(value, max)| !value.is_empty() && bounded(value, max))
            && self.attachment_count <= 100
    }
}

impl Store {
    /// Read a Rust custody receipt without opening a write transaction.
    pub async fn accepted_rust_postfix_mail(
        &self,
        key: &str,
        route: &str,
        mailbox_id: &str,
        owner_id: &str,
    ) -> Result<bool> {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM postfix_mail_acceptance
                            WHERE delivery_key = ? AND dedupe_key = delivery_key
                              AND route = ? AND mailbox_id = ? AND owner_id = ?
                              AND consumer = 'rust' AND state = 'accepted')",
        )
        .bind(key)
        .bind(route)
        .bind(mailbox_id)
        .bind(owner_id)
        .fetch_one(&self.pool)
        .await
        .map_err(db)
    }

    /// Pin the consumer before any external delivery. An existing accepted row
    /// acknowledges a retry regardless of the currently selected consumer.
    /// A different queue entry with a duplicate pending key waits for the
    /// original delivery to finish.
    pub async fn reserve_postfix_mail(
        &self,
        delivery: &Delivery<'_>,
        selected: Consumer,
    ) -> Result<Reservation> {
        if !delivery.valid() {
            return Err(StoreError::Invalid);
        }
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        sqlx::query(
            "INSERT INTO postfix_mail_acceptance (
                dedupe_key, delivery_key, queue_id, smtp_sender, recipient,
                original_recipient, route, mailbox_id, owner_id,
                attachment_count, attachment_policy, consumer, state
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending')
             ON CONFLICT DO NOTHING",
        )
        .bind(delivery.dedupe_key)
        .bind(delivery.delivery_key)
        .bind(delivery.queue_id)
        .bind(delivery.smtp_sender)
        .bind(delivery.recipient)
        .bind(delivery.original_recipient)
        .bind(delivery.route)
        .bind(delivery.mailbox_id)
        .bind(delivery.owner_id)
        .bind(delivery.attachment_count)
        .bind(if delivery.attachment_count == 0 {
            AttachmentPolicy::None
        } else {
            AttachmentPolicy::Quarantined
        })
        .bind(selected.as_str())
        .execute(&mut *tx)
        .await
        .map_err(db)?;

        let rows = sqlx::query(
            "SELECT dedupe_key, delivery_key, route, mailbox_id, owner_id, consumer, state,
                    queue_id, smtp_sender, recipient, original_recipient,
                    attachment_count, attachment_policy
               FROM postfix_mail_acceptance
              WHERE dedupe_key = ? OR delivery_key = ?",
        )
        .bind(delivery.dedupe_key)
        .bind(delivery.delivery_key)
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        let [row] = rows.as_slice() else {
            return Err(StoreError::Conflict);
        };
        if row.get::<&str, _>("dedupe_key") != delivery.dedupe_key
            || row.get::<&str, _>("route") != delivery.route
            || row.get::<&str, _>("mailbox_id") != delivery.mailbox_id
            || row.get::<&str, _>("owner_id") != delivery.owner_id
        {
            return Err(StoreError::Conflict);
        }
        let same_delivery = row.get::<&str, _>("delivery_key") == delivery.delivery_key;
        if same_delivery
            && (row.get::<&str, _>("queue_id") != delivery.queue_id
                || row.get::<&str, _>("smtp_sender") != delivery.smtp_sender
                || row.get::<&str, _>("recipient") != delivery.recipient
                || row.get::<&str, _>("original_recipient") != delivery.original_recipient
                || row.get::<u8, _>("attachment_count") != delivery.attachment_count)
        {
            return Err(StoreError::Conflict);
        }
        let consumer = match row.get::<&str, _>("consumer") {
            "legacy" => Consumer::Legacy,
            "rust" => Consumer::Rust,
            _ => return Err(StoreError::Unavailable),
        };
        let reservation = match row.get::<&str, _>("state") {
            "pending" if same_delivery => Reservation::Pending {
                consumer,
                attachment_policy: row.try_get("attachment_policy").map_err(db)?,
            },
            "accepted" => Reservation::Accepted(consumer),
            _ => return Err(StoreError::Conflict),
        };
        tx.commit().await.map_err(db)?;
        Ok(reservation)
    }

    /// Acknowledge only after the selected consumer has accepted. For Rust,
    /// commit the bounded reader metadata with the receipt in the same write.
    pub async fn accept_postfix_mail(
        &self,
        delivery_key: &str,
        consumer: Consumer,
        reader_message: Option<&str>,
    ) -> Result<()> {
        let reader_message = match (consumer, reader_message) {
            (Consumer::Legacy, None) => None,
            (Consumer::Rust, Some(message)) => Some(ReaderMetadata::canonical_json(message)?),
            _ => return Err(StoreError::Invalid),
        };
        let changed = sqlx::query(
            "UPDATE postfix_mail_acceptance
             SET state = 'accepted', reader_message = json_set(?, '$.rawAcceptedAt', unixepoch())
               WHERE delivery_key = ? AND consumer = ? AND state = 'pending'",
        )
        .bind(reader_message)
        .bind(delivery_key)
        .bind(consumer.as_str())
        .execute(&self.pool)
        .await
        .map_err(db)?
        .rows_affected();
        if changed != 1 {
            return Err(StoreError::Conflict);
        }
        Ok(())
    }

    /// Legacy receipts can settle an ambiguous attempt before a selector switch.
    pub async fn pending_legacy_postfix_mail(
        &self,
        route: &str,
        mailbox: &str,
        owner: &str,
    ) -> Result<Vec<(String, String)>> {
        sqlx::query_as(
            "SELECT delivery_key, dedupe_key FROM postfix_mail_acceptance
              WHERE route = ? AND mailbox_id = ? AND owner_id = ?
                AND state = 'pending' AND consumer = 'legacy'
              ORDER BY delivery_key LIMIT 16",
        )
        .bind(route)
        .bind(mailbox)
        .bind(owner)
        .fetch_all(&self.pool)
        .await
        .map_err(db)
    }

    /// Check while holding the same route lock used by the dispatcher. A
    /// deferred delivery with unresolved custody prevents a consumer switch.
    pub async fn postfix_mail_route_pending(&self, route: &str) -> Result<bool> {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM postfix_mail_acceptance
                            WHERE route = ? AND state = 'pending')",
        )
        .bind(route)
        .fetch_one(&self.pool)
        .await
        .map_err(db)
    }
}

#[cfg(test)]
mod tests;
