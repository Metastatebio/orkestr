use super::completion::{event_by_id, write_placeholder};
use super::*;

pub struct Observation<'a> {
    pub event_id: &'a str,
    pub provider_message_id: &'a str,
    pub sender_id: &'a str,
    pub from_me: bool,
    /// The provider reports a media-bearing event even when downloading failed.
    pub expects_media: bool,
    /// An older Core does not route this kind of file. After a rollback it must
    /// still be able to settle the reservation.
    pub placeholder: bool,
    pub kind: EventKind,
    pub observed_at_ms: u64,
    pub replay_only: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Reservation {
    pub sequence: u64,
    pub receipt_json: Option<String>,
}

impl Store {
    /// Resolve scope from the configured account and chat. Reservation performs
    /// the authenticated epoch and author checks before any durable write.
    pub async fn whatsapp_ingress_route(
        &self,
        account_id: &str,
        chat_id: &str,
        chat_kind: ChatKind,
    ) -> Result<Option<(String, bool)>> {
        sqlx::query_as(
            "SELECT binding_id, attachments_enabled FROM whatsapp_ingress_bindings
             WHERE account_id=? AND chat_id=? AND chat_kind=? AND state='enabled'",
        )
        .bind(account_id)
        .bind(chat_id)
        .bind(chat_kind.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(db)
    }

    /// Authorize before allocating a sequence. Reconnecting to an account
    /// fences superseded sessions while a retry keeps its original reservation.
    /// A full binding returns `Ok(None)` without allocating a sequence.
    pub async fn reserve_whatsapp_ingress(
        &self,
        session: &Session<'_>,
        scope: &BindingScope<'_>,
        observation: &Observation<'_>,
    ) -> Result<Option<Reservation>> {
        if ![
            scope.binding_id,
            scope.chat_id,
            observation.event_id,
            observation.provider_message_id,
            observation.sender_id,
        ]
        .into_iter()
        .all(wire_id)
            || (observation.kind == EventKind::Delete && observation.expects_media)
        {
            return Err(StoreError::Invalid);
        }
        let observed_at = encode(observation.observed_at_ms)?;
        let hash = metadata_digest(
            observation.provider_message_id,
            observation.sender_id,
            observation.from_me,
            observation.kind.as_str(),
            observation.expects_media,
        )?;

        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let epoch = verify_session(&mut tx, session).await?;
        let grant =
            reservation_grant(&mut tx, session.account_id, scope, observation.sender_id).await?;
        if observation.kind != EventKind::Message && grant.role != "owner" {
            return Err(StoreError::NotFound);
        }
        let previous: Option<(String, Option<String>, String)> = sqlx::query_as(
            "SELECT sequence,receipt_json,metadata_sha256
             FROM whatsapp_ingress_events WHERE binding_id=? AND event_id=?",
        )
        .bind(scope.binding_id)
        .bind(observation.event_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        if let Some((sequence, receipt_json, old_hash)) = previous {
            if old_hash != hash {
                return Err(StoreError::Conflict);
            }
            return Ok(Some(Reservation {
                sequence: counter(&sequence)?,
                receipt_json,
            }));
        }
        if observation.replay_only {
            return Err(StoreError::NotFound);
        }
        if counter(&grant.allocated)? - counter(&grant.settled)? >= grant.pending_limit as u64 {
            if observation.kind == EventKind::Message
                && sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT 1 FROM whatsapp_ingress_events
                     WHERE binding_id=? AND provider_message_id=? AND kind='message')",
                )
                .bind(scope.binding_id)
                .bind(observation.provider_message_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(db)?
            {
                return Err(StoreError::Conflict);
            }
            return Ok(None);
        }
        let sequence = next(&grant.allocated)?;
        let inserted = sqlx::query(
            "INSERT INTO whatsapp_ingress_events(
                binding_id,event_id,provider_message_id,sequence,kind,sender_id,participant_id,
                author_role,author_label,from_me,expects_media,accepted_epoch,grant_generation,
                observed_at_ms,metadata_sha256
             ) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)
             ON CONFLICT DO NOTHING",
        )
        .bind(scope.binding_id)
        .bind(observation.event_id)
        .bind(observation.provider_message_id)
        .bind(&sequence)
        .bind(observation.kind.as_str())
        .bind(observation.sender_id)
        .bind(grant.participant)
        .bind(grant.role)
        .bind(grant.label)
        .bind(observation.from_me)
        .bind(observation.expects_media)
        .bind(epoch)
        .bind(grant.generation)
        .bind(observed_at)
        .bind(hash)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        if inserted.rows_affected() != 1 {
            return Err(StoreError::Conflict);
        }
        sqlx::query("UPDATE whatsapp_ingress_bindings SET allocated_sequence=? WHERE binding_id=?")
            .bind(&sequence)
            .bind(scope.binding_id)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        if observation.expects_media && observation.placeholder {
            let event = event_by_id(&mut tx, scope.binding_id, observation.event_id).await?;
            write_placeholder(&mut tx, scope.binding_id, event).await?;
        }
        tx.commit().await.map_err(db)?;
        Ok(Some(Reservation {
            sequence: counter(&sequence)?,
            receipt_json: None,
        }))
    }
}

/// What the leaf observed, for comparing a repeated observation.
pub(super) fn metadata_digest(
    provider_message_id: &str,
    sender_id: &str,
    from_me: bool,
    kind: &str,
    media: bool,
) -> Result<String> {
    let metadata = serde_json::to_string(&(provider_message_id, sender_id, from_me, kind, media))
        .map_err(|_| StoreError::Invalid)?;
    Ok(crate::digest(&metadata))
}

#[derive(sqlx::FromRow)]
struct ReservationGrant {
    participant: String,
    role: String,
    label: String,
    generation: i64,
    allocated: String,
    settled: String,
    pending_limit: i64,
}

async fn reservation_grant(
    tx: &mut sqlx::SqliteConnection,
    account_id: &str,
    scope: &BindingScope<'_>,
    sender: &str,
) -> Result<ReservationGrant> {
    sqlx::query_as(
        "SELECT a.participant_id AS participant,a.role,a.label,b.grant_generation AS generation,
                b.allocated_sequence AS allocated,b.settled_through AS settled,b.pending_limit
         FROM whatsapp_ingress_bindings b
         JOIN whatsapp_ingress_aliases a ON a.binding_id=b.binding_id AND a.sender_id=? AND a.active=1
         WHERE b.binding_id=? AND b.account_id=? AND b.chat_id=? AND b.chat_kind=? AND b.state='enabled'
         AND EXISTS (SELECT 1 FROM whatsapp_ingress_aliases o
                     WHERE o.binding_id=b.binding_id AND o.role='owner' AND o.active=1)",
    )
    .bind(sender)
    .bind(scope.binding_id)
    .bind(account_id)
    .bind(scope.chat_id)
    .bind(scope.chat_kind.as_str())
    .fetch_optional(tx)
    .await
    .map_err(db)?
    .ok_or(StoreError::NotFound)
}
