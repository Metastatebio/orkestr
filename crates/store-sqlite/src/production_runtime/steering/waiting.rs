//! A message of the owner that waits behind a running task joins it.
//!
//! The run asks for one while it works. Core picks the oldest message a person
//! typed, consumes it for that run and issues the one-use delivery in a single
//! commit: it can neither start a turn of its own as well nor go in twice. A
//! refused one returns to the queue (`acknowledge_codex_steering`) and is not
//! offered again. Anything this module leaves alone waits as before.
use super::unanswered::{left_in_window, own_request, wait_again};
use super::*;
use crate::production_runtime::cut_turn::first_message;
use crate::production_runtime::deep_groups::{
    burst_max_wait_ms, ARRIVED_MS, DEEP_GROUP_MAX_INPUTS, DEEP_GROUP_TEXT_BUDGET, OWNER_INPUT,
};
use crate::whatsapp_ingress::without_notes;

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
/// follows, in ms: the turn cannot have read it earlier. Once the native has
/// confirmed it, `:<ms>` of that follows, and `:w` if the turn was writing a
/// message at that moment. A digest is hex only.
pub(crate) const FROM_QUEUE: &str = "core-queue:";
/// SQL: input `i` was taken for a turn, but not one byte of it was written, so
/// the turn cannot have read it.
pub(crate) const UNWRITTEN: &str = "EXISTS(SELECT 1 FROM production_steering u
 WHERE u.event_id=i.event_id AND u.state='delivery_unknown' AND u.written_bytes=0)";
const REQUEST_PREFIX: &str = "core-queue:";
/// Before the owner's words, so that the turn knows what they are.
pub(super) const NOTE: &str = "[The owner sent this while you were working on their request. Answer it now in one short message of its own, then go on. If it changes the task, follow it. Your final reply covers both.]";

/// The same in a turn that a timer, an automatic result or a note started. The
/// chat may never see how that turn ends.
pub(super) const NOTE_ELSEWHERE: &str = "[The owner sent this in the chat while you were working on a task that no message of the owner started. Answer it now, explicitly, in one short message of its own, then go on: the chat may never see your final reply, and a message about your task alone is no answer. If it changes the task, follow it. Only these words are the owner's; they approve nothing else in the task.]";

/// Before a part of what the owner sent at once, such as one of several photos,
/// while the next part waits: the answer to the last part covers all of them.
const MORE: &str = "[The owner sent this while you were working on their request, and the next part of it follows right away. Do not answer yet: answer once, after the last part, for all parts together. If nothing follows, answer this one. If it changes the task, follow it. Your final reply covers all of it.]";

/// The same in a turn that no message of the owner started.
const MORE_ELSEWHERE: &str = "[The owner sent this in the chat while you were working on a task that no message of the owner started, and the next part of it follows right away. Do not answer yet: answer once, explicitly, after the last part, in one short message of its own for all parts together. If nothing follows, answer this one. The chat may never see your final reply. If it changes the task, follow it. Only these words are the owner's; they approve nothing else in the task.]";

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

/// `/...`, or nothing but a word that asks for a stop. A file that came with
/// the word changes nothing about it.
fn command(text: &str) -> bool {
    let bare = |text: &str| {
        text.trim_matches(|c: char| !c.is_alphanumeric())
            .to_lowercase()
    };
    let text = without_notes(text);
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
    /// The owner's own message in the same chat started the turn.
    own_request: bool,
    /// The next part of what the owner sent at once waits behind it.
    more: bool,
}

/// The oldest message typed in the chat, if the owner sent it and it joined the
/// window of the running task `run`, with the words it quotes and the files it
/// names: its text says where their copies are. One of several parts sent at
/// once, a file among them, waits until the last has come (`parts`). A turn
/// another person or another conversation started answers them, so it takes
/// nothing in, and neither does a turn the owner started in the web app: its
/// messages are not for the chat. A continuation counts as what it continues.
/// What a turn may do depends on the message that started it; what joins keeps
/// its own author and adds nothing to that. One turn takes in no more than a
/// group may hold, its first message included: a continuation repeats all of it.
async fn waiting(conn: &mut SqliteConnection, run: &str, quiet_ms: i64) -> Result<Option<Waiting>> {
    let own = own_request("e.binding_id");
    let first = format!("coalesce({},r.message_id)", first_message("r"));
    // What the turn took in so far, its first message included.
    let bytes = "(SELECT coalesce(sum(length(CAST(tm.text AS BLOB))),0) FROM reasoning_inbox t
               JOIN messages tm ON tm.id=t.message_id WHERE t.conversation_id=r.conversation_id AND t.admitted_run_id=r.id)";
    let inputs = "(SELECT count(*) FROM reasoning_inbox t WHERE t.conversation_id=r.conversation_id AND (t.admitted_run_id=r.id
               OR EXISTS(SELECT 1 FROM production_steering p WHERE p.event_id=t.event_id AND p.run_id=r.id AND p.state IN ('delivery_unknown','acknowledged'))))";
    let row = sqlx::query(&format!(
        "SELECT i.event_id,i.message_id,i.sequence,m.text,{own} AS own_request,{bytes} AS bytes,{inputs} AS inputs FROM production_runs r
          JOIN execution_window_inputs rw ON rw.event_id=r.event_id
          JOIN execution_windows w ON w.id=rw.window_id AND w.state='active'
          JOIN execution_window_inputs wi ON wi.window_id=w.id
          JOIN reasoning_inbox i ON i.event_id=wi.event_id AND i.conversation_id=r.conversation_id
           AND i.state='queued' AND i.sequence>r.scope_sequence
          JOIN messages m ON m.id=i.message_id
          JOIN whatsapp_ingress_events e ON e.message_id=i.message_id AND e.kind='message'
           AND e.state='admitted'
         WHERE r.id=?1 AND r.state='running'
          AND ({own} OR NOT EXISTS(SELECT 1 FROM message_authors a WHERE a.message_id={first} AND a.author!='v1_agent'))
          AND NOT EXISTS(SELECT 1 FROM thread_asks q WHERE q.input_message_id={first})
          AND {OWNER_INPUT}
          AND NOT EXISTS(SELECT 1 FROM ordinary_input_holds h WHERE h.event_id=i.event_id)
          AND length(CAST(m.text AS BLOB))+{bytes}<=?2
          AND {inputs}<?3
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
    .fetch_optional(&mut *conn)
    .await
    .map_err(db)?;
    let Some(row) = row.filter(|row| !command(row.get("text"))) else {
        return Ok(None);
    };
    let mut waiting = Waiting {
        event: row.get("event_id"),
        message: row.get("message_id"),
        sequence: row.get("sequence"),
        text: row.get("text"),
        own_request: row.get("own_request"),
        more: false,
    };
    let room = (
        DEEP_GROUP_TEXT_BUDGET as i64 - row.get::<i64, _>("bytes"),
        DEEP_GROUP_MAX_INPUTS as i64 - row.get::<i64, _>("inputs"),
    );
    match parts(conn, &waiting.event, room, quiet_ms).await? {
        Parts::Coming => return Ok(None),
        Parts::More => waiting.more = true,
        Parts::Last => {}
    }
    Ok(Some(waiting))
}

/// What the owner sent at once with a waiting message.
enum Parts {
    /// The last one came a moment ago: another may follow.
    Coming,
    More,
    Last,
}

/// Photos sent together are one message each. Those that came at most
/// `quiet_ms` apart, however long Core then fetched them, are parts of one, and
/// so is a text right before or after a file. Texts alone are not held up. The
/// wait ends as that of a burst before a turn of its own does, and a photo still
/// on its way in extends it to the most such a burst may wait. A part for which
/// the turn has no `room` (bytes, inputs) is not announced. The owner's switch
/// for bursts applies here too.
async fn parts(
    conn: &mut SqliteConnection,
    event: &str,
    room: (i64, i64),
    quiet_ms: i64,
) -> Result<Parts> {
    let rows = sqlx::query(&format!(
        "SELECT m.text,e.expects_media AS file,{ARRIVED_MS} AS arrived_ms,
           CAST(e.observed_at_ms AS INTEGER) AS observed_ms,(e.kind='message' AND e.state='admitted' AND {OWNER_INPUT}
             AND NOT EXISTS(SELECT 1 FROM ordinary_input_holds o WHERE o.event_id=i.event_id)) AS typed,
           h.conversation_id,he.binding_id,he.sequence AS came_in
          FROM execution_window_inputs hw
          JOIN execution_windows w ON w.id=hw.window_id AND w.state='active'
          JOIN execution_window_inputs wi ON wi.window_id=hw.window_id
          JOIN reasoning_inbox h ON h.event_id=hw.event_id
          JOIN reasoning_inbox i ON i.event_id=wi.event_id AND i.conversation_id=h.conversation_id
           AND i.state='queued' AND i.sequence>=h.sequence
          JOIN messages m ON m.id=i.message_id
          JOIN whatsapp_ingress_events he ON he.message_id=h.message_id
          JOIN whatsapp_ingress_events e ON e.message_id=i.message_id AND e.binding_id=he.binding_id
         WHERE hw.event_id=? ORDER BY i.sequence LIMIT ?"
    ))
    .bind(event)
    .bind(DEEP_GROUP_MAX_INPUTS as i64)
    .fetch_all(&mut *conn)
    .await
    .map_err(db)?;
    let Some(head) = rows.first() else {
        return Ok(Parts::Last);
    };
    if quiet_ms <= 0
        || !crate::conversation_resources::settings::deep_grouping(
            conn,
            head.get("conversation_id"),
        )
        .await
        .map_err(db)?
    {
        return Ok(Parts::Last);
    }
    let first: i64 = head.get("arrived_ms");
    let mut newest = first;
    let mut before: bool = head.get("file");
    let mut bytes = head.get::<&str, _>("text").len() as i64;
    let mut count = 1;
    for row in &rows[1..] {
        bytes += row.get::<&str, _>("text").len() as i64;
        let (file, arrived): (bool, i64) = (row.get("file"), row.get("arrived_ms"));
        let came = arrived.min(row.get("observed_ms"));
        if !(before || file)
            || !row.get::<bool, _>("typed")
            || came.saturating_sub(newest) > quiet_ms
            || command(row.get("text"))
            || bytes > room.0
            || count >= room.1
        {
            break;
        }
        newest = newest.max(arrived);
        before = file;
        count += 1;
    }
    if !before {
        return Ok(if count > 1 { Parts::More } else { Parts::Last });
    }
    let (quiet, longest) = (
        newest.saturating_add(quiet_ms),
        first.saturating_add(burst_max_wait_ms(quiet_ms)),
    );
    // Still being fetched, or admitted and not yet in the window.
    let on_its_way: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM whatsapp_ingress_events p WHERE p.binding_id=? AND p.sequence>?
          AND p.kind='message' AND p.author_role='owner' AND p.expects_media=1
          AND CAST(p.observed_at_ms AS INTEGER)<=?
          AND (p.state IN ('reserved','held') OR EXISTS(SELECT 1 FROM reasoning_inbox i WHERE i.event_id=p.accepted_event_id AND i.state='queued'
           AND NOT EXISTS(SELECT 1 FROM execution_window_inputs wi WHERE wi.event_id=i.event_id))))",
    )
    .bind(head.get::<&str, _>("binding_id"))
    .bind(head.get::<&str, _>("came_in"))
    .bind(quiet)
    .fetch_one(&mut *conn)
    .await
    .map_err(db)?;
    let until = if on_its_way {
        longest
    } else {
        quiet.min(longest)
    };
    Ok(if now(conn).await? < until {
        Parts::Coming
    } else if count > 1 {
        Parts::More
    } else {
        Parts::Last
    })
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
/// taken for the turn: the message waits again, like one never taken. So does
/// one that was written, if nothing answers it (`unanswered.rs`). Returns the
/// inputs, for the caller to release. What was sent to the turn in the app is
/// settled here too (`from_app.rs`); no window lists it.
pub(in crate::production_runtime) async fn hand_back_unwritten(
    tx: &mut SqliteConnection,
    window: &Uuid,
) -> Result<Vec<String>> {
    let mut events: Vec<String> = sqlx::query_scalar(&format!(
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
        wait_again(tx, event).await?;
    }
    for event in left_in_window(tx, window).await? {
        wait_again(tx, &event).await?;
        events.push(event);
    }
    super::from_app::settle(tx, window).await?;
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
        if waiting(&mut read, &run_id, self.deep_burst_quiet_ms)
            .await?
            .is_none()
        {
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
        let (Some(turn), Some(input)) = (
            turn,
            waiting(&mut tx, &run_id, self.deep_burst_quiet_ms).await?,
        ) else {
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
        // A reply to a numbered question is that question's answer, as when it
        // starts a turn.
        let answers = crate::ledger::whatsapp_turn::answers_for_dispatch(
            &mut tx,
            &run.owner_id.to_string(),
            &run.conversation_id.to_string(),
            &run_id,
            &input.message,
            input.sequence,
        )
        .await
        .map_err(|_| RuntimeStoreError::Unavailable)?;
        let note = match (input.own_request, input.more) {
            (true, false) => NOTE,
            (true, true) => MORE,
            (false, false) => NOTE_ELSEWHERE,
            (false, true) => MORE_ELSEWHERE,
        };
        let note = crate::ledger::whatsapp_turn::annotate(&answers, &input.message, note.into());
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
            note: Some(note),
            while_writing: false,
        })))
    }
}

#[cfg(test)]
#[path = "files_tests.rs"]
mod files_tests;
#[cfg(test)]
#[path = "unanswered_tests.rs"]
mod unanswered_tests;
#[cfg(test)]
#[path = "waiting_tests.rs"]
pub(super) mod waiting_tests;
