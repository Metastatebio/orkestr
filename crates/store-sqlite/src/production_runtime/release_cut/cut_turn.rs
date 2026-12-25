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
// (`source_binding_released_once`), and any later Deep turn ends the right to it.
//
// It never continues what the owner stopped: a later Stop of the owner, a retired input, or a
// timer that is no longer enabled.
use super::cut_release::{occurred_ms, release_stop};
use super::*;
use crate::history_import::timers::input::owner_stopped_after;
use crate::whatsapp_ingress::{INGRESS_REQUEST_PREFIX, READMIT_REQUEST_PREFIX};
use orkestr_v2_application::StoreError;
use orkestr_v2_contracts::{ConversationId, MessageId, MessageInput, RunId};

/// `release-continue:<message of the first turn>:<cut run>`.
pub(crate) const CONTINUATION_PREFIX: &str = "release-continue:";
/// The continuations of conversation `?2` of owner `?1` after sequence `?3`. Core admits them
/// itself, so one with a recorded request source is somebody else's message.
pub(crate) const CONTINUATIONS_SQL: &str = "SELECT x.id AS message_id,xe.id AS event_id,x.sequence,x.request_key,substr(x.request_key,18,36) AS first_message_id
 FROM messages x JOIN events xe ON xe.message_id=x.id AND xe.kind='message_accepted'
 WHERE x.owner_id=?1 AND x.conversation_id=?2 AND x.sequence>?3
  AND x.request_key>='release-continue:' AND x.request_key<'release-continue;'
  AND NOT EXISTS(SELECT 1 FROM message_request_sources xs WHERE xs.message_id=x.id)";

const TEXT: &str = "[Automatic message from the system, not from the owner] An Orkestr update \
stopped your previous turn. Continue it from where it stopped. Do not repeat a step that is \
already done; check first if you are not sure. This message approves nothing.";

/// What became of one attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CutTurn {
    /// Its continuation is queued.
    Continued(MessageId),
    /// A later turn or an earlier continuation has the session, or the owner
    /// stopped it: there is nothing to continue.
    Over,
    /// Not possible yet (the binding is not released, or the queue is full).
    NotYet,
}

/// The cut turns Core continues itself. `?1`: a run, or NULL for all.
fn turns_sql() -> String {
    format!(
        "SELECT cut.id AS event_id,r.id AS run_id,r.owner_id,r.conversation_id,{cut} AS cut_ms,m.id AS message_id,m.request_key
 FROM production_cancellations sc
 JOIN production_runs r ON r.id=sc.run_id
 JOIN events cut ON cut.id=sc.event_id
 JOIN messages m ON m.id=r.message_id AND m.owner_id=r.owner_id AND m.conversation_id=r.conversation_id
 WHERE {release} AND sc.request_key NOT GLOB 'forced-release*' AND (?1 IS NULL OR r.id=?1)
  AND r.role='deep' AND r.deep_slot=0
  AND substr(m.request_key,1,{ingress})<>'{INGRESS_REQUEST_PREFIX}'
  AND substr(m.request_key,1,{readmit})<>'{READMIT_REQUEST_PREFIX}'
  AND NOT EXISTS(SELECT 1 FROM owner_input_retirements x WHERE x.message_id=m.id)
  AND NOT {stopped}
  AND NOT EXISTS(SELECT 1 FROM dormant_timer_inputs i JOIN dormant_timers t ON t.owner_id=i.owner_id AND t.namespace=i.namespace
    WHERE i.message_id=CASE WHEN substr(m.request_key,1,{prefix})='{CONTINUATION_PREFIX}' THEN substr(m.request_key,{prefix}+1,36) ELSE m.id END
     AND t.state NOT IN ('enabled','exhausted'))
  AND NOT EXISTS(SELECT 1 FROM production_runs n WHERE n.owner_id=r.owner_id AND n.conversation_id=r.conversation_id
    AND n.role='deep' AND n.deep_slot=0 AND n.scope_sequence>r.scope_sequence)",
        cut = occurred_ms("cut"),
        release = release_stop("sc"),
        ingress = INGRESS_REQUEST_PREFIX.len(),
        readmit = READMIT_REQUEST_PREFIX.len(),
        prefix = CONTINUATION_PREFIX.len(),
        stopped = owner_stopped_after("r.owner_id", "r.conversation_id", "m.sequence"),
    )
}

impl Store {
    /// Turns cut by a guarded `release-…` Stop in `[since_ms, before_ms)`
    /// that Core continues itself, newest first. Read only.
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
    /// window intent, in one transaction.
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
            text: TEXT.into(),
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
                return Ok(if continued(&mut tx, run).await? {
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
}

/// Whether an input admitted after the cut already continues `run`.
async fn continued(tx: &mut SqliteConnection, run: &RunId) -> Result<bool> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM source_admission_fences f JOIN messages m ON m.id=f.message_id WHERE f.source_run_id=?1 AND m.sequence>COALESCE((SELECT max(e.sequence) FROM production_terminal_evidence t JOIN events e ON e.id=t.event_id WHERE t.run_id=?1),9223372036854775807))")
        .bind(run.to_string())
        .fetch_one(tx)
        .await
        .map_err(db)
}

#[cfg(test)]
#[path = "cut_turn_tests.rs"]
mod tests;
