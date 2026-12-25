//! Read and order the exact inputs held by an accepted cut.
use super::{host_results::HOST_RESULT, *};
use crate::production_runtime::execution_window::SCAN_MAX_AGE_MS;
use crate::whatsapp_ingress::{INGRESS_REQUEST_PREFIX, READMIT_REQUEST_PREFIX};

pub(super) struct Held {
    pub(super) hold: ReleasedHold,
    pub(super) owner: String,
    pub(super) through: i64,
    pub(super) timer: bool,
    /// Accepted too long ago to start now.
    too_old: bool,
    /// A newer firing of the same timer waits too.
    outdated: bool,
    ours: bool,
    settled: bool,
    covered: bool,
    waiting: bool,
    /// Claimed for a turn that never began, and the claim has not run out yet.
    claimed: bool,
    pub(super) intent: Option<String>,
    /// Its withdrawn intent is one Core queued itself.
    pub(super) restorable: bool,
    /// The egress recovery follows it and closes it with a notice.
    pub(super) recovered: bool,
}

impl Held {
    /// A person's or timer input a later pass may still release or pass
    /// over: still unsettled, and no later explicit Stop covers it.
    pub(super) fn pending(&self) -> bool {
        self.ours && !self.settled && !self.covered
    }
}

/// Whether the cut `boundary` still holds an input a later pass may release
/// or pass over (what [`CutReleasePass::remaining`] counts). Read only.
pub(in crate::production_runtime) async fn holds_pending(
    conn: &mut SqliteConnection,
    boundary: &str,
) -> Result<bool> {
    Ok(read_held(conn, boundary).await?.iter().any(Held::pending))
}

fn held_sql() -> String {
    format!(
        "SELECT (substr(m.request_key,1,{ingress_len})='{INGRESS_REQUEST_PREFIX}' OR substr(m.request_key,1,length(?2))=?2) AS recovered,
  h.event_id,h.message_id,b.owner_id,b.conversation_id,b.through_scope_sequence AS through,i.sequence,
  (EXISTS(SELECT 1 FROM owner_input_retirements x WHERE x.event_id=h.event_id)
   OR EXISTS(SELECT 1 FROM cut_timer_retry_dispositions x WHERE x.event_id=h.event_id)) AS settled,
  EXISTS(SELECT 1 FROM dormant_timer_inputs t WHERE t.event_id=h.event_id) AS timer,
  EXISTS(SELECT 1 FROM dormant_timer_inputs t JOIN dormant_timer_inputs n ON n.owner_id=t.owner_id AND n.namespace=t.namespace
    AND n.generation=t.generation AND n.scope_sequence>t.scope_sequence
   JOIN dormant_timer_claims c ON c.claim_id=n.claim_id AND c.cancelled=0
   JOIN reasoning_inbox w ON w.event_id=n.event_id AND w.conversation_id=h.conversation_id
   WHERE t.event_id=h.event_id AND w.state='queued' AND w.claimant_session_id IS NULL) AS outdated,
  {accepted}<unixepoch('subsec')*1000-{SCAN_MAX_AGE_MS} AS too_old,
  {PERSON_INPUT} AS person,
  ({HOST_RESULT}) AS host_result,
  (i.admitted_run_id IS NULL AND i.admitted_fixture_run_id IS NULL AND (i.state='queued' OR {LAPSED_CLAIM})) AS waiting,
  (i.admitted_run_id IS NULL AND i.admitted_fixture_run_id IS NULL AND i.state='claimed' AND NOT {LAPSED_CLAIM}) AS claimed,
  q.state AS intent,
  EXISTS(SELECT 1 FROM ledger_system_continuations ls WHERE ls.message_id=m.id AND ls.owner_id=b.owner_id AND ls.state='admitted')
   AND substr(m.request_key,1,14)='ledger-system:' AND a.message_id IS NULL AS ledger_system,
  (q.state='withdrawn' AND {restorable}) AS restorable,
  EXISTS(SELECT 1 FROM production_stop_boundaries ob JOIN production_cancellations oc ON oc.event_id=ob.event_id
   WHERE ob.owner_id=b.owner_id AND ob.conversation_id=b.conversation_id AND ob.event_id<>b.event_id
    AND ob.through_scope_sequence>b.through_scope_sequence AND ob.through_scope_sequence>=i.sequence AND {}) AS covered
 FROM production_stop_boundaries b
 JOIN production_held_inputs h ON h.boundary_event_id=b.event_id AND h.conversation_id=b.conversation_id
 JOIN reasoning_inbox i ON i.event_id=h.event_id AND i.conversation_id=h.conversation_id
 JOIN events e ON e.id=h.event_id
 JOIN messages m ON m.id=i.message_id AND m.conversation_id=i.conversation_id AND m.owner_id=b.owner_id
 LEFT JOIN source_admission_fences f ON f.message_id=m.id
 LEFT JOIN message_authors a ON a.message_id=m.id
 LEFT JOIN message_request_sources s ON s.message_id=m.id
 LEFT JOIN execution_window_queue q ON q.event_id=h.event_id
 WHERE b.event_id=?1 AND h.reason='stop_boundary'
 ORDER BY i.sequence",
        explicit_stop("oc"),
        ingress_len = INGRESS_REQUEST_PREFIX.len(),
        accepted = occurred_ms("e"),
        restorable = restorable_key("q.request_key"),
    )
}

pub(super) async fn read_held(conn: &mut SqliteConnection, boundary: &str) -> Result<Vec<Held>> {
    let rows = sqlx::query(&held_sql())
        .bind(boundary)
        .bind(READMIT_REQUEST_PREFIX)
        .fetch_all(&mut *conn)
        .await
        .map_err(db)?;
    Ok(rows
        .iter()
        .map(|row| Held {
            hold: ReleasedHold {
                conversation_id: row.get("conversation_id"),
                message_id: row.get("message_id"),
                event_id: row.get("event_id"),
                boundary_event_id: boundary.to_owned(),
                restored_intent: false,
                disposition: None,
            },
            owner: row.get("owner_id"),
            through: row.get("through"),
            too_old: row.get("too_old"),
            outdated: row.get("outdated"),
            // A system continuation reads like a scheduled task in the note.
            timer: row.get::<bool, _>("timer") || row.get::<bool, _>("ledger_system"),
            ours: !row.get::<bool, _>("host_result")
                && (row.get::<bool, _>("person")
                    || row.get::<bool, _>("timer")
                    || row.get::<bool, _>("ledger_system")),
            settled: row.get("settled"),
            covered: row.get("covered"),
            waiting: row.get("waiting"),
            claimed: row.get("claimed"),
            intent: row.get("intent"),
            restorable: row.get::<Option<bool>, _>("restorable").unwrap_or(false),
            recovered: row.get("recovered"),
        })
        .collect())
}

/// Which of `rows` this pass releases, in order (see the module notes). `waits`: the cut turn
/// goes on first. An input that must wait, and every later one, is parked: the dispatcher
/// leaves its queued intent alone instead of withdrawing it.
pub(super) fn plan(
    rows: &[Held],
    rule: CutPassRule,
    waits: bool,
    skip: &HashSet<String>,
    limit: usize,
) -> (Vec<usize>, CutReleasePass) {
    let mut pass = CutReleasePass::default();
    let mut release = Vec::new();
    let mut waits = waits;
    for (index, held) in rows.iter().enumerate() {
        if held.settled || !held.ours {
            continue;
        }
        if held.covered {
            // A later explicit Stop holds it, and every later input too.
            pass.blocked = Some(held.hold.clone());
            break;
        }
        if held.waiting && (held.too_old || held.outdated) {
            pass.skipped.push(ReleasedHold {
                disposition: Some(if held.too_old { TOO_OLD } else { OUTDATED }),
                ..held.hold.clone()
            });
            continue;
        }
        // Nobody may start a held input: its claim only has to run out.
        waits |= held.claimed && !rule.last;
        let event = &held.hold.event_id;
        if waits || release.len() >= limit {
            pass.parked.push(event.clone());
        } else if held.waiting && (rule.last || !skip.contains(event)) {
            release.push(index);
        } else if rule.last {
            pass.skipped.push(ReleasedHold {
                disposition: held.recovered.then_some(super::LEFT_TO_RECOVERY),
                ..held.hold.clone()
            });
        }
    }
    (release, pass)
}
