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
        let found: Option<(i64, String, String, String, Option<bool>)> = sqlx::query_as(
            "SELECT q.number,q.question,q.state,l.binding,
               r.source_message_id=l.message_id AND r.channel='whatsapp' AND r.validation='accepted'
             FROM ledger_message_links l
             JOIN ledger_requests q ON q.id=l.request_id AND q.owner_id=l.owner_id
             LEFT JOIN ledger_responses r ON r.id=l.response_id AND r.owner_id=l.owner_id
             WHERE l.owner_id=? AND l.conversation_id=? AND l.message_id=?",
        )
        .bind(owner)
        .bind(conversation)
        .bind(&message)
        .fetch_optional(&mut **tx)
        .await
        .map_err(unavailable)?;
        let Some((number, question, state, binding, accepted)) = found else {
            continue;
        };
        let note = match (accepted, state.as_str(), binding.as_str()) {
            (Some(true), ..) => answered(number, &question),
            (None, "cancelled", "explicit_ref") => {
                let marker = marker(number, &question, "refused the question");
                format!("{marker} It is closed: do not ask it again.]")
            }
            (None, "open", "ambiguous") => {
                let marker = marker(number, &question, "is about the open question");
                format!("{marker} Nothing is recorded yet: if it answers the question, record it.]")
            }
            _ => continue,
        };
        answers.push((message, note));
    }
    Ok(answers)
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
