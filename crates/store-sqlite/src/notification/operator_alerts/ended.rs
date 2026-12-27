//! A warning about one message closes when Core knows how that message ended.
use super::{db, Result, Store};

/// `i`: a Deep turn took this input and is over, or a receipt says that it
/// never runs (replaced, answered elsewhere or dropped).
const INPUT_ENDED: &str = "(i.state='retired'
  OR (i.state='consumed' AND EXISTS(SELECT 1 FROM production_runs r WHERE r.id=i.admitted_run_id
        AND r.state IN ('succeeded','failed','blocked','cancelled')))
  OR EXISTS(SELECT 1 FROM production_runs r WHERE r.event_id=i.event_id AND r.role='deep'
        AND r.state='succeeded'))";

/// Producers whose warning is about one message or request, and how its name
/// or text leads to that message. None of them reports the end itself. A row
/// that leads nowhere has an unknown end and stays open.
fn ended() -> String {
    format!(
        "CASE a.source
          WHEN 'v2-window-queue-withdrawn' THEN EXISTS(
            SELECT 1 FROM reasoning_inbox i WHERE i.event_id=a.name AND {INPUT_ENDED})
          WHEN 'v2-window-queue-deferred' THEN EXISTS(
            SELECT 1 FROM reasoning_inbox i WHERE i.event_id=a.name AND {INPUT_ENDED})
          WHEN 'v2-window-open-failed' THEN EXISTS(
            SELECT 1 FROM execution_window_open_failures f
            JOIN execution_window_open_failure_inputs x ON x.failure_id=f.id WHERE f.window_id=a.name)
            AND NOT EXISTS(SELECT 1 FROM execution_window_open_failures f
            CROSS JOIN execution_window_open_failure_inputs x ON x.failure_id=f.id
            CROSS JOIN reasoning_inbox i ON i.event_id=x.event_id WHERE f.window_id=a.name AND NOT {INPUT_ENDED})
          WHEN 'root-request-undelivered' THEN a.title LIKE '%(1)' AND EXISTS(
            SELECT 1 FROM managed_operations o
            JOIN messages m ON m.owner_id=o.owner_id AND m.conversation_id=o.conversation_id
              AND m.request_key='automatic-host-result-'||o.id
            JOIN reasoning_inbox i ON i.message_id=m.id
            WHERE o.id=substr(a.what,1,36) AND i.state='consumed' AND {INPUT_ENDED})
          ELSE 0 END"
    )
}

/// Closes them in the caller's transaction, one journal line each: that list
/// is enough to open them again.
pub(super) async fn close(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    owner: Option<&str>,
    now: i64,
) -> Result<()> {
    let closed: Vec<(String, String)> = sqlx::query_as(&format!(
        "UPDATE operator_alerts AS a SET state='resolved',severity='ok',resolved_at=?1,updated_ms=?1
         WHERE a.state='firing' AND a.action_item=0 AND a.severity<>'crit'
           AND (?2 IS NULL OR a.owner_id=?2) AND {}
         RETURNING id,source",
        ended()
    ))
    .bind(now)
    .bind(owner)
    .fetch_all(&mut **tx)
    .await
    .map_err(db)?;
    for (id, source) in closed {
        eprintln!("orkestr-v2-server operator_alert_closed alert={id} source={source} cause=message_ended");
    }
    Ok(())
}

impl Store {
    /// The messages end without the producers: Core looks by itself.
    pub async fn close_ended_alerts(&self) -> Result<()> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        close(&mut tx, None, crate::conversation_resources::now_ms()).await?;
        tx.commit().await.map_err(db)
    }
}
