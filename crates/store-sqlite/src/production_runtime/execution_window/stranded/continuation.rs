//! An automatic result (a source continuation, for example a host tool result) released by a
//! window that ended before its turn came.

// Like a timer occurrence it has no sender who could send it again: the adapter re-admits
// released owner messages, but nothing re-admits a result. Its queue intent stays `dispatched`
// to the closed window and Core claims only inputs of the current window, so it would never run
// and never be retired. Its queue intent therefore goes back in line exactly once, under its
// own retry key, the same way `open::retry_timer_inputs` handles a timer. The dispatcher then
// rechecks its source fence before any window opens for it: a result whose source turn is still
// the session's latest gets its one continuation turn (`continuation_groups`); one whose
// session moved on is retired with a receipt (`superseded_source`). A second release leaves it
// released.

use super::*;

pub(super) async fn retry_continuation_inputs(
    tx: &mut SqliteConnection,
    window: Uuid,
    release: &[String],
    failed_open: bool,
) -> Result<()> {
    const FIRST_RETRY: u32 = 1;
    // Closed constant SQL, never caller data: this one release is the only
    // archived release of the event.
    let released_once = if failed_open {
        "(SELECT count(*) FROM execution_window_open_failure_inputs f WHERE f.event_id=?1)=1 AND NOT EXISTS(SELECT 1 FROM execution_window_released_inputs f WHERE f.event_id=?1)"
    } else {
        "(SELECT count(*) FROM execution_window_released_inputs f WHERE f.event_id=?1)=1 AND NOT EXISTS(SELECT 1 FROM execution_window_open_failure_inputs f WHERE f.event_id=?1)"
    };
    let key = super::queue::SOURCE_CONTINUATION_KEY;
    for event in release {
        let Some(row) = sqlx::query(&format!("SELECT q.message_id,q.input_request_key FROM execution_window_queue q JOIN reasoning_inbox i ON i.event_id=q.event_id AND i.message_id=q.message_id WHERE q.event_id=?1 AND q.window_id=?2 AND q.state='dispatched' AND q.request_key=?3||?1 AND i.state='queued' AND EXISTS(SELECT 1 FROM source_admission_fences f WHERE f.message_id=q.message_id) AND NOT EXISTS(SELECT 1 FROM production_runs r WHERE r.event_id=?1) AND NOT EXISTS(SELECT 1 FROM ordinary_input_holds h WHERE h.event_id=?1) AND {released_once}"))
            .bind(event)
            .bind(window.to_string())
            .bind(key)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?
        else {
            continue;
        };
        let retry = super::queue::continuation_retry_intent(
            MessageId(row.get::<String, _>("message_id").parse().map_err(db)?),
            EventId(event.parse().map_err(db)?),
            row.get::<&str, _>("input_request_key"),
            FIRST_RETRY,
        );
        if !retry.is_valid() {
            return Err(RuntimeStoreError::InvalidInput);
        }
        let digest = crate::digest(&serde_json::to_string(&retry).map_err(db)?);
        let moved = sqlx::query("UPDATE execution_window_queue SET state='queued',window_id=NULL,request_key=?4,semantic_digest=?5 WHERE event_id=?1 AND window_id=?2 AND state='dispatched' AND request_key=?3||?1")
            .bind(event)
            .bind(window.to_string())
            .bind(key)
            .bind(&retry.request_key)
            .bind(digest)
            .execute(&mut *tx)
            .await
            .map_err(db)?
            .rows_affected();
        if moved != 1 {
            return Err(RuntimeStoreError::Fenced);
        }
    }
    Ok(())
}

/// ORK-896: a task ledger system continuation (`ledger-window:` intent of a
/// `ledger-system:` input) released the same way has no sender either. It
/// goes back in line exactly once under `ledger-window:<event>:retry1`; the
/// dispatcher opens the next window for it and Core repeats every source
/// predicate. A second release leaves it released: the ledger observer
/// then still shows its continuation queued, with the input unrun.
pub(super) async fn retry_ledger_inputs(
    tx: &mut SqliteConnection,
    window: Uuid,
    release: &[String],
    failed_open: bool,
) -> Result<()> {
    const KEY: &str = crate::ledger::system_admit::SYSTEM_WINDOW_KEY;
    // Closed constant SQL, never caller data: this one release is the only
    // archived release of the event.
    let released_once = if failed_open {
        "(SELECT count(*) FROM execution_window_open_failure_inputs f WHERE f.event_id=?1)=1 AND NOT EXISTS(SELECT 1 FROM execution_window_released_inputs f WHERE f.event_id=?1)"
    } else {
        "(SELECT count(*) FROM execution_window_released_inputs f WHERE f.event_id=?1)=1 AND NOT EXISTS(SELECT 1 FROM execution_window_open_failure_inputs f WHERE f.event_id=?1)"
    };
    for event in release {
        let Some(row) = sqlx::query(&format!("SELECT q.message_id,q.input_request_key FROM execution_window_queue q JOIN reasoning_inbox i ON i.event_id=q.event_id AND i.message_id=q.message_id WHERE q.event_id=?1 AND q.window_id=?2 AND q.state='dispatched' AND q.request_key=?3||?1 AND i.state='queued' AND EXISTS(SELECT 1 FROM ledger_system_continuations s WHERE s.message_id=q.message_id AND s.state='admitted') AND NOT EXISTS(SELECT 1 FROM production_runs r WHERE r.event_id=?1) AND NOT EXISTS(SELECT 1 FROM ordinary_input_holds h WHERE h.event_id=?1) AND {released_once}"))
            .bind(event)
            .bind(window.to_string())
            .bind(KEY)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?
        else {
            continue;
        };
        let retry = ExecutionWindowRequest {
            request_key: format!("{KEY}{event}:retry1"),
            input_message_id: MessageId(row.get::<String, _>("message_id").parse().map_err(db)?),
            input_event_id: EventId(event.parse().map_err(db)?),
            input_request_key: row.get::<String, _>("input_request_key"),
            expected_generation: 0,
            window_id: None,
            predecessor_window_id: None,
        };
        if !retry.is_valid() {
            return Err(RuntimeStoreError::InvalidInput);
        }
        let digest = crate::digest(&serde_json::to_string(&retry).map_err(db)?);
        let moved = sqlx::query("UPDATE execution_window_queue SET state='queued',window_id=NULL,request_key=?4,semantic_digest=?5 WHERE event_id=?1 AND window_id=?2 AND state='dispatched' AND request_key=?3||?1")
            .bind(event)
            .bind(window.to_string())
            .bind(KEY)
            .bind(&retry.request_key)
            .bind(digest)
            .execute(&mut *tx)
            .await
            .map_err(db)?
            .rows_affected();
        if moved != 1 {
            return Err(RuntimeStoreError::Fenced);
        }
    }
    Ok(())
}

/// A failed open releases a WhatsApp message Core took in itself (its intent
/// is `whatsapp-ingress:<digest>:window`) up to this often back in line.
const WHATSAPP_RETRIES: u32 = 3;

/// The next request key of a released WhatsApp intent; none after the last.
fn whatsapp_retry_key(key: &str) -> Option<String> {
    let (first, done) = match key.rsplit_once(":retry") {
        Some((first, done)) => (first, done.parse().ok()?),
        None => (key, 0),
    };
    let intent = first.starts_with(crate::whatsapp_ingress::INGRESS_REQUEST_PREFIX)
        && first.ends_with(":window");
    (intent && done < WHATSAPP_RETRIES).then(|| format!("{first}:retry{}", done + 1))
}

/// A WhatsApp message whose window failed to open keeps its place: its intent
/// goes back in line at its old position, so a newer message of the chat cannot
/// run before it. Nothing of it ran (no run of any role exists), and the
/// manager admits it again only because the failed window spent nothing. After
/// `WHATSAPP_RETRIES` it stays released, and the egress recovery admits it
/// again as a new message or closes it with a notice in the chat.
pub(super) async fn retry_whatsapp_inputs(
    tx: &mut SqliteConnection,
    window: Uuid,
    release: &[String],
) -> Result<()> {
    for event in release {
        requeue_whatsapp(tx, &window.to_string(), event).await?;
    }
    Ok(())
}

/// Put the intent of one such message back in line; false when it may have
/// run, is held, was in an opened window or used its last retry.
pub(crate) async fn requeue_whatsapp(
    tx: &mut SqliteConnection,
    window: &str,
    event: &str,
) -> Result<bool> {
    let Some(row) = sqlx::query("SELECT q.message_id,q.input_request_key,q.request_key FROM execution_window_queue q JOIN reasoning_inbox i ON i.event_id=q.event_id AND i.message_id=q.message_id WHERE q.event_id=?1 AND q.window_id=?2 AND q.state='dispatched' AND i.state='queued' AND NOT EXISTS(SELECT 1 FROM production_runs r WHERE r.event_id=?1) AND NOT EXISTS(SELECT 1 FROM ordinary_input_holds h WHERE h.event_id=?1) AND NOT EXISTS(SELECT 1 FROM execution_window_released_inputs f WHERE f.event_id=?1) AND NOT EXISTS(SELECT 1 FROM execution_window_inputs f WHERE f.event_id=?1) AND EXISTS(SELECT 1 FROM execution_window_open_failure_inputs f WHERE f.event_id=?1 AND f.window_id=?2)")
            .bind(event)
            .bind(window)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?
        else {
            return Ok(false);
        };
    let Some(request_key) = whatsapp_retry_key(row.get("request_key")) else {
        return Ok(false);
    };
    let retry = ExecutionWindowRequest {
        request_key,
        input_message_id: MessageId(row.get::<String, _>("message_id").parse().map_err(db)?),
        input_event_id: EventId(event.parse().map_err(db)?),
        input_request_key: row.get("input_request_key"),
        expected_generation: 0,
        window_id: None,
        predecessor_window_id: None,
    };
    if !retry.is_valid() {
        return Err(RuntimeStoreError::InvalidInput);
    }
    let digest = crate::digest(&serde_json::to_string(&retry).map_err(db)?);
    let moved = sqlx::query("UPDATE execution_window_queue SET state='queued',window_id=NULL,request_key=?3,semantic_digest=?4 WHERE event_id=?1 AND window_id=?2 AND state='dispatched'")
            .bind(event)
            .bind(window)
            .bind(&retry.request_key)
            .bind(digest)
            .execute(&mut *tx)
            .await
            .map_err(db)?
            .rows_affected();
    if moved != 1 {
        return Err(RuntimeStoreError::Fenced);
    }
    Ok(true)
}
