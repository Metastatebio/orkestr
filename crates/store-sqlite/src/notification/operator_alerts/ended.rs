//! A warning about one message closes when Core knows how that message ended.
use super::{db, Result, Store};

/// `i`: the Deep turn that took this input succeeded, or a receipt says that it
/// never runs (replaced, answered elsewhere or dropped). A failed or stopped
/// turn is no end: the message may still need the owner.
const INPUT_ENDED: &str =
    "(EXISTS(SELECT 1 FROM owner_input_retirements o WHERE o.event_id=i.event_id)
  OR EXISTS(SELECT 1 FROM production_runs r WHERE r.id=i.admitted_run_id AND r.role='deep'
        AND r.state='succeeded')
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
            LEFT JOIN reasoning_inbox i ON i.event_id=x.event_id
            WHERE f.window_id=a.name AND (i.event_id IS NULL OR NOT {INPUT_ENDED}))
          WHEN 'root-request-undelivered' THEN a.title LIKE '%(1)' AND EXISTS(
            SELECT 1 FROM managed_operations o
            JOIN messages m ON m.owner_id=o.owner_id AND m.conversation_id=o.conversation_id
              AND m.request_key='automatic-host-result-'||o.id
            JOIN reasoning_inbox i ON i.message_id=m.id
            WHERE o.id=substr(a.what,1,36) AND i.state='consumed' AND {INPUT_ENDED})
          ELSE 0 END"
    )
}

/// At most so many in one pass; the next pass takes the rest.
const PASS: i64 = 200;

impl Store {
    /// The messages end without the producers: Core looks by itself. It searches
    /// without the writer and checks again when it closes. One journal line
    /// each: that list is enough to open them again.
    pub async fn close_ended_alerts(&self) -> Result<()> {
        let open = format!(
            "a.state='firing' AND a.action_item=0 AND a.severity<>'crit' AND {}",
            ended()
        );
        let found: Vec<String> = sqlx::query_scalar(&format!(
            "SELECT a.id FROM operator_alerts a WHERE {open} ORDER BY a.id LIMIT ?"
        ))
        .bind(PASS)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        if found.is_empty() {
            return Ok(());
        }
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let closed: Vec<(String, String)> = sqlx::query_as(&format!(
            "UPDATE operator_alerts AS a SET state='resolved',severity='ok',resolved_at=?1,updated_ms=?1
             WHERE a.id IN (SELECT value FROM json_each(?2)) AND {open} RETURNING id,source"
        ))
        .bind(crate::conversation_resources::now_ms())
        .bind(serde_json::to_string(&found).map_err(db)?)
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        for (id, source) in closed {
            eprintln!("orkestr-v2-server operator_alert_closed alert={id} source={source} cause=message_ended");
        }
        Ok(())
    }
}
