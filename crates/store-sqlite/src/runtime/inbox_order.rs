//! Which queued input the canonical Deep lineage takes next.
//!
//! Inputs run in arrival order, with one exception: while a message of the
//! owner waits, inputs nobody typed (`AUTOMATIC`: a timer occurrence, a note
//! of another agent, a step the task ledger schedules) let it pass. They stay
//! queued and run after it, in their own order. The owner's messages, group
//! members' messages, thread asks, steering and automatic results keep their
//! order among themselves.
//!
//! A result fenced to a run ends with the next foreign turn on that session
//! (`source_binding_is_current`). So a result of a run that itself passed an
//! automatic input passes that input too: the owner's request is finished
//! before the timer starts.
//!
//! The input that opened the window never lets anything pass. A window has no
//! canonical close without a turn of its own first input.
use super::*;

/// SQL: inbox row `i` is an automatic input that lets the owner pass.
/// Binds the window ID (or NULL) once.
const AUTOMATIC: &str = "((EXISTS(SELECT 1 FROM dormant_timer_inputs t WHERE t.event_id=i.event_id) OR EXISTS(SELECT 1 FROM ledger_system_continuations l WHERE l.message_id=i.message_id) OR EXISTS(SELECT 1 FROM message_authors a WHERE a.message_id=i.message_id AND a.author='v1_agent')) AND NOT EXISTS(SELECT 1 FROM source_admission_fences f WHERE f.message_id=i.message_id) AND NOT EXISTS(SELECT 1 FROM thread_asks q WHERE q.input_event_id=i.event_id OR q.reply_event_id=i.event_id) AND NOT EXISTS(SELECT 1 FROM execution_windows o WHERE o.id=? AND o.input_event_id=i.event_id))";

/// SQL: inbox row `i` is a message the owner typed.
const OWNER: &str = "(EXISTS(SELECT 1 FROM message_authors a WHERE a.message_id=i.message_id AND a.author='owner') AND NOT EXISTS(SELECT 1 FROM dormant_timer_inputs t WHERE t.event_id=i.event_id))";

/// SQL: the inputs the canonical lineage may take now. Binds the
/// conversation, the window twice and, with `slots`, the claimant.
fn claimable(slots: bool) -> String {
    let skip = if slots {
        format!(
            " AND NOT {}",
            crate::production_runtime::parallel_deep::claimed_by_other_slot("i")
        )
    } else {
        String::new()
    };
    format!("reasoning_inbox i WHERE i.conversation_id=? AND i.state IN ('queued','claimed') AND NOT EXISTS(SELECT 1 FROM ordinary_input_holds h WHERE h.event_id=i.event_id) AND (? IS NULL OR EXISTS(SELECT 1 FROM execution_window_inputs wi WHERE wi.window_id=? AND wi.event_id=i.event_id)){skip}")
}

fn first_sql(slots: bool) -> String {
    format!(
        "SELECT i.sequence,i.state FROM {} ORDER BY i.sequence LIMIT 1",
        claimable(slots)
    )
}

/// The claimed input, else the first one that is not automatic.
fn passing_sql(slots: bool) -> String {
    format!(
        "SELECT i.sequence,i.state,{OWNER} AS owner,(SELECT s.scope_sequence FROM source_admission_fences f JOIN production_runs s ON s.id=f.source_run_id WHERE f.message_id=i.message_id) AS source FROM {} AND (i.state='claimed' OR NOT {AUTOMATIC}) ORDER BY i.state='claimed' DESC,i.sequence LIMIT 1",
        claimable(slots)
    )
}

fn owner_waits_sql(slots: bool) -> String {
    format!(
        "SELECT EXISTS(SELECT 1 FROM {} AND {OWNER})",
        claimable(slots)
    )
}

fn automatic_sql() -> String {
    format!("SELECT {AUTOMATIC} FROM reasoning_inbox i WHERE i.conversation_id=? AND i.sequence=?")
}

fn earlier_sql(slots: bool) -> String {
    format!(
        "SELECT EXISTS(SELECT 1 FROM {} AND i.sequence<? AND NOT {AUTOMATIC})",
        claimable(slots)
    )
}

/// One reader of a conversation's queue, for one claimant.
pub(crate) struct Queue<'a> {
    pub conversation: &'a str,
    /// The current window; None outside window execution.
    pub window: Option<&'a str>,
    /// The reading session when a parallel slot exists: rows other slots
    /// claimed are theirs. None while there is no slot.
    pub slot_claimant: Option<&'a str>,
}

/// Binds what `claimable` needs, in its order.
macro_rules! bind_queue {
    ($query:expr, $queue:expr) => {{
        let query = $query
            .bind($queue.conversation)
            .bind($queue.window)
            .bind($queue.window);
        match $queue.slot_claimant {
            Some(claimant) => query.bind(claimant),
            None => query,
        }
    }};
}

impl Queue<'_> {
    /// Sequence of the input to take next.
    pub(crate) async fn next(&self, conn: &mut SqliteConnection) -> Result<Option<i64>> {
        let slots = self.slot_claimant.is_some();
        let sql = first_sql(slots);
        let Some(first) = bind_queue!(sqlx::query(&sql), self)
            .fetch_optional(&mut *conn)
            .await
            .map_err(db)?
        else {
            return Ok(None);
        };
        let first_sequence: i64 = first.get("sequence");
        if first.get::<&str, _>("state") == "claimed"
            || !self.automatic(conn, first_sequence).await?
        {
            return Ok(Some(first_sequence));
        }
        let sql = passing_sql(slots);
        let Some(row) = bind_queue!(sqlx::query(&sql), self)
            .bind(self.window)
            .fetch_optional(&mut *conn)
            .await
            .map_err(db)?
        else {
            return Ok(Some(first_sequence));
        };
        let passes = row.get::<&str, _>("state") == "claimed"
            || row.get::<bool, _>("owner")
            || row
                .get::<Option<i64>, _>("source")
                .is_some_and(|source| source > first_sequence)
            || self.owner_waits(conn).await?;
        Ok(Some(if passes {
            row.get("sequence")
        } else {
            first_sequence
        }))
    }

    /// Whether the claimed input at `sequence` kept its order: nothing is
    /// ahead of it, or it is not automatic and only automatic inputs are.
    pub(crate) async fn in_order(
        &self,
        conn: &mut SqliteConnection,
        sequence: i64,
    ) -> Result<bool> {
        let slots = self.slot_claimant.is_some();
        let sql = first_sql(slots);
        let first: Option<i64> = bind_queue!(sqlx::query(&sql), self)
            .fetch_optional(&mut *conn)
            .await
            .map_err(db)?
            .map(|row| row.get("sequence"));
        if first == Some(sequence) {
            return Ok(true);
        }
        if first.is_none_or(|first| first > sequence) || self.automatic(conn, sequence).await? {
            return Ok(false);
        }
        let sql = earlier_sql(slots);
        let earlier: bool = bind_queue!(sqlx::query_scalar(&sql), self)
            .bind(sequence)
            .bind(self.window)
            .fetch_one(&mut *conn)
            .await
            .map_err(db)?;
        Ok(!earlier)
    }

    async fn automatic(&self, conn: &mut SqliteConnection, sequence: i64) -> Result<bool> {
        sqlx::query_scalar(&automatic_sql())
            .bind(self.window)
            .bind(self.conversation)
            .bind(sequence)
            .fetch_one(conn)
            .await
            .map_err(db)
    }

    async fn owner_waits(&self, conn: &mut SqliteConnection) -> Result<bool> {
        let sql = owner_waits_sql(self.slot_claimant.is_some());
        bind_queue!(sqlx::query_scalar(&sql), self)
            .fetch_one(conn)
            .await
            .map_err(db)
    }
}

#[cfg(test)]
#[tokio::test]
async fn the_queue_reads_active_rows_and_checks_holds_by_event() {
    use crate::query_plan_tests::{assert_indexed, HOLD_LOOKUPS};
    let searches = [
        &["reasoning_inbox_active_sequence (conversation_id=?)"][..],
        HOLD_LOOKUPS,
    ]
    .concat();
    for slots in [false, true] {
        let binds = 3 + usize::from(slots);
        assert_indexed(&first_sql(slots), binds, &searches).await;
        assert_indexed(&passing_sql(slots), binds + 1, HOLD_LOOKUPS).await;
        assert_indexed(&owner_waits_sql(slots), binds, HOLD_LOOKUPS).await;
        assert_indexed(&earlier_sql(slots), binds + 2, HOLD_LOOKUPS).await;
    }
    assert_indexed(&automatic_sql(), 3, &[]).await;
}
