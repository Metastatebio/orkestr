//! Continue a Deep turn that a release cut, once.

// The WhatsApp egress recovery continues the cut turn of a message Core took in from WhatsApp
// (`continue_after_deadline`). Nobody sends a timer occurrence, a host result, another agent's
// or an operator's note, a task ledger step or a web message again, so Core continues those
// turns itself, in the same native session.
//
// The server decides which cut is the update's and presents the grant of its Root record. The
// continuation is a system input with a source fence to the cut run and Core's own
// `source-continuation:` window intent. Three things make it exactly one per cut run: its
// request key names the run, the fence admits one continuation after the cut
// (`source_binding_released_once`), and a later turn of its own ends the right to it.
//
// It repeats the request of the cut turn under a note (`NOTE`): nobody can prove whether the
// provider had read the request when the turn was cut.
//
// It never continues what the owner stopped: a later Stop of the owner, a retired input, or a
// timer that is no longer enabled.
use super::cut_release::{occurred_ms, release_stop};
use super::*;
use crate::timers::{agent::AGENT_CANCEL_KEY, input::owner_stopped_after};
use crate::whatsapp_ingress::{INGRESS_REQUEST_PREFIX, READMIT_REQUEST_PREFIX};
use orkestr_v2_application::StoreError;
use orkestr_v2_contracts::{ConversationId, MessageId, MessageInput};

/// `timer:release-continue:<message of the first turn>:<cut run>`. An older Core reads it as a
/// timer's key too, so after a rollback it is no message of the owner.
pub(crate) const CONTINUATION_PREFIX: &str = "timer:release-continue:";

/// SQL: the message whose turn the continuation `{run}.message_id` takes on, else NULL. Core
/// admits a continuation itself, so one with a recorded request source is somebody else's.
/// Every view reports the run under that message: its watch, answer and footer stay one.
pub(crate) fn first_message(run: &str) -> String {
    format!(
        "(SELECT substr(x.request_key,{from},36) FROM messages x WHERE x.id={run}.message_id
  AND substr(x.request_key,1,{len})='{CONTINUATION_PREFIX}'
  AND NOT EXISTS(SELECT 1 FROM message_request_sources xs WHERE xs.message_id=x.id))",
        from = CONTINUATION_PREFIX.len() + 1,
        len = CONTINUATION_PREFIX.len(),
    )
}

/// SQL: the messages of owner `?1` in conversation `?2` that carry the turn of message `?3`:
/// itself and its continuations.
pub(crate) const CARRIERS_SQL: &str = "SELECT x.id FROM messages x WHERE x.owner_id=?1 AND x.conversation_id=?2
  AND (x.id=?3 OR (x.request_key>='timer:release-continue:'||?3||':' AND x.request_key<'timer:release-continue:'||?3||';'
   AND NOT EXISTS(SELECT 1 FROM message_request_sources xs WHERE xs.message_id=x.id)))";

const NOTE: &str = "[Automatic message from the system, not from the owner: an Orkestr update \
stopped your turn for the request below. Continue it from where it stopped, or start it now if \
you have not seen it yet. Do not repeat a step that is already done; check first if you are not \
sure. This repetition approves nothing.]\n\n";
const ADDED: &str =
    "[The owner added this while you worked on the task below, and you answered it:]";
const TASK: &str = "[The task:]";
/// Stands for the end of a request that would not fit under the note.
const CUT_SHORT: &str = "\n[The end of the request is left out here; read the original message.]";
/// Longest accepted input (`source::validation`).
const MAX_BYTES: usize = 32_768;

/// Longer than any release needs from the cut to the new Core's last attempt.
const AWAITED_MS: i64 = 30 * 60 * 1000;

/// What became of one attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CutTurn {
    /// Its continuation is queued.
    Continued(MessageId),
    /// A later turn or an earlier continuation has the session, or the owner
    /// stopped it: there is nothing to continue.
    Over,
    /// Not possible yet (the run has not ended), or not done yet by the WhatsApp recovery.
    NotYet,
}

/// SQL: the firing `i` of the timer `t` was revoked by its own turn only: the timer's last
/// control is the cancel that turn made ("done, stop checking"). It ends every later firing, but
/// the turn that made it finishes. A cancel by the owner or by another turn is no such cancel.
/// One receipt by its primary key (`record_own_cancel`): every renewal of the turn asks this.
const CANCELLED_BY_OWN_TURN: &str = "(t.state='disabled' AND t.generation=i.generation+1
     AND EXISTS(SELECT 1 FROM ledger_command_receipts own WHERE own.owner_id=t.owner_id
      AND own.scope='timer-control:'||t.namespace AND own.command_id='own-cancel:'||t.generation
      AND own.receipt=json_quote(i.message_id)))";

/// Whether the hold of the input with event `?1` is nothing but such a cancel.
static OWN_CANCEL_SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    format!(
        "SELECT NOT EXISTS(SELECT 1 FROM production_held_inputs WHERE event_id=?1)
  AND NOT EXISTS(SELECT 1 FROM owner_input_retirements WHERE event_id=?1)
  AND EXISTS(SELECT 1 FROM dormant_timer_inputs i JOIN dormant_timers t ON t.owner_id=i.owner_id AND t.namespace=i.namespace
   WHERE i.event_id=?1 AND {CANCELLED_BY_OWN_TURN})"
    )
});

/// `run` has just cancelled the timer `namespace`: keep that fact if one of the timer's firings,
/// or a continuation of its turn, started the run.
pub(crate) async fn record_own_cancel(
    tx: &mut SqliteConnection,
    owner: &OwnerId,
    namespace: &str,
    run: &str,
    request_key: &str,
) -> sqlx::Result<()> {
    sqlx::query(&format!(
        "INSERT INTO ledger_command_receipts(owner_id,scope,command_id,kind,digest,receipt,created_ms)
         SELECT k.owner_id,'timer-control:'||k.namespace,'own-cancel:'||k.generation,'timer.own_cancel',
                k.semantic_digest,json_quote(i.message_id),CAST(unixepoch('subsec')*1000 AS INTEGER)
         FROM production_runs r JOIN dormant_timer_inputs i ON i.message_id=COALESCE({},r.message_id)
         JOIN dormant_timer_controls k ON k.owner_id=i.owner_id AND k.namespace=i.namespace AND k.request_key=?
         WHERE r.id=? AND r.owner_id=? AND i.owner_id=r.owner_id AND i.namespace=?",
        first_message("r")
    ))
    .bind(format!("{AGENT_CANCEL_KEY}{request_key}"))
    .bind(run)
    .bind(owner.to_string())
    .bind(namespace)
    .execute(tx)
    .await
    .map(drop)
}

/// Whether the run of input `event` may not go on: its input is held, and not merely because
/// this very turn cancelled the timer that started it. The turn that takes on a cut one has an
/// input of its own; the hold of the firing it continues counts for it as well.
pub(in crate::production_runtime) async fn run_held(
    conn: &mut SqliteConnection,
    event: &str,
) -> Result<bool> {
    let held: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM ordinary_input_holds WHERE event_id=?)")
            .bind(event)
            .fetch_one(&mut *conn)
            .await
            .map_err(db)?;
    if !held {
        let message: Option<String> =
            sqlx::query_scalar("SELECT message_id FROM events WHERE id=?")
                .bind(event)
                .fetch_optional(&mut *conn)
                .await
                .map_err(db)?
                .flatten();
        let Some(message) = message else {
            return Ok(false);
        };
        let message = MessageId(message.parse().map_err(db)?);
        return continues_revoked_firing(conn, &message).await.map_err(db);
    }
    let own: bool = sqlx::query_scalar(&OWN_CANCEL_SQL)
        .bind(event)
        .fetch_one(conn)
        .await
        .map_err(db)?;
    Ok(!own)
}

/// SQL: message `{message}` is a timer's firing that was cancelled, or whose timer the owner
/// turned off or changed since (the rule of `ordinary_input_holds`), other than by its own turn.
pub(super) fn revoked_firing(message: &str) -> String {
    format!(
        "EXISTS(SELECT 1 FROM dormant_timer_inputs i JOIN dormant_timer_claims c ON c.claim_id=i.claim_id
    JOIN dormant_timers t ON t.owner_id=i.owner_id AND t.namespace=i.namespace
    WHERE i.message_id={message} AND (c.cancelled=1 OR c.generation!=i.generation OR t.generation!=i.generation
     OR t.state NOT IN ('enabled','exhausted')) AND NOT {CANCELLED_BY_OWN_TURN})"
    )
}

/// Whether `message` continues the turn of a firing that may not run any more.
pub(crate) async fn continues_revoked_firing(
    tx: &mut SqliteConnection,
    message: &MessageId,
) -> sqlx::Result<bool> {
    // Every admission asks this. Only a continuation needs the timer's rows.
    let key: Option<String> = sqlx::query_scalar("SELECT request_key FROM messages WHERE id=?")
        .bind(message.to_string())
        .fetch_optional(&mut *tx)
        .await?;
    if !key.is_some_and(|key| key.starts_with(CONTINUATION_PREFIX)) {
        return Ok(false);
    }
    sqlx::query_scalar(&format!(
        "SELECT EXISTS(SELECT 1 FROM (SELECT ? AS message_id) own WHERE {})",
        revoked_firing(&first_message("own"))
    ))
    .bind(message.to_string())
    .fetch_one(tx)
    .await
}

/// The turns a release cut. `recovery`: the WhatsApp recovery continues it, else Core does.
/// `?1`: a run, or NULL for all.
fn turns_sql() -> String {
    format!(
        "SELECT cut.id AS event_id,r.id AS run_id,r.owner_id,r.conversation_id,{cut} AS cut_ms,m.id AS message_id,m.request_key,r.state,
  (substr(m.request_key,1,{ingress})='{INGRESS_REQUEST_PREFIX}' OR substr(m.request_key,1,{readmit})='{READMIT_REQUEST_PREFIX}') AS recovery
 FROM production_cancellations sc
 JOIN production_runs r ON r.id=sc.run_id
 JOIN events cut ON cut.id=sc.event_id
 JOIN messages m ON m.id=r.message_id AND m.owner_id=r.owner_id AND m.conversation_id=r.conversation_id
 WHERE {release} AND sc.request_key NOT GLOB 'forced-release*' AND (?1 IS NULL OR r.id=?1)
  AND r.role='deep' AND r.deep_slot=0
  AND NOT EXISTS(SELECT 1 FROM owner_input_retirements x WHERE x.message_id=m.id)
  AND NOT {stopped}
  AND NOT {revoked}",
        revoked = revoked_firing(&format!("COALESCE({},m.id)", first_message("r"))),
        cut = occurred_ms("cut"),
        release = release_stop("sc"),
        ingress = INGRESS_REQUEST_PREFIX.len(),
        readmit = READMIT_REQUEST_PREFIX.len(),
        stopped = owner_stopped_after("r.owner_id", "r.conversation_id", "m.sequence"),
    )
}

impl Store {
    /// Turns cut by a guarded `release-…` Stop in `[since_ms, before_ms)`
    /// that have to go on, newest first. Read only.
    pub async fn cut_turn_candidates(
        &self,
        since_ms: Option<i64>,
        before_ms: i64,
        limit: u32,
    ) -> Result<Vec<cut_release::CutCandidate>> {
        if self.authority.is_some() {
            return Err(RuntimeStoreError::Unauthorized);
        }
        let rows = sqlx::query(&format!(
            "SELECT * FROM ({}) WHERE cut_ms<?2 AND (?3 IS NULL OR cut_ms>=?3) ORDER BY cut_ms DESC LIMIT ?4",
            turns_sql()
        ))
        .bind(None::<String>)
        .bind(before_ms)
        .bind(since_ms)
        .bind(i64::from(limit.clamp(1, 500)))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(rows
            .iter()
            .map(|row| cut_release::CutCandidate {
                boundary_event_id: row.get("event_id"),
                conversation_id: row.get("conversation_id"),
                run_id: row.get("run_id"),
                forced: false,
                cut_ms: row.get("cut_ms"),
            })
            .collect())
    }

    /// Admit the one continuation of the cut turn `grant` names, with its
    /// window intent, in one transaction, once that turn has ended. The turn of
    /// a WhatsApp message is `NotYet` until its recovery has continued it.
    pub async fn continue_cut_turn(
        &self,
        grant: &crate::source_context::ReleasedContinuation,
    ) -> Result<CutTurn> {
        if self.authority.is_some() {
            return Err(RuntimeStoreError::Unauthorized);
        }
        let run = &grant.source_run_id;
        let mut tx = self.begin_writer().await?;
        let Some(row) = sqlx::query(&turns_sql())
            .bind(run.to_string())
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?
        else {
            return Ok(CutTurn::Over);
        };
        let state: String = row.get("state");
        if state == "cancel_requested" {
            // Admitted now, its fence would name the turn that still runs.
            return Ok(CutTurn::NotYet);
        }
        if row.get("recovery") {
            let settled = over(&mut tx, &run.to_string()).await?
                || self.recovery_decided(&mut tx, &row).await?;
            return Ok(if settled {
                CutTurn::Over
            } else {
                CutTurn::NotYet
            });
        }
        self.admit_continuation(tx, &row, grant, NOTE).await
    }

    /// Admit the continuation of the ended turn in `row` under `note`, with its window intent.
    pub(super) async fn admit_continuation(
        &self,
        mut tx: sqlx::Transaction<'_, sqlx::Sqlite>,
        row: &sqlx::sqlite::SqliteRow,
        grant: &crate::source_context::ReleasedContinuation,
        note: &str,
    ) -> Result<CutTurn> {
        let run = &grant.source_run_id;
        let owner = OwnerId(row.get::<String, _>("owner_id").parse().map_err(db)?);
        let conversation = ConversationId(
            row.get::<String, _>("conversation_id")
                .parse()
                .map_err(db)?,
        );
        let key: String = row.get("request_key");
        let first = key
            .strip_prefix(CONTINUATION_PREFIX)
            .and_then(|rest| rest.get(..36))
            .map_or_else(|| row.get("message_id"), str::to_owned);
        let input = MessageInput {
            client_message_id: format!("{CONTINUATION_PREFIX}{first}:{run}"),
            text: under_note(note, &request_of(&mut tx, run).await?),
        };
        let admitted = crate::intake::admit_with_request_source_in(
            &mut tx,
            &owner,
            &conversation,
            &input,
            None,
            Some(grant.provider_generation),
            Some(run),
            None,
            None,
            Some(grant),
            false,
            crate::intake::IntakeRoute::Internal,
            None,
        )
        .await;
        let receipt = match admitted {
            // Dropping the transaction leaves nothing behind.
            Err(StoreError::SourceSuperseded) => {
                return Ok(if over(&mut tx, &run.to_string()).await? {
                    CutTurn::Over
                } else {
                    CutTurn::NotYet
                });
            }
            Err(StoreError::ProviderGenerationMismatch) => return Ok(CutTurn::Over),
            Err(_) => return Err(RuntimeStoreError::Unavailable),
            Ok(admission) if admission.duplicate => return Ok(CutTurn::Over),
            Ok(admission) => admission.receipt,
        };
        match crate::source_continuation::enqueue(&mut tx, &owner, &conversation, &input, &receipt)
            .await
        {
            Ok(()) => {}
            Err(StoreError::Conflict) => return Ok(CutTurn::NotYet),
            Err(_) => return Err(RuntimeStoreError::Unavailable),
        }
        self.commit_inbox(tx, &conversation).await.map_err(db)?;
        Ok(CutTurn::Continued(receipt.message_id))
    }

    /// Whether nothing is left to continue of the cut turn `run`: it was
    /// continued, a later turn has its session, or the owner stopped it.
    pub async fn cut_turn_over(&self, run: &orkestr_v2_contracts::RunId) -> Result<bool> {
        if self.authority.is_some() {
            return Err(RuntimeStoreError::Unauthorized);
        }
        let mut tx = self.pool.begin().await.map_err(db)?;
        let Some(row) = sqlx::query(&turns_sql())
            .bind(run.to_string())
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?
        else {
            return Ok(true);
        };
        Ok(over(&mut tx, &run.to_string()).await?
            || (row.get("recovery") && self.recovery_decided(&mut tx, &row).await?))
    }

    /// Whether the WhatsApp recovery has decided about the cut turn in `row` since it ended: it
    /// sent the message again, or closed it without a continuation.
    async fn recovery_decided(
        &self,
        tx: &mut SqliteConnection,
        row: &sqlx::sqlite::SqliteRow,
    ) -> Result<bool> {
        let (conversation, message): (String, String) =
            (row.get("conversation_id"), row.get("message_id"));
        let key: String = row.get("request_key");
        let first = key
            .strip_prefix(READMIT_REQUEST_PREFIX)
            .and_then(|rest| rest.get(..36))
            .unwrap_or(&message);
        let again: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM messages n JOIN messages m ON m.id=?1 AND n.owner_id=m.owner_id AND n.conversation_id=m.conversation_id AND n.sequence>m.sequence
   WHERE n.request_key>=?2 AND n.request_key<?3)")
            .bind(&message)
            .bind(format!("{READMIT_REQUEST_PREFIX}{first}:"))
            .bind(format!("{READMIT_REQUEST_PREFIX}{first};"))
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
        if again {
            return Ok(true);
        }
        let ended: Option<i64> = sqlx::query_scalar(&format!(
            "SELECT max({}) FROM production_terminal_evidence t JOIN events e ON e.id=t.event_id WHERE t.run_id=?",
            occurred_ms("e")
        ))
        .bind(row.get::<String, _>("run_id"))
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        Ok(ended.is_some_and(|at| self.changes.recovery_closed(&conversation, first, at)))
    }

    /// A whole pass of the WhatsApp recovery over `conversation`, begun at `at_ms`, left the
    /// messages `open`: it is done with every other one.
    pub fn note_whatsapp_recovery(
        &self,
        conversation: &ConversationId,
        at_ms: i64,
        open: Vec<String>,
    ) {
        self.changes
            .note_recovery_open(conversation.to_string(), at_ms, open);
    }
}

/// The request of the cut turn `run` as its provider would have read it.
async fn request_of(
    tx: &mut SqliteConnection,
    run: &orkestr_v2_contracts::RunId,
) -> Result<String> {
    let row = sqlx::query("SELECT r.*,m.text AS message_text FROM production_runs r JOIN messages m ON m.id=r.message_id WHERE r.id=?")
        .bind(run.to_string())
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
    // What the owner added while the turn worked is not part of its task, and the
    // task is not the owner's: the text says which words are whose.
    let added: Vec<String> = sqlx::query_scalar("SELECT m.text FROM production_runs r
          JOIN production_steering s ON s.owner_id=r.owner_id AND s.conversation_id=r.conversation_id AND s.run_id=r.id
          JOIN reasoning_inbox i ON i.event_id=s.event_id AND i.admitted_run_id=r.id
          JOIN messages m ON m.id=i.message_id
         WHERE r.id=? AND i.state='consumed' AND s.written_bytes>0
          AND NOT EXISTS(SELECT 1 FROM message_authors a WHERE a.message_id=r.message_id AND a.author='owner')
         ORDER BY i.sequence")
        .bind(run.to_string())
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
    if !added.is_empty() {
        let task: String = match continuation_groups::text(tx, &row, &[]).await? {
            Some(results) => results,
            None => row.get("message_text"),
        };
        // First: the end of a long request is cut off (`under_note`).
        return Ok(format!(
            "{ADDED}\n\n{}\n\n{TASK}\n\n{task}",
            added.join("\n\n")
        ));
    }
    // The turn may have taken several inputs at once.
    Ok(match continuation_groups::text(tx, &row, &[]).await? {
        Some(results) => results,
        None => match deep_groups::text(tx, &row, &[]).await? {
            Some(grouped) => grouped,
            None => row.get("message_text"),
        },
    })
}

/// `request` under one note, also when it is a continuation itself.
fn under_note(note: &str, request: &str) -> String {
    use super::broken_turn::{NOTE as BROKEN, UNREAD_NOTE};
    let request = [NOTE, BROKEN, UNREAD_NOTE]
        .iter()
        .find_map(|earlier| request.strip_prefix(earlier))
        .unwrap_or(request);
    if note.len() + request.len() <= MAX_BYTES {
        return format!("{note}{request}");
    }
    let mut end = MAX_BYTES - note.len() - CUT_SHORT.len();
    while !request.is_char_boundary(end) {
        end -= 1;
    }
    format!("{note}{}{CUT_SHORT}", &request[..end])
}

/// Whether an input admitted after the cut already continues `run`, or a turn that started later (a
/// timer can run after a newer message, so its input may be the older one) and neither
/// answers its question nor was held by its cut has the session.
pub(super) async fn over(tx: &mut SqliteConnection, run: &str) -> Result<bool> {
    let answer = crate::ledger::fence::answer("f.message_id");
    sqlx::query_scalar(&format!("SELECT EXISTS(SELECT 1 FROM source_admission_fences f JOIN messages m ON m.id=f.message_id WHERE f.source_run_id=?1 AND NOT {answer}
   AND m.sequence>COALESCE((SELECT max(e.sequence) FROM production_terminal_evidence t JOIN events e ON e.id=t.event_id WHERE t.run_id=?1),9223372036854775807))
 OR EXISTS(SELECT 1 FROM production_runs r JOIN production_runs n ON n.owner_id=r.owner_id AND n.conversation_id=r.conversation_id AND n.role='deep' AND n.deep_slot=0 AND n.rowid>r.rowid
   WHERE r.id=?1 AND n.scope_sequence>COALESCE((SELECT b.through_scope_sequence FROM production_stop_boundaries b WHERE b.run_id=r.id),-1)
    AND NOT EXISTS(SELECT 1 FROM source_admission_fences f WHERE f.message_id=n.message_id AND f.source_run_id=r.id))"))
        .bind(run)
        .fetch_one(tx)
        .await
        .map_err(db)
}

/// Whether Core still takes on the turn of one of `runs`, cut in the last half hour: its watch
/// waits for the continuation.
pub(crate) async fn awaited(tx: &mut SqliteConnection, runs: &[String]) -> Result<bool> {
    for run in runs {
        let recent: bool = sqlx::query_scalar(&format!(
            "SELECT EXISTS(SELECT 1 FROM ({}) WHERE cut_ms>?2 AND NOT recovery)",
            turns_sql()
        ))
        .bind(run)
        .bind(crate::conversation_resources::now_ms() - AWAITED_MS)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        if recent && !over(&mut *tx, run).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
#[path = "cut_turn_tests.rs"]
mod tests;
