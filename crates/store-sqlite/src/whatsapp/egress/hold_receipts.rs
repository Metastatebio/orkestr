use super::*;
use orkestr_v2_contracts::{ConversationId, OwnerId};

/// One reviewed interval from the Root native-attach authority.
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeHoldInterval {
    pub conversation_id: ConversationId,
    pub started_ms: i64,
    pub expires_ms: i64,
    pub released_ms: Option<i64>,
}

impl Store {
    pub async fn record_whatsapp_hold_intervals(
        &self,
        owner: &OwnerId,
        conversation: &ConversationId,
        intervals: &[NativeHoldInterval],
    ) -> Result<()> {
        if intervals.is_empty() {
            return Ok(());
        }
        let mut tx = self.begin_writer().await?;
        for interval in intervals {
            if &interval.conversation_id != conversation
                || interval.started_ms <= 0
                || interval.expires_ms <= interval.started_ms
                || interval.released_ms.is_some_and(|release| {
                    release < interval.started_ms || release > interval.expires_ms
                })
            {
                return Err(RuntimeStoreError::InvalidInput);
            }
            sqlx::query(
                "INSERT INTO native_attach_hold_intervals
                 (hold_id,owner_id,conversation_id,started_ms,expires_ms,released_ms)
                 VALUES(?,?,?,?,?,?)
                 ON CONFLICT(hold_id) DO UPDATE SET
                    expires_ms=max(expires_ms,excluded.expires_ms),
                    released_ms=coalesce(released_ms,excluded.released_ms)
                 WHERE released_ms IS NULL AND (owner_id,conversation_id,started_ms)
                    =(excluded.owner_id,excluded.conversation_id,excluded.started_ms)",
            )
            .bind(format!("{conversation}:{}", interval.started_ms))
            .bind(owner.to_string())
            .bind(conversation.to_string())
            .bind(interval.started_ms)
            .bind(interval.expires_ms)
            .bind(interval.released_ms)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        }
        tx.commit().await.map_err(db)
    }
}

/// Persist the release of an exact Stop hold within its release transaction.
pub(crate) async fn release_stop_hold(
    tx: &mut SqliteConnection,
    event: &str,
    boundary: &str,
) -> Result<u64> {
    sqlx::query(
        "INSERT INTO production_held_input_releases(event_id,boundary_event_id,released_ms)
         SELECT event_id,boundary_event_id,cast(round(unixepoch('now','subsec')*1000) AS INTEGER)
         FROM production_held_inputs
         WHERE event_id=?1 AND boundary_event_id=?2
           AND EXISTS(SELECT 1 FROM whatsapp_egress_policies p
                      JOIN whatsapp_egress_bindings b USING(binding_id)
                      WHERE p.conversation_id=production_held_inputs.conversation_id
                        AND p.binding_generation=b.generation AND b.enabled=1)
         ON CONFLICT(event_id,boundary_event_id) DO NOTHING",
    )
    .bind(event)
    .bind(boundary)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    let deleted =
        sqlx::query("DELETE FROM production_held_inputs WHERE event_id=? AND boundary_event_id=?")
            .bind(event)
            .bind(boundary)
            .execute(tx)
            .await
            .map_err(db)?;
    Ok(deleted.rows_affected())
}
