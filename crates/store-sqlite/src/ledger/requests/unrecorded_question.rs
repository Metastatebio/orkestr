//! Questions a chat prepared that are not recorded: what its next turn is told
//! and how the question is recorded late, without asking it again.
use super::staged_question::{matches_question, refused, CAP};
use super::*;

#[cfg(test)]
#[path = "unrecorded_question_tests.rs"]
mod tests;

/// Whether the owner wrote in the chat after the answer `anchor`, also into a
/// running turn in the app (which records no author, only the steering).
pub(super) async fn owner_wrote(
    c: &mut Conn,
    conversation: &str,
    anchor: &QuestionAnchor,
) -> Result<bool> {
    sqlx::query_scalar(&format!(
        "SELECT {} OR EXISTS(SELECT 1 FROM messages m JOIN production_steering s ON s.message_id=m.id
         WHERE m.conversation_id=?1 AND m.sequence>?2
           AND substr(s.browser_token_hash,1,11)!='core-queue:')",
        crate::timers::input::owner_wrote_after("?1", "?2")
    ))
    .bind(conversation)
    .bind(anchor.acceptance_sequence)
    .fetch_one(c)
    .await
    .map_err(unavailable)
}

/// What the chat's next turn is told about a question of an accepted answer
/// that was not recorded, and the command that records it.
async fn follow_up(
    c: &mut Conn,
    owner: &str,
    conversation: &str,
    staged: &StagedQuestion,
    (_, anchor, text): &(Uuid, QuestionAnchor, String),
) -> Result<(Option<String>, Option<Box<RequestPublish>>)> {
    let reference = request_ref(staged.number);
    if matches_question(text, staged)
        && !owner_wrote(c, conversation, anchor).await?
        && refused(c, owner, conversation, staged, now_ms())
            .await?
            .is_none()
    {
        let notice = format!("{reference} is in your accepted answer but is not recorded yet, so a reply to it can get lost. Record it now with the ledger helper: request-record {reference}. Do not ask it again.");
        let repair = RequestPublish {
            request: staged.draft.clone(),
            source: Some(RequestSourceRef {
                kind: RequestSourceKind::Result,
                id: anchor.completion_event_id.0,
            }),
        };
        return Ok((Some(notice), Some(Box::new(repair))));
    }
    let answered_since: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM production_acceptances a
          JOIN events e ON e.id=a.event_id
          JOIN production_runs r ON r.id=a.run_id AND r.role='deep' AND r.deep_slot=0
          WHERE a.owner_id=? AND a.conversation_id=? AND e.sequence>?)",
    )
    .bind(owner)
    .bind(conversation)
    .bind(anchor.acceptance_sequence)
    .fetch_one(c)
    .await
    .map_err(unavailable)?;
    let notice = (!answered_since).then(|| format!("{reference} from your last answer is not recorded. If the owner has answered it since, go on with his answer. If you still need it, prepare it again with request-open --in-thread, the same key and the same content (it keeps its number), and put its line in your reply, outside code and quotes."));
    Ok((notice, None))
}

/// Agent-only readback. A failed stage is repair work, not an owner card.
pub(super) async fn awaiting_publication(
    c: &mut Conn,
    owner: &str,
    conversation: &str,
) -> Result<Vec<UnpublishedQuestion>> {
    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "WITH stages AS (
           SELECT command_id,json_extract(receipt,'$.staged_question') AS stage,
                  row_number() OVER (PARTITION BY json_extract(receipt,'$.staged_question.id')
                    ORDER BY created_ms DESC,rowid DESC) AS position
           FROM ledger_command_receipts WHERE owner_id=?1 AND scope=?2 AND kind='request.stage'
             AND json_extract(receipt,'$.applied')=1
         )
         SELECT stages.stage,coalesce(r.state,'unknown'),
             (SELECT e.event FROM ledger_events e WHERE e.owner_id=?1 AND e.conversation_id=?3
               AND e.entity='request' AND e.entity_id=json_extract(stages.stage,'$.id')
               AND e.command_id=stages.command_id AND e.event GLOB 'request.publication_*'
               ORDER BY e.sequence DESC LIMIT 1)
         FROM stages
         LEFT JOIN production_runs r ON r.id=json_extract(stages.stage,'$.run_id')
              AND r.owner_id=?1 AND r.conversation_id=?3
         WHERE stages.position=1 AND NOT EXISTS(SELECT 1 FROM ledger_requests q
             WHERE q.owner_id=?1 AND q.conversation_id=?3
              AND q.id=json_extract(stages.stage,'$.id'))
         ORDER BY (r.state IN ('starting','running','awaiting_acceptance')) IS TRUE DESC,
           json_extract(stages.stage,'$.number') DESC LIMIT ?4",
    )
    .bind(owner)
    .bind(format!("agent:{conversation}"))
    .bind(conversation)
    .bind(CAP)
    .fetch_all(&mut *c)
    .await
    .map_err(unavailable)?;
    let rows = rows
        .into_iter()
        .map(|(value, state, event)| {
            let staged: StagedQuestion = serde_json::from_str(&value).map_err(unavailable)?;
            Ok((staged, state, event))
        })
        .collect::<Result<Vec<_>>>()?;
    let runs: Vec<_> = rows.iter().map(|(staged, ..)| staged.run_id).collect();
    let sources = crate::production_runtime::accepted_question_sources(c, owner, &runs)
        .await
        .map_err(unavailable)?;
    let mut questions = Vec::new();
    for (staged, state, receipt_event) in rows {
        let (notice, repair) = match sources.get(&staged.run_id) {
            Some(source) => follow_up(c, owner, conversation, &staged, source).await?,
            None => (None, None),
        };
        questions.push(UnpublishedQuestion {
            short_ref: request_ref(staged.number),
            task_id: staged.draft.task_id,
            request_key: staged.draft.request_key,
            run_id: staged.run_id,
            receipt_event,
            state: match state.as_str() {
                "starting" | "running" | "awaiting_acceptance" => {
                    QuestionPublicationState::PendingSource
                }
                "succeeded" | "failed" | "blocked" | "cancelled" => {
                    QuestionPublicationState::PublicationUnverified
                }
                _ => QuestionPublicationState::Unknown,
            },
            notice,
            repair,
        });
    }
    Ok(questions)
}
