//! Tell the agent which question an owner message answers, on its turn input.
use super::{
    binding_pass::bind_through,
    binding_text::{body, leads, request_numbers},
    whatsapp::short_line,
    *,
};

const QUESTION_MAX: usize = 200;

/// The input and the line that goes with it.
pub(crate) type Answers = Vec<(String, String)>;

fn marker(number: i64, question: &str, state: &str) -> String {
    let question = short_line(question, QUESTION_MAX);
    format!("[Task ledger: This owner message {state} R-{number} (\u{201c}{question}\u{201d}).")
}

fn answered(number: i64, question: &str) -> String {
    let marker = marker(number, question, "answered");
    format!("{marker} Use the recorded answer.]")
}

/// Preserve the admitted source text and leave room for the marker.
pub(super) fn fits(text: &str, number: i64, question: &str) -> bool {
    let text = format!("{text}\n\n{}", answered(number, question));
    crate::source::validation::message("whatsapp-answer", &text).is_ok()
}

/// Whether an owner message names a question by its number.
fn names_question(text: &str) -> bool {
    let words = body(text);
    // In a group the intake puts `Name: ` before the words.
    let unlabelled = words.split_once(": ").map_or("", |(_, words)| words);
    !request_numbers(words).is_empty() || !leads(words).is_empty() || !leads(unlabelled).is_empty()
}

/// Bind the inputs of this dispatch in sequence before looking up the
/// accepted answers. The head also covers Fast, which consumes no Deep inbox.
pub(crate) async fn answers_for_dispatch(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &str,
    conversation: &str,
    run: &str,
    head: &str,
    sequence: i64,
) -> Result<Answers> {
    let mut candidates: Vec<(String, i64, String, bool)> = sqlx::query_as(
        "SELECT m.id,m.sequence,m.text,coalesce(json_type(p.reply_to,'$.whatsapp')='object',0) FROM (
            SELECT ?3 AS message_id UNION
            SELECT i.message_id FROM reasoning_inbox i
              WHERE i.conversation_id=?2 AND i.sequence>=?5 AND i.admitted_run_id=?4 AND i.state='consumed'
        ) inputs JOIN messages m ON m.id=inputs.message_id
        JOIN message_authors a ON a.message_id=m.id AND a.author='owner'
        LEFT JOIN message_reply_to p ON p.message_id=m.id
        WHERE m.owner_id=?1 AND m.conversation_id=?2
        ORDER BY m.sequence",
    )
    .bind(owner)
    .bind(conversation)
    .bind(head)
    .bind(run)
    .bind(sequence)
    .fetch_all(&mut **tx)
    .await
    .map_err(unavailable)?;
    candidates.retain(|(_, _, text, shown)| *shown || names_question(text));
    let Some((_, through, ..)) = candidates.last() else {
        return Ok(Vec::new());
    };
    bind_through(tx, owner, conversation, *through).await?;
    let mut answers = Vec::new();
    for (message, ..) in candidates {
        // One message can answer several questions: its link names the first.
        let found: Vec<Found> = sqlx::query_as(
            "SELECT q.number,q.question,q.state,l.binding,
               max(r.source_message_id=l.message_id AND r.channel='whatsapp' AND r.validation='accepted'),
               CASE WHEN q.conversation_id<>l.conversation_id THEN coalesce(d.name,'') END,
               EXISTS(SELECT 1 FROM ledger_command_receipts c WHERE c.owner_id=?1 AND c.scope='message:'||?3
                 AND json_extract(c.receipt,'$.request.id')=q.id
                 AND json_extract(c.receipt,'$.continuation.state')='queued')
             FROM ledger_message_links l
             JOIN ledger_requests q ON q.owner_id=l.owner_id AND q.id IN (
               SELECT x.request_id FROM ledger_message_links x WHERE x.owner_id=?1 AND x.message_id=?3
               UNION SELECT x.request_id FROM ledger_responses x WHERE x.owner_id=?1 AND x.source_message_id=?3
               UNION SELECT json_extract(c.receipt,'$.request.id') FROM ledger_command_receipts c
                 WHERE c.owner_id=?1 AND c.scope='message:'||?3)
             LEFT JOIN conversation_directory d ON d.conversation_id=q.conversation_id AND d.owner_id=q.owner_id
             LEFT JOIN ledger_responses r ON r.request_id=q.id AND r.owner_id=l.owner_id
               AND (r.id=l.response_id OR r.source_message_id=l.message_id)
             WHERE l.owner_id=?1 AND l.conversation_id=?2 AND l.message_id=?3
               AND (q.id=l.request_id OR l.binding='explicit_ref')
             GROUP BY q.id ORDER BY q.number",
        )
        .bind(owner)
        .bind(conversation)
        .bind(&message)
        .fetch_all(&mut **tx)
        .await
        .map_err(unavailable)?;
        let notes: Vec<String> = found.iter().filter_map(note).collect();
        if !notes.is_empty() {
            answers.push((message, notes.join("\n")));
        }
    }
    Ok(answers)
}

type Found = (
    i64,
    String,
    String,
    String,
    Option<bool>,
    Option<String>,
    bool,
);

/// What the agent reads about one question that the message names.
fn note((number, question, state, binding, accepted, chat, queued): &Found) -> Option<String> {
    let elsewhere = chat.is_some();
    let (state, rest) = match (accepted, state.as_str(), binding.as_str()) {
        (Some(true), ..) if elsewhere && *queued => (
            "answered",
            "The answer is recorded and that chat goes on with it: do not do its work here.",
        ),
        (Some(true), ..) if elsewhere => (
            "answered",
            "The answer is recorded there, but that chat does not go on by itself now. Do not do its work here.",
        ),
        (Some(true), ..) => return Some(answered(*number, question)),
        (None, "cancelled", "explicit_ref") if elsewhere => (
            "refused the question",
            "It is closed: do not ask it again. That chat got no message about it.",
        ),
        (None, "cancelled", "explicit_ref") => {
            ("refused the question", "It is closed: do not ask it again.")
        }
        (None, "open", "ambiguous") => (
            "is about the open question",
            "Nothing is recorded yet: if it answers the question, record it.",
        ),
        _ => return None,
    };
    let marker = marker(*number, question, state);
    Some(match chat {
        Some(chat) => {
            let (marker, name) = (marker.trim_end_matches('.'), short_line(chat, 80));
            format!("{marker} of the chat \u{201c}{name}\u{201d}. {rest}]")
        }
        None => format!("{marker} {rest}]"),
    })
}

pub(crate) fn annotate(answers: &[(String, String)], message: &str, text: String) -> String {
    match answers.iter().find(|(id, _)| id == message) {
        Some((_, note)) => {
            let noted = format!("{text}\n\n{note}");
            // The native refuses a longer input: the message goes without it.
            match crate::source::validation::message("whatsapp-answer", &noted) {
                Ok(()) => noted,
                Err(_) => text,
            }
        }
        None => text,
    }
}
