//! An accepted input whose window ended before its turn came goes back in
//! line: Core opens the next window for it, whoever sent it.
//!
//! One rule for every kind of input (WhatsApp, web, a note, a timer
//! occurrence, an automatic result, a task ledger continuation) and no last
//! attempt. The dispatcher spaces the attempts
//! (`window_open_retries_authenticated`) and Core admission repeats every
//! source predicate, so a held, retired or superseded input never starts here.
//!
//! An input is never run twice: it goes back only while it is unclaimed, in no
//! window, and no run of it exists except a reservation that lapsed before the
//! provider saw it.
use super::*;
use crate::production_runtime::cut_turn::CONTINUATION_PREFIX;

/// An input nobody opens a window for must be this old before the scan takes
/// it: its sender may still be asking for the window itself.
const SCAN_GRACE_MS: i64 = 120_000;
/// The scan never starts an input older than this; it reports it instead.
pub(crate) const SCAN_MAX_AGE_MS: i64 = 86_400_000;
/// Rows one scan takes back in line.
const SCAN_LIMIT: i64 = 64;

/// Queue keys Core issued itself. A retry keeps the key's prefix, because the
/// source rules of these kinds read it.
const KEPT_KEYS: [&str; 4] = [
    "timer-window:",
    super::queue::SOURCE_CONTINUATION_KEY,
    crate::ledger::system_admit::SYSTEM_WINDOW_KEY,
    crate::whatsapp_ingress::INGRESS_REQUEST_PREFIX,
];
/// The key of any other input's retry: `window-retry:<event>:retry<n>`.
const RETRY_KEY: &str = "window-retry:";
/// `q`: Core's own next attempt for an input. Nothing of it has started, so it
/// stands in the way of no owner decision about the input or its chat.
pub(crate) const NEXT_ATTEMPT: &str = "q.state='queued' AND q.request_key GLOB '*:retry[1-9]*'";

/// `i`: claimed for a turn that never began, and nothing is left that could
/// still begin it: no run took it, the claim lapsed, the chat has no window.
pub(crate) const DEAD_CLAIM: &str = "i.state='claimed' AND i.admitted_run_id IS NULL AND i.admitted_fixture_run_id IS NULL
 AND i.claim_deadline_ms<=CAST((julianday('now')-2440587.5)*86400000 AS INTEGER)
 AND NOT EXISTS(SELECT 1 FROM execution_windows w WHERE w.conversation_id=i.conversation_id AND w.state!='closed')";
/// `i`, `m` and `q` (optional): an unstarted owner input without a window.
const WAITING: &str = "m.actor_kind='owner'
 AND NOT EXISTS(SELECT 1 FROM execution_window_inputs x WHERE x.event_id=i.event_id)
 AND NOT EXISTS(SELECT 1 FROM ordinary_input_holds h WHERE h.event_id=i.event_id)
 AND (q.event_id IS NULL OR (q.state='dispatched')
  OR (q.state='withdrawn' AND q.withdrawal='reconciliation_required'))
 AND (q.event_id IS NULL OR substr(q.request_key,1,14)!='ledger-window:'
  OR EXISTS(SELECT 1 FROM ledger_system_continuations s WHERE s.message_id=i.message_id AND s.state='admitted'))";
/// No turn of it began. An input that opened a window in which turns ran is
/// not proven either: the manager refuses it a second window.
const NEVER_RAN: &str = "NOT EXISTS(SELECT 1 FROM production_runs r WHERE r.event_id=i.event_id
 AND NOT (r.role='fast' AND r.dispatch_state='reserved' AND EXISTS(SELECT 1 FROM production_run_lapses l WHERE l.run_id=r.id)))
 AND NOT EXISTS(SELECT 1 FROM execution_window_released_inputs p JOIN execution_windows w ON w.id=p.window_id WHERE p.event_id=i.event_id AND w.input_event_id=p.event_id)";

/// The request key of an input's next attempt after the one under `last`.
fn next_key(last: Option<&str>, event: &str) -> String {
    let (base, done) = match last.and_then(|key| key.rsplit_once(":retry")) {
        Some((base, n)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => {
            (Some(base), n.parse::<u64>().unwrap_or(0))
        }
        _ => (last, 0),
    };
    let own = format!("{RETRY_KEY}{event}");
    match base {
        Some(base) if base == own || KEPT_KEYS.iter().any(|kind| base.starts_with(kind)) => {
            format!("{base}:retry{}", done.saturating_add(1))
        }
        _ => format!("{own}:retry1"),
    }
}

/// Put the inputs a window released back in line (caller's transaction).
pub(super) async fn requeue_released(tx: &mut SqliteConnection, release: &[String]) -> Result<()> {
    let mut last = None;
    for event in release {
        last = requeue(tx, event).await?.or(last);
    }
    // Once for all of them: it may give every waiting input of the chat a new place.
    match last {
        Some(conversation) => keep_order(tx, &conversation).await,
        None => Ok(()),
    }
}

/// A new request key for the queued intent of an input that had joined a window: the manager
/// keeps the first key with that window and takes the input into another one only under a key of
/// Core's own retry.
pub(crate) async fn renew_key(tx: &mut SqliteConnection, event: &str) -> Result<()> {
    let Some(row) = sqlx::query("SELECT request_key,message_id,input_request_key FROM execution_window_queue WHERE event_id=? AND state='queued'")
        .bind(event).fetch_optional(&mut *tx).await.map_err(db)?
    else {
        return Ok(());
    };
    let (retry, digest) = retry_of(
        row.get("request_key"),
        event,
        row.get("message_id"),
        row.get("input_request_key"),
    )?;
    sqlx::query("UPDATE execution_window_queue SET request_key=?,semantic_digest=? WHERE event_id=? AND state='queued'")
        .bind(&retry.request_key).bind(digest).bind(event)
        .execute(&mut *tx).await.map_err(db)?;
    Ok(())
}

/// An input's next attempt after the one under `last`, and its digest.
fn retry_of(
    last: Option<&str>,
    event: &str,
    message: &str,
    input_key: &str,
) -> Result<(ExecutionWindowRequest, String)> {
    let retry = ExecutionWindowRequest {
        request_key: next_key(last, event),
        input_message_id: MessageId(message.parse().map_err(db)?),
        input_event_id: EventId(event.parse().map_err(db)?),
        input_request_key: input_key.into(),
        expected_generation: 0,
        window_id: None,
        predecessor_window_id: None,
    };
    if !retry.is_valid() {
        return Err(RuntimeStoreError::InvalidInput);
    }
    let digest = crate::digest(&serde_json::to_string(&retry).map_err(db)?);
    Ok((retry, digest))
}

/// An input whose release cut just gave up its hold: the dispatcher may have
/// withdrawn its intent for being held, or it never had one (a note, a web
/// message). False when it may have run. The caller restores the order.
pub(crate) async fn requeue_unheld(tx: &mut SqliteConnection, event: &str) -> Result<bool> {
    sqlx::query("UPDATE execution_window_queue SET withdrawal='reconciliation_required' WHERE event_id=? AND state='withdrawn' AND withdrawal='input_unavailable'")
        .bind(event).execute(&mut *tx).await.map_err(db)?;
    Ok(requeue(tx, event).await?.is_some())
}

/// Its chat, or None when the input may have run, is held, or already has its window or
/// its place in the queue. The caller restores the order (`keep_order`).
async fn requeue(tx: &mut SqliteConnection, event: &str) -> Result<Option<String>> {
    let Some(row) = sqlx::query(&format!("SELECT i.conversation_id,i.message_id,m.owner_id,m.request_key AS input_key,q.position,q.request_key FROM reasoning_inbox i JOIN messages m ON m.id=i.message_id LEFT JOIN execution_window_queue q ON q.event_id=i.event_id WHERE i.event_id=? AND (i.state='queued' OR ({DEAD_CLAIM})) AND {WAITING} AND {NEVER_RAN}"))
        .bind(event)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
    else {
        return Ok(None);
    };
    unclaim(tx, event).await?;
    let (retry, digest) = retry_of(
        row.get("request_key"),
        event,
        row.get("message_id"),
        row.get("input_key"),
    )?;
    let conversation: String = row.get("conversation_id");
    if let Some(position) = row.get::<Option<i64>, _>("position") {
        let moved = sqlx::query("UPDATE execution_window_queue SET state='queued',window_id=NULL,withdrawal=NULL,request_key=?,semantic_digest=? WHERE position=? AND state!='queued'")
            .bind(&retry.request_key).bind(digest).bind(position)
            .execute(&mut *tx).await.map_err(db)?.rows_affected();
        if moved != 1 {
            return Err(RuntimeStoreError::Fenced);
        }
    } else {
        // The input was accepted long ago: a full queue is no reason to lose it.
        sqlx::query("INSERT INTO execution_window_queue(owner_id,conversation_id,request_key,semantic_digest,message_id,event_id,input_request_key,state,queued_at_ms) VALUES(?,?,?,?,?,?,?,'queued',?)")
            .bind(row.get::<String, _>("owner_id")).bind(&conversation).bind(&retry.request_key).bind(digest)
            .bind(row.get::<String, _>("message_id")).bind(event).bind(&retry.input_request_key).bind(now(tx).await?)
            .execute(&mut *tx).await.map_err(db)?;
    }
    Ok(Some(conversation))
}

/// Take back a dead claim. Its generation stays, so a late holder is fenced.
async fn unclaim(tx: &mut SqliteConnection, event: &str) -> Result<()> {
    sqlx::query(&format!("UPDATE reasoning_inbox AS i SET state='queued',claimant_session_id=NULL,claim_deadline_ms=NULL WHERE i.event_id=? AND {DEAD_CLAIM}"))
        .bind(event).execute(&mut *tx).await.map_err(db)?;
    Ok(())
}

/// Give the chat's queued inputs their places in arrival order, behind the
/// continuation of a turn a release cut. Only the chat's own places are
/// exchanged; no other chat gains or loses a turn.
pub(crate) async fn keep_order(tx: &mut SqliteConnection, conversation: &str) -> Result<()> {
    let rows: Vec<(i64, i64)> = sqlx::query_as("SELECT q.position,i.sequence FROM execution_window_queue q JOIN reasoning_inbox i ON i.event_id=q.event_id WHERE q.conversation_id=?1 AND q.state='queued'
 ORDER BY EXISTS(SELECT 1 FROM source_admission_fences f WHERE f.message_id=q.message_id
  AND (substr(q.input_request_key,1,length(?2))=?2 OR substr(q.input_request_key,1,length(?3))=?3)) DESC,i.sequence")
        .bind(conversation).bind(CONTINUATION_PREFIX).bind(crate::whatsapp_ingress::READMIT_REQUEST_PREFIX).fetch_all(&mut *tx).await.map_err(db)?;
    let mut places: Vec<i64> = rows.iter().map(|(place, _)| *place).collect();
    places.sort_unstable();
    let moves: Vec<(i64, i64)> = rows
        .iter()
        .map(|(place, _)| *place)
        .zip(places)
        .filter(|(from, to)| from != to)
        .collect();
    // Places are unique, so the rows step aside first.
    for (from, _) in &moves {
        sqlx::query("UPDATE execution_window_queue SET position=-position WHERE position=?")
            .bind(from)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
    }
    for (from, to) in &moves {
        sqlx::query("UPDATE execution_window_queue SET position=? WHERE position=?")
            .bind(to)
            .bind(-from)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
    }
    Ok(())
}

/// An accepted input without a window that the scan did not start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeftInput {
    pub conversation: String,
    pub event: String,
    /// `too_old`, or `may_have_run` when a turn of it began.
    pub cause: &'static str,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct WaitingInputs {
    /// Chat and event of every input that is back in line.
    pub requeued: Vec<(String, String)>,
    pub left: Vec<LeftInput>,
}

impl Store {
    /// Take back in line every accepted input that has neither a window nor a
    /// place in the queue while its chat has no window: left by an earlier
    /// release of Core, or by a sender that never asked for a window.
    pub async fn requeue_waiting_inputs_authenticated(
        &self,
        credential: &str,
    ) -> Result<WaitingInputs> {
        let mut read = self.pool.begin().await.map_err(db)?;
        let owner = browser_owner(self, &mut read, credential).await?;
        let clock = now(&mut read).await?;
        let rows: Vec<(String, String, i64, bool, bool)> = sqlx::query_as(&format!("SELECT c.id,i.event_id,CAST(round(unixepoch(e.occurred_at,'subsec')*1000) AS INTEGER) AS at,{NEVER_RAN},i.state='claimed'
 FROM conversations c CROSS JOIN reasoning_inbox i INDEXED BY inbox_lease ON i.conversation_id=c.id AND i.state IN ('queued','claimed')
 JOIN messages m ON m.id=i.message_id JOIN events e ON e.id=i.event_id
 LEFT JOIN execution_window_queue q ON q.event_id=i.event_id
 WHERE c.owner_id=? AND (i.state='queued' OR ({DEAD_CLAIM})) AND {WAITING}
 AND NOT EXISTS(SELECT 1 FROM restricted_threads t WHERE t.conversation_id=c.id AND t.enabled=1)
 AND NOT EXISTS(SELECT 1 FROM execution_windows w WHERE w.owner_id=c.owner_id AND w.conversation_id=c.id AND w.state!='closed')
 ORDER BY at,i.sequence"))
            .bind(owner.to_string()).fetch_all(&mut *read).await.map_err(db)?;
        read.commit().await.map_err(db)?;
        let mut found = WaitingInputs::default();
        let mut due = Vec::new();
        // Not started any more, but the owner must be able to retire it.
        let mut lapsed = Vec::new();
        for (conversation, event, at, startable, claimed) in rows {
            let cause = match clock - at {
                age if age < SCAN_GRACE_MS => continue,
                age if age > SCAN_MAX_AGE_MS => "too_old",
                _ if !startable => "may_have_run",
                _ => {
                    due.push((conversation, event));
                    continue;
                }
            };
            if claimed && startable {
                lapsed.push(event.clone());
            }
            found.left.push(LeftInput {
                conversation,
                event,
                cause,
            });
        }
        due.truncate(SCAN_LIMIT as usize);
        if due.is_empty() && lapsed.is_empty() {
            return Ok(found);
        }
        let mut tx = self.begin_writer().await?;
        browser_owner(self, &mut tx, credential).await?;
        for event in lapsed {
            unclaim(&mut tx, &event).await?;
        }
        for (conversation, event) in due {
            if requeue(&mut tx, &event).await?.is_some() {
                found.requeued.push((conversation, event));
            }
        }
        let chats: std::collections::BTreeSet<_> =
            found.requeued.iter().map(|(chat, _)| chat).collect();
        for chat in chats {
            keep_order(&mut tx, chat).await?;
        }
        tx.commit().await.map_err(db)?;
        Ok(found)
    }

    /// Failed openings of every queued input: how many, and when the last one
    /// ended. The dispatcher derives the next attempt from it, so the spacing
    /// survives a restart of Core.
    pub async fn window_open_retries_authenticated(
        &self,
        credential: &str,
    ) -> Result<std::collections::HashMap<EventId, (u32, i64)>> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let owner = browser_owner(self, &mut tx, credential).await?;
        let rows: Vec<(String, i64, i64)> = sqlx::query_as("SELECT q.event_id,count(*),max(o.reconciled_at_ms) FROM execution_window_queue q CROSS JOIN execution_window_open_failure_inputs f ON f.event_id=q.event_id JOIN execution_window_open_failures o ON o.id=f.failure_id WHERE q.owner_id=? AND q.state='queued' GROUP BY q.event_id")
            .bind(owner.to_string()).fetch_all(&mut *tx).await.map_err(db)?;
        tx.commit().await.map_err(db)?;
        rows.into_iter()
            .map(|(event, count, at)| {
                Ok((
                    EventId(event.parse().map_err(db)?),
                    (u32::try_from(count).unwrap_or(u32::MAX), at),
                ))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_retry_key_counts_on_and_keeps_the_kind_core_issued() {
        let event = "3f0c1e5e-0000-4000-8000-000000000001";
        let other = format!("window-retry:{event}:retry1");
        for (last, next) in [
            (None, other.clone()),
            (Some("peer-note-window-x-1"), other.clone()),
            (Some("window:a:retry7"), other.clone()),
            (Some(other.as_str()), format!("window-retry:{event}:retry2")),
            (Some("timer-window:e"), "timer-window:e:retry1".into()),
            (
                Some("timer-window:e:retry9"),
                "timer-window:e:retry10".into(),
            ),
            (
                Some("whatsapp-ingress:d:window:retry3"),
                "whatsapp-ingress:d:window:retry4".into(),
            ),
        ] {
            assert_eq!(next_key(last, event), next, "{last:?}");
        }
    }
}
