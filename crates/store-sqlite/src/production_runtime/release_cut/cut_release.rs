//! Release the queue holds of a release cut, once, in order.

// The release train, and an operator, stop a busy Deep run through the guarded Stop route in
// Hold mode. Its Stop boundary holds every input queued at the cut (`production_held_inputs`,
// cancellation.rs). Only an owner Stop is meant to keep inputs; a system cut must release
// them.
//
// Which cut: Core only lists the candidates, cuts made by a guarded Stop whose key is the
// release train's (`release-...`) or an operator's forced release (`forced-release...`)
// ([`Store::cut_release_candidates`]). The server decides which of them is the update's cut:
// for `release-...` a Root record of that exact run must exist, and either it names the
// source this process runs or the cut falls in the deploy drain the cut was made under
// (apps/server `cut_release`). Deadline, budget, shutdown, runtime and operator (`lead-...`)
// cuts are never candidates: their holds stay.
//
// How ([`Store::release_cut_holds`], one accepted cut per call): the cut's held inputs, in
// queue order.
//
// - A retired input never runs and is never released (the adapter retires one it carries into
//   the cut turn's continuation). A host tool result stays held for the Deep dispatch of the
//   next post-cut input on the same native session. Other automatic results and external
//   content stay held. These inputs do not block the rest.
// - People: the owner, group participants and local agents, and timer occurrences (a revoked
//   timer stays held by its own rule). A task ledger system continuation is released like a
//   timer occurrence: the timer supervisor admitted it with the same standing authority, and
//   nothing else would ever run it again (its ledger continuation stays `queued`).
// - The cut turn goes on first: while the server still expects its continuation, or that
//   continuation waits for its own turn, nothing is released. The inputs stay held and are
//   reported as parked, so the dispatcher leaves their intents queued.
// - An input another explicit Stop (the owner's, an operator's) covers ends the pass: the
//   owner's Stop keeps holding.
// - Every input that never started is released, whoever sent it: a message, a note between
//   chats or a timer occurrence, however late. Its window intent is still queued; or it was
//   withdrawn, and goes back in line once under its own key if Core queued it itself
//   (`RESTORABLE_KEYS`); or its windows ended before its turn, or nobody ever queued it (the
//   sender asked for the window itself), and Core queues it now (`requeue_unheld`). On 2026-12-25 ten notes of the last kind were retired instead. A
//   task ledger answer whose continuation the observer already held is queued again for that,
//   once (`ledger::rebind::queue_for_cut_release`, `continuation.rebound`). An input
//   that cannot be released (it may have run, or its source refuses it) stays held and is tried
//   again; it holds nobody else back. One a dead process had claimed is waited for until its
//   claim runs out.
// - One accepted more than 24 hours ago does not start any more (`TOO_OLD`, one alert), and
//   of several waiting firings of one timer only the newest runs (`OUTDATED`). Both are
//   retired at once and the later inputs follow.
// - A WhatsApp message of Core's intake is never retired here: the egress recovery retires it
//   in the transaction that writes its notice (`retired_inputs::close_cut_input`), so the
//   chat always learns that it must send it again.
//
// A released hold is deleted in the same savepoint as the intent restore, so each input is
// released exactly once. Nothing here launches anything: the existing dispatcher admits the
// released inputs in FIFO order and repeats every source predicate. A Deep turn that answers
// such an input after a newer message was already answered says so (`cut_release_note`).
// While an accepted cut still holds such inputs ([`holds_pending`]), the timer supervisor
// admits no task ledger system continuation of its conversation (`ledger_system.rs`): it
// would overtake them and count as the resume.

#[path = "cut_release/held.rs"]
mod held;
#[path = "cut_release/host_results.rs"]
pub(crate) mod host_results;
use super::retired_inputs::InputRetirement;
use super::*;
use crate::change_feed::CutReleaseMark;
use crate::ledger::cut_pass::passed_over_at_cut;
pub(super) use held::holds_pending;
use held::{plan, read_held, Held};
use orkestr_v2_contracts::ConversationId;
use std::collections::HashSet;

/// How long the server keeps working on a cut after its record expires or a
/// forced release is accepted. Also bounds notice suppression by a held cut.
pub const CUT_RELEASE_SLACK_MS: i64 = 6 * 60 * 60 * 1000;

/// The Stop on the `production_cancellations` row aliased `{c}` was the
/// release train's or an operator's forced release, through the guarded route
/// (a key alone, without the guard, can be any runtime Stop).
pub(crate) fn release_stop(c: &str) -> String {
    format!("({c}.request_revision IS NOT NULL AND ({c}.request_key GLOB 'release-*' OR {c}.request_key GLOB 'forced-release*'))")
}

/// Another guarded Stop that is not a release cut: the owner's, an
/// operator's, or any other explicit Stop. It keeps holding what it covers.
fn explicit_stop(c: &str) -> String {
    format!("({c}.request_revision IS NOT NULL AND NOT ({c}.request_key GLOB 'release-*' OR {c}.request_key GLOB 'forced-release*'))")
}

/// Unix ms of an `events` row's `occurred_at`, aliased `{e}`.
pub(crate) fn occurred_ms(e: &str) -> String {
    format!("CAST(ROUND(unixepoch({e}.occurred_at,'subsec')*1000) AS INTEGER)")
}

/// A person's input (`m` messages, `a` message_authors, `s`
/// message_request_sources): the owner (also unattributed from the owner's
/// browser), a group participant or a local agent. Not an automatic result or
/// external content. What the owner sent to a running turn in the app has
/// neither author nor source; its steering record says where it came from.
pub(crate) const PERSON_INPUT: &str =
    "(COALESCE(a.author,s.session_kind,'') IN ('owner','v1_owner','browser','member','v1_agent')
   OR EXISTS(SELECT 1 FROM production_steering st WHERE st.message_id=m.id AND substr(st.browser_token_hash,1,11)!='core-queue:'))";

/// A cut Core may release, for the server to accept or not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CutCandidate {
    pub boundary_event_id: String,
    pub conversation_id: String,
    pub run_id: String,
    /// `forced-release…` (no Root record exists for it), else `release-…`.
    pub forced: bool,
    /// When the Stop was made (unix ms).
    pub cut_ms: i64,
}

/// One input of a cut, for the operator log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleasedHold {
    pub conversation_id: String,
    pub message_id: String,
    pub event_id: String,
    pub boundary_event_id: String,
    /// Its withdrawn Core-owned intent went back in line (else it was queued).
    pub restored_intent: bool,
    /// Specific reason given when a hold was passed over.
    pub disposition: Option<&'static str>,
}

/// What one pass over an accepted cut did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CutReleasePass {
    pub released: Vec<ReleasedHold>,
    /// Kept held for the cut turn's resume (event ids): the dispatcher leaves
    /// their intents queued instead of withdrawing them.
    pub parked: Vec<String>,
    /// Inputs whose intent restore Core refused (or the queue was full) in
    /// this pass (event ids).
    pub refused: Vec<String>,
    /// The first input a later explicit Stop holds; it ends the pass.
    pub blocked: Option<ReleasedHold>,
    /// Inputs the last pass passed over: they stay held and never run.
    pub skipped: Vec<ReleasedHold>,
    /// The cut's person and timer inputs still held after this pass that a
    /// later pass may release (retired, covered and passed-over ones aside).
    pub remaining: usize,
}

fn candidates_sql() -> String {
    let cut = occurred_ms("cut");
    format!(
        "SELECT b.event_id,b.conversation_id,b.run_id,sc.request_key GLOB 'forced-release*' AS forced,{cut} AS cut_ms
 FROM production_stop_boundaries b
 JOIN production_cancellations sc ON sc.event_id=b.event_id AND sc.run_id=b.run_id
 JOIN events cut ON cut.id=b.event_id
 WHERE {} AND {cut}<?1 AND (?2 IS NULL OR {cut}>=?2)
  AND EXISTS(SELECT 1 FROM production_held_inputs h
    JOIN messages m ON m.id=h.message_id
    LEFT JOIN source_admission_fences f ON f.message_id=m.id
    LEFT JOIN message_authors a ON a.message_id=m.id
    WHERE h.boundary_event_id=b.event_id AND h.conversation_id=b.conversation_id
      AND NOT ({})
      AND NOT EXISTS(SELECT 1 FROM owner_input_retirements r WHERE r.event_id=h.event_id)
      AND NOT EXISTS(SELECT 1 FROM cut_timer_retry_dispositions d WHERE d.event_id=h.event_id))
 ORDER BY {cut} DESC LIMIT ?3",
        release_stop("sc"),
        host_results::HOST_RESULT,
    )
}

/// A canonical Deep turn of the cut's conversation was admitted after the
/// cut: the cut turn's resume or a newer input (never a held one, which
/// cannot run before its release).
const RESUMED: &str = "SELECT EXISTS(SELECT 1 FROM production_stop_boundaries b JOIN production_runs n ON n.owner_id=b.owner_id AND n.conversation_id=b.conversation_id
 WHERE b.event_id=?1 AND n.role='deep' AND n.deep_slot=0 AND n.id<>b.run_id AND n.scope_sequence>b.through_scope_sequence)";

/// The cut turn's continuation was admitted and waits for its own turn.
const CONTINUES: &str = "SELECT EXISTS(SELECT 1 FROM production_stop_boundaries b JOIN source_admission_fences f ON f.source_run_id=b.run_id
 JOIN messages m ON m.id=f.message_id JOIN reasoning_inbox i ON i.message_id=m.id
 WHERE b.event_id=?1 AND i.state IN ('queued','claimed') AND (substr(m.request_key,1,length(?2))=?2 OR substr(m.request_key,1,length(?3))=?3)
  AND NOT EXISTS(SELECT 1 FROM ordinary_input_holds h WHERE h.event_id=i.event_id)
  AND NOT EXISTS(SELECT 1 FROM execution_window_queue q WHERE q.event_id=i.event_id AND q.state='withdrawn'))";

/// Whether `input_request_key` names the continuation of a turn that was cut: Core's own or the
/// WhatsApp recovery's.
pub fn continues_a_turn(input_request_key: &str) -> bool {
    input_request_key.starts_with(super::cut_turn::CONTINUATION_PREFIX)
        || input_request_key.starts_with(crate::whatsapp_ingress::READMIT_REQUEST_PREFIX)
}

/// SQL (`i`, a held input): the claim on it ran out.
const LAPSED_CLAIM: &str = "(i.state='claimed' AND i.claim_deadline_ms<=CAST((julianday('now')-2440587.5)*86400000 AS INTEGER))";

/// The retirement reason of an input passed over (review of ORK-902).
pub(crate) const PASSED_OVER: &str = "held by a release cut and passed over; not replayed";

/// Accepted more than a day before the release: the same limit as the scan for
/// waiting inputs (`requeue.rs`).
pub const TOO_OLD: &str = "accepted more than 24 hours ago; not started";
/// Several firings of one timer waited: only the newest runs.
pub const OUTDATED: &str = "covered by a newer firing of the same timer";

/// Why the pass over a cut does not retire such an input itself.
const LEFT_TO_RECOVERY: &str = "the WhatsApp recovery retires it together with its notice";

/// What one pass over a cut may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CutPassRule {
    /// The cut turn has no continuation yet: nothing is released before a
    /// later Deep turn of the conversation was admitted.
    pub wait_for_resume: bool,
    /// The last pass: it waits for no turn and no claim, and an input that
    /// cannot be released is passed over (it stays held and never runs).
    pub last: bool,
}

impl Store {
    /// Cuts that may be released (see the module notes): made by a guarded
    /// `release-…` or `forced-release…` Stop before `before_ms` (and at or
    /// after `since_ms`), with holds still eligible for a cut pass. Deferred
    /// host results have their own lifecycle. Newest first. Read only.
    pub async fn cut_release_candidates(
        &self,
        since_ms: Option<i64>,
        before_ms: i64,
        limit: u32,
    ) -> Result<Vec<CutCandidate>> {
        if self.authority.is_some() {
            return Err(RuntimeStoreError::Unauthorized);
        }
        let rows = sqlx::query(&candidates_sql())
            .bind(before_ms)
            .bind(since_ms)
            .bind(i64::from(limit.clamp(1, 500)))
            .fetch_all(&self.pool)
            .await
            .map_err(db)?;
        Ok(rows
            .iter()
            .map(|row| CutCandidate {
                boundary_event_id: row.get("event_id"),
                conversation_id: row.get("conversation_id"),
                run_id: row.get("run_id"),
                forced: row.get("forced"),
                cut_ms: row.get("cut_ms"),
            })
            .collect())
    }

    /// One bounded pass over the holds of the accepted cut `boundary` (its
    /// Stop boundary event), under `rule`. `skip`: inputs whose restore is
    /// backing off.
    /// Restart-safe and idempotent; it takes the write lock only when a read
    /// found work.
    pub async fn release_cut_holds(
        &self,
        boundary: &str,
        rule: CutPassRule,
        skip: &HashSet<String>,
        limit: u32,
    ) -> Result<CutReleasePass> {
        if self.authority.is_some() {
            return Err(RuntimeStoreError::Unauthorized);
        }
        let limit = limit.clamp(1, 500) as usize;
        let mut conn = self.pool.acquire().await.map_err(db)?;
        let waits = self.turn_goes_first(&mut conn, boundary, rule).await?;
        let rows = read_held(&mut conn, boundary).await?;
        drop(conn);
        let (release, pass) = plan(&rows, rule, waits, skip, limit);
        if release.is_empty() && pass.skipped.is_empty() {
            return Ok(with_remaining(pass, &rows, 0));
        }
        let mut tx = self.begin_writer().await?;
        let waits = self.turn_goes_first(&mut tx, boundary, rule).await?;
        let rows = read_held(&mut tx, boundary).await?;
        let (release, mut pass) = plan(&rows, rule, waits, skip, limit);
        let mut released = Vec::new();
        for index in release {
            let held = &rows[index];
            if let Some(hold) = release_one(&mut tx, held).await? {
                released.push((hold, held));
                continue;
            }
            // A refused restore keeps its hold.
            pass.refused.push(held.hold.event_id.clone());
            if rule.last {
                pass.skipped.push(ReleasedHold {
                    disposition: held.recovered.then_some(LEFT_TO_RECOVERY),
                    ..held.hold.clone()
                });
            }
        }
        // Retire passed-over inputs and ask the owner of a ledger input once.
        if let Some(first) = rows.first() {
            for hold in &pass.skipped {
                let given_up = matches!(hold.disposition, Some(TOO_OLD | OUTDATED));
                if given_up {
                    take_out_of_line(&mut tx, &hold.event_id).await?;
                }
                if hold.disposition == Some(LEFT_TO_RECOVERY)
                    || (given_up && left_to_recovery(&rows, hold))
                {
                    continue;
                }
                let owner = OwnerId(first.owner.parse().map_err(db)?);
                let conversation = ConversationId(hold.conversation_id.parse().map_err(db)?);
                let message = orkestr_v2_contracts::MessageId(hold.message_id.parse().map_err(db)?);
                let key = format!("cut-pass:{boundary}:{}", hold.message_id);
                let retired = super::retired_inputs::retire_if_unstarted(
                    &mut tx,
                    &owner,
                    &conversation,
                    &message,
                    &key,
                    hold.disposition.unwrap_or(PASSED_OVER),
                )
                .await?;
                if retired == InputRetirement::Retired {
                    passed_over_at_cut(&mut tx, &first.owner, &hold.message_id).await;
                }
            }
        }
        if let Some((hold, _)) = released.first() {
            execution_window::keep_order(&mut tx, &hold.conversation_id).await?;
        }
        tx.commit().await.map_err(db)?;
        for held in released.iter().map(|(_, held)| *held) {
            self.changes.mark_cut_released(
                &held.hold.event_id,
                CutReleaseMark {
                    through: held.through,
                    timer: held.timer,
                },
            );
        }
        if let Some(hold) = released.first().map(|(hold, _)| hold) {
            if let Ok(id) = Uuid::parse_str(&hold.conversation_id) {
                self.changes.wake_inbox(&ConversationId(id));
            }
        }
        let count = released.len();
        pass.released = released.into_iter().map(|(hold, _)| hold).collect();
        Ok(with_remaining(pass, &rows, count))
    }

    /// Whether the held inputs still wait for the cut turn to go on.
    async fn turn_goes_first(
        &self,
        conn: &mut SqliteConnection,
        boundary: &str,
        rule: CutPassRule,
    ) -> Result<bool> {
        if rule.last {
            return Ok(false);
        }
        let resumed: bool = sqlx::query_scalar(RESUMED)
            .bind(boundary)
            .fetch_one(&mut *conn)
            .await
            .map_err(db)?;
        if resumed || rule.wait_for_resume {
            return Ok(!resumed);
        }
        sqlx::query_scalar(CONTINUES)
            .bind(boundary)
            .bind(super::cut_turn::CONTINUATION_PREFIX)
            .bind(crate::whatsapp_ingress::READMIT_REQUEST_PREFIX)
            .fetch_one(&mut *conn)
            .await
            .map_err(db)
    }
}

/// An input that will not start any more gives up its place in the queue.
async fn take_out_of_line(tx: &mut SqliteConnection, event: &str) -> Result<()> {
    sqlx::query("UPDATE execution_window_queue SET state='withdrawn',withdrawal='input_unavailable' WHERE event_id=? AND state='queued'")
        .bind(event)
        .execute(tx)
        .await
        .map_err(db)?;
    Ok(())
}

/// The WhatsApp recovery closes it with its notice.
fn left_to_recovery(rows: &[Held], hold: &ReleasedHold) -> bool {
    rows.iter()
        .any(|held| held.recovered && held.hold.event_id == hold.event_id)
}

fn with_remaining(mut pass: CutReleasePass, rows: &[Held], released: usize) -> CutReleasePass {
    let held = rows.iter().filter(|h| h.pending()).count();
    pass.remaining = held.saturating_sub(released + pass.skipped.len());
    pass
}

/// Release one hold in a savepoint: delete exactly that hold row, then give the
/// input its place in line: its own restored intent, or a new one if nobody
/// queued it. None, with nothing changed, when its source refuses it now or it
/// may have run.
async fn release_one(tx: &mut SqliteConnection, held: &Held) -> Result<Option<ReleasedHold>> {
    let event = &held.hold.event_id;
    let boundary = &held.hold.boundary_event_id;
    let owner = OwnerId(held.owner.parse().map_err(db)?);
    let conversation = ConversationId(held.hold.conversation_id.parse().map_err(db)?);
    let mut point = sqlx::Connection::begin(&mut *tx).await.map_err(db)?;
    let deleted = crate::whatsapp_egress::release_stop_hold(&mut point, event, boundary).await?;
    if deleted != 1 {
        point.rollback().await.map_err(db)?;
        return Ok(None);
    }
    // A cancelled firing, or one of a timer the owner turned off or changed.
    let held_still: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM ordinary_input_holds WHERE event_id=?)")
            .bind(event)
            .fetch_one(&mut *point)
            .await
            .map_err(db)?;
    if held_still {
        point.rollback().await.map_err(db)?;
        return Ok(None);
    }
    // Fences a late holder: it no longer has the claim.
    sqlx::query(&format!("UPDATE reasoning_inbox AS i SET state='queued',claimant_session_id=NULL,claim_deadline_ms=NULL WHERE i.event_id=? AND i.admitted_run_id IS NULL AND i.admitted_fixture_run_id IS NULL AND {LAPSED_CLAIM}"))
        .bind(event)
        .execute(&mut *point)
        .await
        .map_err(db)?;
    let restored = held.intent.as_deref() != Some("queued");
    let mut requeue = restored && !held.restorable;
    if held.restorable {
        // A ledger answer's continuation must be queued for Core's fence.
        let clock = now(&mut point).await?;
        let ledger =
            crate::ledger::rebind::queue_for_cut_release(&mut point, &held.hold.message_id, clock)
                .await
                .map_err(db)?;
        match restore_withdrawn_intent(&mut point, &owner, &conversation, event).await? {
            // A full queue is no reason to lose an accepted input.
            answer @ (Restore::Queued | Restore::Full) => {
                requeue = answer == Restore::Full;
                if let Some(continuation) = &ledger {
                    let key: String = sqlx::query_scalar(
                        "SELECT request_key FROM production_cancellations WHERE event_id=?",
                    )
                    .bind(boundary)
                    .fetch_one(&mut *point)
                    .await
                    .map_err(db)?;
                    let cause = format!("{key};released-hold={boundary}");
                    crate::ledger::rebind::rebound_by_cut_release(
                        &mut point,
                        continuation,
                        &cause,
                        clock,
                    )
                    .await
                    .map_err(|_| RuntimeStoreError::Unavailable)?;
                }
            }
            Restore::Refused => {
                point.rollback().await.map_err(db)?;
                return Ok(None);
            }
        }
    }
    let requeued = !requeue || execution_window::requeue_unheld(&mut point, event).await?;
    if !requeued {
        point.rollback().await.map_err(db)?;
        return Ok(None);
    }
    point.commit().await.map_err(db)?;
    Ok(Some(ReleasedHold {
        restored_intent: restored,
        ..held.hold.clone()
    }))
}
