//! Accepted messages that no turn took and that Core does not start by itself.
use super::execution_window::{startable, NEVER_RAN, SCAN_MAX_AGE_MS};
use super::*;
use orkestr_v2_contracts::{ConversationId, MessageId, OwnerInputRetirementRequest};

#[derive(sqlx::FromRow)]
pub(crate) struct NotStartedInput {
    pub conversation_id: String,
    pub message_id: String,
    pub text: String,
    pub since_ms: i64,
    pub can_start: bool,
    #[sqlx(skip)]
    pub can_drop: bool,
    pub attempt: String,
}

/// The place of input `i` in the queue (`q`, optional) and how often it was tried.
const ATTEMPT: &str = "coalesce(q.state||':'||q.request_key,'')";

/// Oldest first. A message that still has its place in the queue is waiting,
/// and one that Core puts back by itself within a day is not listed yet. One
/// that a Stop of the owner holds is listed at once.
pub(crate) async fn not_started(
    c: &mut SqliteConnection,
    owner: &str,
    now: i64,
) -> Result<Vec<NotStartedInput>> {
    let mut inputs: Vec<NotStartedInput> = sqlx::query_as(&format!(
        "SELECT * FROM (
           SELECT i.conversation_id,i.message_id,substr(m.text,1,200) AS text,{at} AS since_ms,
             ({startable}) AS can_start,{ATTEMPT} AS attempt,
             EXISTS(SELECT 1 FROM ordinary_input_holds h WHERE h.event_id=i.event_id) AS held,
             EXISTS(SELECT 1 FROM production_held_inputs h
               JOIN production_cancellations sc ON sc.event_id=h.boundary_event_id
               WHERE h.event_id=i.event_id AND NOT {release_stop}) AS stopped,
             q.state='withdrawn' AND q.withdrawal<>'reconciliation_required' AS withdrawn
           FROM conversations c CROSS JOIN reasoning_inbox i INDEXED BY inbox_lease
             ON i.conversation_id=c.id AND i.state='queued'
           JOIN messages m ON m.id=i.message_id JOIN events e ON e.id=i.event_id
           LEFT JOIN execution_window_queue q ON q.event_id=i.event_id
           WHERE c.owner_id=?1 AND m.actor_kind='owner' AND coalesce(q.state,'')<>'queued'
             AND NOT EXISTS(SELECT 1 FROM execution_window_inputs x WHERE x.event_id=i.event_id)
             AND {NEVER_RAN})
         WHERE ?2-since_ms>?3 OR stopped OR (withdrawn AND NOT held)
         ORDER BY since_ms,message_id",
        at = cut_release::occurred_ms("e"),
        startable = startable(),
        release_stop = cut_release::release_stop("sc"),
    ))
    .bind(owner)
    .bind(now)
    .bind(SCAN_MAX_AGE_MS)
    .fetch_all(&mut *c)
    .await
    .map_err(db)?;
    let owner = OwnerId(owner.parse().map_err(db)?);
    for input in &mut inputs {
        let conversation = ConversationId(input.conversation_id.parse().map_err(db)?);
        let message = MessageId(input.message_id.parse().map_err(db)?);
        let row = retired_inputs::inbox_row(c, &owner, &conversation, &message).await?;
        if let Some(row) = row {
            input.can_drop =
                retired_inputs::retirable(c, &owner, &conversation, &message, &row, true).await?;
        }
    }
    Ok(inputs)
}

impl Store {
    /// The owner starts one of them: it goes back in line, in its old place in
    /// its chat. `false` when it runs, ran, is held or was dropped.
    pub async fn start_input_for_browser(
        &self,
        credential: &str,
        conversation: &ConversationId,
        message: &MessageId,
    ) -> Result<bool> {
        let (mut tx, _, input) = self.own_input(credential, conversation, message).await?;
        if !execution_window::requeue_unheld(&mut tx, input.get("event_id")).await? {
            return Ok(false);
        }
        execution_window::keep_order(&mut tx, &conversation.to_string()).await?;
        self.commit_inbox(tx, conversation).await.map_err(db)?;
        Ok(true)
    }

    /// The owner drops one of them. `false` when it is no longer in the
    /// `attempt` he saw, for example started again on another device.
    pub async fn drop_input_for_browser(
        &self,
        credential: &str,
        conversation: &ConversationId,
        message: &MessageId,
        attempt: &str,
    ) -> Result<bool> {
        let (mut tx, owner, input) = self.own_input(credential, conversation, message).await?;
        let now: Option<String> = sqlx::query_scalar(&format!(
            "SELECT {ATTEMPT} FROM reasoning_inbox i
             LEFT JOIN execution_window_queue q ON q.event_id=i.event_id WHERE i.event_id=?"
        ))
        .bind(input.get::<String, _>("event_id"))
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let dropped = OwnerInputRetirementRequest {
            request_key: format!("dropped-by-owner:{message}"),
            reason: "Dropped by the owner".into(),
        };
        if now.as_deref() != Some(attempt)
            || retired_inputs::retire_row(
                &mut tx,
                &owner,
                conversation,
                message,
                &input,
                &dropped,
                true,
            )
            .await?
            .is_none()
        {
            return Ok(false);
        }
        self.commit_inbox(tx, conversation).await.map_err(db)?;
        Ok(true)
    }

    /// The writer transaction and the owner of this browser (never a service session), who has this conversation.
    pub(super) async fn browser_writer(
        &self,
        credential: &str,
        conversation: &ConversationId,
    ) -> Result<(sqlx::Transaction<'_, sqlx::Sqlite>, OwnerId)> {
        if self.authority.is_some() || credential.is_empty() || credential.len() > 1024 {
            return Err(RuntimeStoreError::Unauthorized);
        }
        let mut tx = self.begin_writer().await?;
        let owner: String = sqlx::query_scalar(
            "SELECT owner_id FROM auth_sessions WHERE token_hash=? AND expires_at>unixepoch()
             AND kind='browser' AND service_credential_id IS NULL",
        )
        .bind(crate::digest(credential))
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
        .ok_or(RuntimeStoreError::Unauthorized)?;
        let owner = OwnerId(owner.parse().map_err(db)?);
        crate::runtime::scope(&mut tx, &owner, conversation).await?;
        Ok((tx, owner))
    }

    /// The same, and his input.
    async fn own_input(
        &self,
        credential: &str,
        conversation: &ConversationId,
        message: &MessageId,
    ) -> Result<(
        sqlx::Transaction<'_, sqlx::Sqlite>,
        OwnerId,
        sqlx::sqlite::SqliteRow,
    )> {
        let (mut tx, owner) = self.browser_writer(credential, conversation).await?;
        let input = retired_inputs::inbox_row(&mut tx, &owner, conversation, message)
            .await?
            .ok_or(RuntimeStoreError::NotFound)?;
        Ok((tx, owner, input))
    }
}
