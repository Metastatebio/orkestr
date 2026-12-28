//! A message of the owner that waits behind their own running request joins it.
//!
//! The run asks for one while it works. Core picks the oldest message a person
//! typed, consumes it for that run and issues the one-use delivery in a single
//! commit: it can neither start a turn of its own as well nor go in twice. A
//! refused one returns to the queue (`acknowledge_codex_steering`) and is not
//! offered again. Anything this module leaves alone waits as before.
use super::*;
use crate::production_runtime::deep_groups::{
    DEEP_GROUP_MAX_INPUTS, DEEP_GROUP_TEXT_BUDGET, OWNER_INPUT,
};
use crate::whatsapp_ingress::READMIT_REQUEST_PREFIX;

/// Which conversations add a waiting owner message to the running request.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SteerWaiting {
    #[default]
    Off,
    Only(std::sync::Arc<std::collections::HashSet<ConversationId>>),
    All,
}
/// The mode Core names in its log at start.
impl std::fmt::Display for SteerWaiting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Off => f.write_str("off"),
            Self::All => f.write_str("on for all conversations"),
            Self::Only(chats) => {
                f.write_str("on for")?;
                chats.iter().try_for_each(|chat| write!(f, " {chat}"))
            }
        }
    }
}
impl SteerWaiting {
    fn on(&self, conversation: &ConversationId) -> bool {
        match self {
            Self::Off => false,
            Self::Only(chats) => chats.contains(conversation),
            Self::All => true,
        }
    }
}

/// In place of a browser session digest: the input came in through the chat
/// and the run's own authority takes it, as a claim does. The time it was taken
/// follows, in ms: the turn cannot have read it earlier. A digest is hex only.
pub(crate) const FROM_QUEUE: &str = "core-queue:";
/// SQL: input `i` was taken for a turn, but not one byte of it was written, so
/// the turn cannot have read it.
pub(crate) const UNWRITTEN: &str = "EXISTS(SELECT 1 FROM production_steering u
 WHERE u.event_id=i.event_id AND u.state='delivery_unknown' AND u.written_bytes=0)";
const REQUEST_PREFIX: &str = "core-queue:";
/// Before the owner's words, so that the turn knows what they are.
pub(super) const NOTE: &str = "[The owner sent this while you were working on their request. Answer it now in one short message of its own, then go on. If it changes the task, follow it. Your final reply covers both.]";

/// Words that ask for a stop. A turn must not read them as part of its task.
const STOP_WORDS: [&str; 10] = [
    "stop",
    "stopp",
    "halt",
    "cancel",
    "abort",
    "abbrechen",
    "abbruch",
    "dur",
    "iptal",
    "durdur",
];

/// `/...`, or nothing but a word that asks for a stop.
fn command(text: &str) -> bool {
    let bare = |text: &str| {
        text.trim_matches(|c: char| !c.is_alphanumeric())
            .to_lowercase()
    };
    // A chat of several people names the author first: `Name: text`.
    let tail = text.split_once(": ").map_or(text, |(_, tail)| tail);
    [text, tail]
        .into_iter()
        .any(|text| text.trim_start().starts_with('/') || STOP_WORDS.contains(&bare(text).as_str()))
}

struct Waiting {
    event: String,
    message: String,
    sequence: i64,
    text: String,
}

/// The oldest message typed in the chat, if the owner sent it, it joined the
/// window of the owner's running request `run` from the same chat and it is
/// plain text. One turn takes in no more than a group may hold, its first
/// message included: a continuation repeats all of it.
async fn waiting(conn: &mut SqliteConnection, run: &str) -> Result<Option<Waiting>> {
    let row = sqlx::query(&format!(
        "SELECT i.event_id,i.message_id,i.sequence,m.text FROM production_runs r
          JOIN messages rm ON rm.id=r.message_id
          JOIN execution_window_inputs rw ON rw.event_id=r.event_id
          JOIN execution_windows w ON w.id=rw.window_id AND w.state='active'
          JOIN execution_window_inputs wi ON wi.window_id=w.id
          JOIN reasoning_inbox i ON i.event_id=wi.event_id AND i.conversation_id=r.conversation_id
           AND i.state='queued' AND i.sequence>r.scope_sequence
          JOIN messages m ON m.id=i.message_id
          JOIN whatsapp_ingress_events e ON e.message_id=i.message_id AND e.kind='message'
           AND e.state='admitted' AND e.expects_media=0
         WHERE r.id=?1 AND r.state='running'
          AND EXISTS(SELECT 1 FROM message_authors a WHERE a.message_id=r.message_id AND a.author='owner')
          AND NOT EXISTS(SELECT 1 FROM dormant_timer_inputs t WHERE t.event_id=r.event_id)
          AND NOT EXISTS(SELECT 1 FROM thread_asks q WHERE q.input_event_id=r.event_id)
          AND {OWNER_INPUT}
          AND NOT EXISTS(SELECT 1 FROM ordinary_input_holds h WHERE h.event_id=i.event_id)
          AND NOT EXISTS(SELECT 1 FROM whatsapp_ingress_media x WHERE (x.binding_id,x.event_id)=(e.binding_id,e.event_id))
          AND NOT EXISTS(SELECT 1 FROM message_reply_to p WHERE p.message_id=i.message_id)
          AND EXISTS(SELECT 1 FROM whatsapp_ingress_events o WHERE o.binding_id=e.binding_id AND o.kind='message' AND o.state='admitted'
               AND o.message_id=CASE WHEN substr(rm.request_key,1,length(?4))=?4 THEN substr(rm.request_key,length(?4)+1,36) ELSE rm.id END)
          AND length(CAST(m.text AS BLOB))+(SELECT coalesce(sum(length(CAST(tm.text AS BLOB))),0) FROM reasoning_inbox t
               JOIN messages tm ON tm.id=t.message_id WHERE t.conversation_id=r.conversation_id AND t.admitted_run_id=r.id)<=?2
          AND (SELECT count(*) FROM reasoning_inbox t WHERE t.conversation_id=r.conversation_id AND (t.admitted_run_id=r.id
               OR EXISTS(SELECT 1 FROM production_steering p WHERE p.event_id=t.event_id AND p.run_id=r.id AND p.state IN ('delivery_unknown','acknowledged'))))<?3
          AND NOT EXISTS(SELECT 1 FROM reasoning_inbox j
                JOIN message_authors ja ON ja.message_id=j.message_id AND ja.author IN ('owner','member')
               WHERE j.conversation_id=i.conversation_id AND j.sequence<i.sequence AND j.state IN ('queued','claimed')
                AND NOT EXISTS(SELECT 1 FROM ordinary_input_holds h WHERE h.event_id=j.event_id))
          AND NOT EXISTS(SELECT 1 FROM production_steering p WHERE p.run_id=r.id AND p.state IN ('reserved','delivery_unknown'))
         ORDER BY i.sequence LIMIT 1"
    ))
    .bind(run)
    .bind(DEEP_GROUP_TEXT_BUDGET as i64)
    .bind(DEEP_GROUP_MAX_INPUTS as i64)
    .bind(READMIT_REQUEST_PREFIX)
    .fetch_optional(conn)
    .await
    .map_err(db)?;
    Ok(row
        .map(|row| Waiting {
            event: row.get("event_id"),
            message: row.get("message_id"),
            sequence: row.get("sequence"),
            text: row.get("text"),
        })
        .filter(|waiting| !command(&waiting.text)))
}

/// The turn did not take `event` in, and it waits again. The owner's Stop of
/// that turn found it taken, so it is held only now, like what waited then.
pub(super) async fn hold_behind_stop(tx: &mut SqliteConnection, event: &str) -> Result<()> {
    sqlx::query("INSERT INTO production_held_inputs(event_id,conversation_id,scope_sequence,message_id,boundary_event_id,reason)
         SELECT i.event_id,i.conversation_id,i.sequence,i.message_id,b.event_id,'stop_boundary'
           FROM reasoning_inbox i JOIN production_steering s ON s.event_id=i.event_id
           JOIN production_stop_boundaries b ON b.run_id=s.run_id AND b.conversation_id=i.conversation_id AND i.sequence<=b.through_scope_sequence
          WHERE i.event_id=? AND i.state='queued' AND NOT EXISTS(SELECT 1 FROM production_held_inputs h WHERE h.event_id=i.event_id)
          ORDER BY b.through_scope_sequence LIMIT 1")
        .bind(event)
        .execute(tx)
        .await
        .map_err(db)?;
    Ok(())
}

/// The window ends and Core lost its process before it wrote a message it had
/// taken for the turn: the message waits again, like one never taken. Returns
/// the inputs, for the caller to release.
pub(in crate::production_runtime) async fn hand_back_unwritten(
    tx: &mut SqliteConnection,
    window: &Uuid,
) -> Result<Vec<String>> {
    let events: Vec<String> = sqlx::query_scalar(&format!(
        "SELECT i.event_id FROM execution_window_inputs wi JOIN reasoning_inbox i ON i.event_id=wi.event_id
          JOIN production_steering s ON s.event_id=i.event_id AND s.run_id=i.admitted_run_id
         WHERE wi.window_id=? AND i.state='consumed' AND substr(s.browser_token_hash,1,length(?))=? AND {UNWRITTEN}
         ORDER BY i.sequence"
    ))
    .bind(window.to_string())
    .bind(FROM_QUEUE)
    .bind(FROM_QUEUE)
    .fetch_all(&mut *tx)
    .await
    .map_err(db)?;
    for event in &events {
        sqlx::query("UPDATE production_steering SET state='rejected' WHERE event_id=? AND state='delivery_unknown'")
            .bind(event)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        sqlx::query("UPDATE reasoning_inbox SET state='queued',claimant_session_id=NULL,claim_deadline_ms=NULL,admitted_run_id=NULL WHERE event_id=? AND state='consumed'")
            .bind(event)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        hold_behind_stop(tx, event).await?;
    }
    Ok(events)
}

impl Store {
    /// Set which conversations add a waiting owner message to the running
    /// request. A plain `open` leaves it off.
    pub fn with_steer_waiting(mut self, steer: SteerWaiting) -> Self {
        self.steer_waiting = steer;
        self
    }

    /// The next waiting owner message for the running turn of `authority`,
    /// consumed for it and ready to be written once.
    pub async fn steer_waiting_owner_input(
        &self,
        authority: &CodexSteeringAuthority,
    ) -> Result<Option<Box<ConsumedSteering>>> {
        let run = &authority.provider.run;
        if !self.steer_waiting.on(&run.conversation_id) {
            return Ok(None);
        }
        let run_id = run.run_id.to_string();
        let mut read = self.pool.acquire().await.map_err(db)?;
        if waiting(&mut read, &run_id).await?.is_none() {
            return Ok(None);
        }
        drop(read);
        #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
        let workspace = self
            .check_binding_before_writer(&authority.provider.binding)
            .await?;
        #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
        let store = &*workspace;
        #[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
        let store = self;
        let mut tx = store.begin_writer().await?;
        current(store, &mut tx, authority).await?;
        let turn: Option<String> = sqlx::query_scalar(
            "SELECT native_turn_id FROM production_steering_turns WHERE run_id=?",
        )
        .bind(&run_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let (Some(turn), Some(input)) = (turn, waiting(&mut tx, &run_id).await?) else {
            return Ok(None);
        };
        let taken = sqlx::query("UPDATE reasoning_inbox SET state='consumed',admitted_run_id=? WHERE event_id=? AND state='queued'")
            .bind(&run_id)
            .bind(&input.event)
            .execute(&mut *tx)
            .await
            .map_err(db)?
            .rows_affected();
        if taken != 1 {
            return Err(RuntimeStoreError::Conflict);
        }
        let work_context = crate::ledger::orientation::capture(
            &mut tx,
            &run.owner_id,
            &run.conversation_id,
            run.run_id.0,
            Uuid::parse_str(&input.message).map_err(db)?,
            run.role,
            false,
        )
        .await;
        let current_work = crate::ledger::orientation::current_work(&work_context);
        let taken_at = now(&mut tx).await?;
        let (id, nonce) = (Uuid::new_v4(), secret());
        let key = format!("{REQUEST_PREFIX}{}", input.message);
        sqlx::query("INSERT INTO production_steering(id,owner_id,conversation_id,run_id,request_key,semantic_digest,browser_token_hash,message_id,event_id,scope_sequence,disposition,state,delivery_hash) VALUES(?,?,?,?,?,?,?,?,?,?,'reserved','delivery_unknown',?)")
            .bind(id.to_string())
            .bind(run.owner_id.to_string())
            .bind(run.conversation_id.to_string())
            .bind(&run_id)
            .bind(&key)
            .bind(hash("codex-steering-queued-v1", &[&run_id, &input.message]))
            .bind(format!("{FROM_QUEUE}{taken_at}"))
            .bind(&input.message)
            .bind(&input.event)
            .bind(input.sequence)
            .bind(hash("steering-delivery-v1", &[&nonce]))
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        self.commit_inbox(tx, &run.conversation_id)
            .await
            .map_err(db)?;
        Ok(Some(Box::new(ConsumedSteering {
            reservation: SteeringReservation {
                id,
                authority: CodexSteeringAuthority {
                    provider: authority.provider.clone(),
                    context: authority.context.clone(),
                    incarnation: authority.incarnation.clone(),
                },
                grant: String::new(),
                turn,
                text: input.text,
            },
            current_work,
            nonce,
            offset: 0,
            poisoned: false,
            work_context,
            note: Some(NOTE),
        })))
    }
}

#[cfg(test)]
#[path = "waiting_tests.rs"]
mod waiting_tests;
