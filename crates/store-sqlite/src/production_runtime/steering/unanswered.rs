//! A message that joined a turn gets an answer, also when the turn has none.
//!
//! A timer, an automatic result or another agent's note may end its turn with
//! nothing for the chat, and nobody asks again for the owner's message it took
//! in. So the message counts as settled only if the turn began a text after the
//! native had confirmed it, the chat got that text, at once or as the final
//! answer, and the turn was refused nothing that only a turn of the owner may
//! do. Else it returns to the queue in the commit that ends the turn, and gets a
//! turn of its own. It is not offered to a running turn again. Core cannot tell
//! whether such a text speaks of the message: the turn's note asks for that.
//!
//! A turn the owner's own WhatsApp message started answers for both. Its
//! failure, cut or time limit is told or continued under that message; only
//! its silent end sends the joined message back.
use super::*;
use crate::production_runtime::cut_turn::first_message;
use crate::whatsapp_ingress::READMIT_REQUEST_PREFIX;
use orkestr_v2_contracts::{is_no_reply, own_words, CLIPPED_NOTE};

/// SQL: run `r` was started by a WhatsApp message of the owner, in the chat
/// (`{binding}`) the joined message came from.
pub(super) fn own_request(binding: &str) -> String {
    let len = READMIT_REQUEST_PREFIX.len();
    format!(
        "(EXISTS(SELECT 1 FROM message_authors ha WHERE ha.message_id=r.message_id AND ha.author='owner')
   AND EXISTS(SELECT 1 FROM messages hm JOIN whatsapp_ingress_events o ON o.binding_id={binding} AND o.kind='message' AND o.state='admitted'
     AND o.message_id=CASE WHEN substr(hm.request_key,1,{len})='{READMIT_REQUEST_PREFIX}' THEN substr(hm.request_key,{len}+1,36) ELSE hm.id END
    WHERE hm.id=r.message_id))"
    )
}

/// Must equal the runtime's `ASYNC_QUESTION_PREFIX` (Codex async question).
pub(super) const ASYNC_QUESTION_PREFIX: &str = "\u{2753} Question while I keep working:\n\n";

/// SQL: when the turn took message `s` from the queue, in ms.
const TAKEN: &str = "CAST(substr(s.browser_token_hash,12) AS INTEGER)";

/// SQL: run `r` was refused, after it had message `s`, what only a turn of the
/// owner may do. Whatever it answers then, the message is not carried out.
fn refused() -> String {
    format!(
        "EXISTS(SELECT 1 FROM thread_ask_audit x WHERE x.source_conversation_id=r.conversation_id AND x.source_run_id=r.id
    AND x.outcome='thread_ask_not_owner_commanded' AND x.at_ms>={TAKEN})"
    )
}

/// SQL: run `r` settled message `s` while it worked: it sent the chat a text it
/// had begun after it had the message. One it was writing at that moment (`:w`)
/// is the first it ends afterwards.
fn settled() -> String {
    let confirmed = "CAST(substr(substr(s.browser_token_hash,12),instr(substr(s.browser_token_hash,12),':')+1) AS INTEGER)";
    let after = |at: &str| {
        format!("CAST(round(unixepoch({at}.occurred_at,'subsec')*1000) AS INTEGER)>{confirmed}")
    };
    format!(
        "(s.state='acknowledged' AND instr(substr(s.browser_token_hash,12),':')>0
   AND EXISTS(SELECT 1 FROM production_payloads p JOIN events pe ON pe.id=p.event_id
     JOIN production_observations po ON po.event_id=p.event_id AND po.kind='progress'
    WHERE p.run_id=r.id AND p.owner_id=r.owner_id AND substr(p.text,1,{len})='{ASYNC_QUESTION_PREFIX}' AND {}
     AND (s.browser_token_hash NOT LIKE '%:w' OR EXISTS(SELECT 1 FROM production_observations fo JOIN events fe ON fe.id=fo.event_id
      WHERE fo.run_id=r.id AND fo.kind='progress' AND fo.run_sequence<po.run_sequence AND {})))
   AND NOT {refused})",
        after("pe"),
        after("fe"),
        len = ASYNC_QUESTION_PREFIX.chars().count(),
        refused = refused(),
    )
}

/// Whether the turn began the words of its last text after it had the message
/// of the record `taken` (`FROM_QUEUE`). An end may repeat what it wrote before:
/// then those words are as old as their first copy. A text sent at once is
/// judged by `settled`, so an end that repeats one adds nothing. `texts` are all
/// texts of the turn, with the time each ended.
fn new_words(taken: &str, texts: &[(i64, String)]) -> bool {
    let mut marks = taken
        .strip_prefix(FROM_QUEUE)
        .unwrap_or_default()
        .split(':');
    let confirmed = marks.nth(1).and_then(|ms| ms.parse::<i64>().ok());
    let (Some(confirmed), Some((_, last))) = (confirmed, texts.last()) else {
        return false;
    };
    let words = own_words(last);
    let first = texts.iter().position(|(_, text)| {
        match text.strip_prefix(ASYNC_QUESTION_PREFIX).map(own_words) {
            Some(sent) => !sent.is_empty() && words.starts_with(sent),
            None => {
                let text = own_words(text);
                // A repeat has less room and may be cut shorter.
                text == words || (last.contains(CLIPPED_NOTE) && text.starts_with(words))
            }
        }
    });
    let Some(first) = first.filter(|at| !texts[*at].1.starts_with(ASYNC_QUESTION_PREFIX)) else {
        return false;
    };
    let begun_before =
        marks.next() == Some("w") && !texts[..first].iter().any(|(ended, _)| *ended > confirmed);
    texts[first].0 > confirmed && !begun_before
}

/// SQL: the messages `i` that joined run `r` from the queue, reached it, and
/// were not settled there.
fn open() -> String {
    format!(
        "FROM reasoning_inbox i
  JOIN production_steering s ON s.event_id=i.event_id AND s.run_id=i.admitted_run_id
  JOIN production_runs r ON r.id=s.run_id AND r.owner_id=s.owner_id AND r.conversation_id=s.conversation_id
 WHERE i.state='consumed' AND substr(s.browser_token_hash,1,{len})='{FROM_QUEUE}'
  AND s.state IN ('delivery_unknown','acknowledged') AND s.written_bytes>0 AND NOT {settled}",
        len = FROM_QUEUE.len(),
        settled = settled(),
    )
}

/// SQL: run `r` is not the owner's own request in the chat message `i` came from.
fn started_by_another() -> String {
    format!(
        "NOT EXISTS(SELECT 1 FROM whatsapp_ingress_events e WHERE e.message_id=i.message_id AND {})",
        own_request("e.binding_id")
    )
}

/// `run` ended with the `accepted` answer, or without one. Returns the messages
/// it took in that wait again.
pub(in crate::production_runtime) async fn hand_back_unanswered(
    tx: &mut SqliteConnection,
    run: &str,
    accepted: Option<&str>,
) -> Result<Vec<String>> {
    // Most turns took nothing in.
    let took_in: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM production_runs r JOIN production_steering s
          ON s.owner_id=r.owner_id AND s.conversation_id=r.conversation_id AND s.run_id=r.id WHERE r.id=?)")
        .bind(run)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
    if !took_in {
        return Ok(Vec::new());
    }
    let open = open();
    let found: Vec<(String, String, bool, bool, String, bool)> = sqlx::query_as(&format!(
        "SELECT i.event_id,coalesce((SELECT e.binding_id FROM whatsapp_ingress_events e WHERE e.message_id=i.message_id),''),{},{},{} {open} AND r.id=? ORDER BY i.sequence",
        started_by_another(),
        refused(),
        "s.browser_token_hash,s.state='delivery_unknown'"
    ))
    .bind(run)
    .fetch_all(&mut *tx)
    .await
    .map_err(db)?;
    if found.is_empty() {
        return Ok(Vec::new());
    }
    let texts: Vec<(i64, String)> = sqlx::query_as(
        "SELECT CAST(round(unixepoch(e.occurred_at,'subsec')*1000) AS INTEGER),p.text FROM production_observations o
          JOIN production_payloads p ON p.event_id=o.event_id AND p.run_id=o.run_id JOIN events e ON e.id=o.event_id
         WHERE o.run_id=? AND o.kind='progress' AND p.text IS NOT NULL ORDER BY o.run_sequence",
    )
    .bind(run)
    .fetch_all(&mut *tx)
    .await
    .map_err(db)?;
    let mut back = Vec::new();
    for (event, binding, another, refused, taken, unconfirmed) in found {
        let answered = match accepted {
            // Its continuation or notice speaks for the message too.
            None => !another,
            Some(text) if silent(text) => false,
            // Never confirmed: the recovery tells the owner (`recovery.rs`).
            Some(_) if !another => unconfirmed || new_words(&taken, &texts),
            Some(_) if refused || !new_words(&taken, &texts) => false,
            Some(text) => reaches_chat(tx, run, &binding, text).await?,
        };
        if answered {
            continue;
        }
        wait_again(tx, &event).await?;
        back.push(event);
    }
    Ok(back)
}

/// An end that says nothing of its own.
fn silent(text: &str) -> bool {
    let words = own_words(text);
    words.is_empty() || is_no_reply(words)
}

/// Whether the chat `binding` gets the accepted answer `text` of `run`, which
/// no message of the owner started.
async fn reaches_chat(
    tx: &mut SqliteConnection,
    run: &str,
    binding: &str,
    text: &str,
) -> Result<bool> {
    let (owner, conversation, first): (String, String, String) = sqlx::query_as(&format!(
        "SELECT r.owner_id,r.conversation_id,coalesce({},r.message_id) FROM production_runs r WHERE r.id=?",
        first_message("r")
    ))
    .bind(run)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    let step: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM ledger_system_continuations WHERE message_id=?)",
    )
    .bind(&first)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    if step {
        return Ok(true);
    }
    if let Some(delivers) = crate::timers::outcome::would_deliver(tx, &owner, &first, text)
        .await
        .map_err(db)?
    {
        return Ok(delivers);
    }
    Ok(
        crate::whatsapp_egress::answered_inputs(tx, &owner, &conversation, binding)
            .await?
            .contains(&first),
    )
}

/// The messages of an ending window that no turn of it settles any more.
pub(super) async fn left_in_window(
    tx: &mut SqliteConnection,
    window: &Uuid,
) -> Result<Vec<String>> {
    // An accepted end was judged when it was accepted.
    sqlx::query_scalar(&format!(
        "SELECT i.event_id {} AND r.state!='succeeded' AND {}
   AND EXISTS(SELECT 1 FROM execution_window_inputs wi WHERE wi.window_id=? AND wi.event_id=i.event_id) ORDER BY i.sequence",
        open(),
        started_by_another()
    ))
    .bind(window.to_string())
    .fetch_all(tx)
    .await
    .map_err(db)
}

/// The message waits like one that was never taken. What the turn read of it
/// stays on record: a request filed there rests on it too.
pub(super) async fn wait_again(tx: &mut SqliteConnection, event: &str) -> Result<()> {
    sqlx::query("UPDATE reasoning_inbox SET state='queued',claimant_session_id=NULL,claim_deadline_ms=NULL,admitted_run_id=NULL WHERE event_id=? AND state='consumed'")
        .bind(event)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    super::waiting::hold_behind_stop(tx, event).await
}

const AGAIN: &str = "[You already read this message while you worked on another task, but it was not settled there: the chat got no answer to it, or that task was not allowed to do what it asks. Do not repeat a step that is already done; check first if you are not sure. Do what is still open and answer the message now.]";

/// The note of a turn whose own input an earlier turn had taken in.
pub(in crate::production_runtime) async fn note(
    conn: &mut SqliteConnection,
    run: &str,
) -> Result<Option<&'static str>> {
    let read: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM production_runs r JOIN production_steering s ON s.event_id=r.event_id AND s.run_id!=r.id
         WHERE r.id=? AND r.role='deep' AND s.state IN ('delivery_unknown','acknowledged') AND s.written_bytes>0)")
        .bind(run)
        .fetch_one(conn)
        .await
        .map_err(db)?;
    Ok(read.then_some(AGAIN))
}
