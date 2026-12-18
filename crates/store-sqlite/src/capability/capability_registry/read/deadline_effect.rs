//! Continue a proven deadline cut without an owner browser credential.
use super::{projections::telemetry, *};
use orkestr_v2_application::runtime::RuntimeStoreError;
use orkestr_v2_contracts::{EventId, MessageId, MessageInput};
use serde::Serialize;

pub const PERMISSION: &str = "core:write:deadline-continuation";
pub(super) const EVENT: &str = "internal.deadline_continuation";
const BASELINE: &str = "baseline";
const LOOKBACK_MS: i64 = 6 * 3_600_000;

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum DeadlineReceipt {
    Ready,
    Baseline,
    Queued {
        message_id: MessageId,
        event_id: EventId,
    },
    AlreadyHandled {
        message_id: MessageId,
        event_id: EventId,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContinuationRequest {
    pub run: Option<Uuid>,
}

impl Store {
    pub async fn continue_capability_deadline(
        &self,
        token: &str,
        request: ContinuationRequest,
    ) -> Result<DeadlineReceipt> {
        if !hex64(token) || self.check_capability_lock_operations().is_err() {
            return Err(ResourceError::NotFound);
        }
        let mut tx = self.registry_write().await?;
        let hash = crate::digest(token);
        let now = now_ms();
        let scope = token_scope(&mut tx, &hash, now).await?;
        let domains: Vec<String> = parse_json(&scope.domains)?;
        let grant = scope.deadline_grant()?;
        if !scope.eligible || grant.is_none() || !domains.iter().any(|entry| entry == PERMISSION) {
            return Err(ResourceError::NotFound);
        }
        let owner: OwnerId = parse_text(&scope.owner_id)?;
        let saved = event(&mut tx, &owner, BASELINE).await?;
        let Some(run) = request.run else {
            if saved.is_none() {
                let cursor: i64 = sqlx::query_scalar("SELECT coalesce(max(rowid),0) FROM events")
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(unavailable)?;
                super::super::runner::append_event(
                    &mut tx,
                    &owner,
                    EVENT,
                    BASELINE,
                    &json(&cursor)?,
                    now,
                )
                .await?;
            }
            self.commit_registry_write(tx).await?;
            return Ok(DeadlineReceipt::Ready);
        };
        let baseline =
            parse_json(&saved.ok_or(ResourceError::Conflict("deadline_baseline_missing"))?)?;
        let rows = telemetry::deadline_cuts(
            &mut tx,
            &scope.owner_id,
            0,
            1,
            now - LOOKBACK_MS,
            telemetry::DeadlineScope {
                invocation_chat: None,
                grant,
                run: Some(run),
            },
        )
        .await
        .map_err(unavailable)?;
        let (cursor, row) = rows.first().ok_or(ResourceError::NotFound)?;
        let key = run.to_string();
        if let Some(recorded) = event(&mut tx, &owner, &key).await? {
            return parse_json(&recorded);
        }
        if *cursor <= baseline {
            return Ok(DeadlineReceipt::Baseline);
        }
        let cut: Cut = parse_json(row)?;
        if cut.result_evidence.truncated {
            return Err(ResourceError::Conflict(
                "deadline_result_evidence_incomplete",
            ));
        }
        let conversation = &cut.conversation_id;
        let client_message_id = format!("deadline-continuation-{run}");
        let prior = existing_input(&mut tx, &owner, conversation, &client_message_id).await?;
        if !token_scope(&mut tx, &hash, now_ms()).await?.eligible {
            return Err(ResourceError::NotFound);
        }
        let (message_id, event_id, handled) = match prior {
            Some(prior) => prior,
            None => {
                let input = MessageInput {
                    client_message_id: client_message_id.clone(),
                    text: compose(&cut)?,
                };
                let admission =
                    crate::intake::admit_in_transaction(&mut tx, &owner, conversation, &input)
                        .await
                        .map_err(unavailable)?;
                (
                    admission.receipt.message_id,
                    admission.receipt.event_id,
                    false,
                )
            }
        };
        let result = if handled {
            DeadlineReceipt::AlreadyHandled {
                message_id,
                event_id,
            }
        } else {
            crate::production_runtime::enqueue_trusted_intent(
                &mut tx,
                &owner,
                conversation,
                message_id.clone(),
                event_id.clone(),
                &client_message_id,
                format!("deadline-continuation-window-{run}-1"),
            )
            .await
            .map_err(|error| {
                if matches!(error, RuntimeStoreError::Busy) {
                    ResourceError::Conflict("deadline_window_queue_full")
                } else {
                    unavailable(error)
                }
            })?;
            DeadlineReceipt::Queued {
                message_id,
                event_id,
            }
        };
        super::super::runner::append_event(&mut tx, &owner, EVENT, &key, &json(&result)?, now)
            .await?;
        self.commit_registry_write(tx).await?;
        self.changes.wake_inbox(conversation);
        Ok(result)
    }
}

async fn event(tx: &mut SqliteConnection, owner: &OwnerId, key: &str) -> Result<Option<String>> {
    sqlx::query_scalar(
        "SELECT payload FROM capability_events WHERE owner_id=? AND event_name=? AND event_key=?",
    )
    .bind(owner.to_string())
    .bind(EVENT)
    .bind(key)
    .fetch_optional(tx)
    .await
    .map_err(unavailable)
}

async fn existing_input(
    tx: &mut SqliteConnection,
    owner: &OwnerId,
    chat: &ConversationId,
    key: &str,
) -> Result<Option<(MessageId, EventId, bool)>> {
    let row: Option<(String, String, bool)> = sqlx::query_as(
        "SELECT m.id,e.id,
            EXISTS(SELECT 1 FROM execution_window_queue WHERE event_id=e.id)
            OR EXISTS(SELECT 1 FROM execution_window_inputs WHERE event_id=e.id)
            OR EXISTS(SELECT 1 FROM production_runs WHERE role='deep' AND (event_id=e.id OR message_id=m.id))
            OR EXISTS(SELECT 1 FROM owner_input_retirements WHERE event_id=e.id)
         FROM messages m JOIN events e ON e.message_id=m.id AND e.kind='message_accepted'
         WHERE m.owner_id=? AND m.conversation_id=? AND m.request_key=? AND m.actor_kind='owner'",
    )
    .bind(owner.to_string())
    .bind(chat.to_string())
    .bind(key)
    .fetch_optional(tx)
    .await
    .map_err(unavailable)?;
    row.map(|(message, event, handled)| Ok((parse_text(&message)?, parse_text(&event)?, handled)))
        .transpose()
}

#[derive(Deserialize)]
struct Cut {
    conversation_id: ConversationId,
    cut_at_ms: i64,
    input_accepted_at_ms: Option<i64>,
    input_excerpt: Option<String>,
    result_evidence: ResultEvidence,
}

#[derive(Deserialize)]
struct ResultEvidence {
    truncated: bool,
    items: Vec<CutResult>,
}

#[derive(Deserialize)]
struct CutResult {
    request_key: String,
    missed_by_cut: bool,
}

fn berlin(ms: i64) -> Result<String> {
    let local = jiff::Timestamp::from_millisecond(ms)
        .map_err(unavailable)?
        .in_tz("Europe/Berlin")
        .map_err(unavailable)?;
    Ok(format!("{:02}:{:02} Berlin", local.hour(), local.minute()))
}

fn compose(cut: &Cut) -> Result<String> {
    let stopped = berlin(cut.cut_at_ms)?;
    let mut lines = vec![format!(
        "[Orkestr notice] Your previous turn was stopped by this window's work deadline at {stopped}, before it finished."
    )];
    if let Some(excerpt) = cut
        .input_excerpt
        .as_deref()
        .and_then(projections::input_excerpt)
    {
        let when = cut
            .input_accepted_at_ms
            .map(berlin)
            .transpose()?
            .unwrap_or_else(|| "earlier".to_owned());
        lines.push(format!(
            "It was working on the input from {when}: \"{excerpt}\""
        ));
    }
    let keys: Vec<_> = cut
        .result_evidence
        .items
        .iter()
        .filter(|item| item.missed_by_cut)
        .filter_map(|item| operation(&item.request_key))
        .collect();
    if !keys.is_empty() {
        let files = keys
            .iter()
            .take(12)
            .map(|key| format!("/var/lib/orkestr-coordinator/host-tool-results/{key}.json"))
            .collect::<Vec<_>>()
            .join(", ");
        let more = if keys.len() > 12 {
            format!(" (+{} more)", keys.len() - 12)
        } else {
            String::new()
        };
        lines.push(format!(
            "{} host-tool result(s) never reached that turn; their files: {files}{more}.",
            keys.len()
        ));
    }
    lines.push("Check what is already done, then finish only what is missing. Don't repeat sends, posts, merges or payments that already happened. Reply to the chat as usual.".into());
    Ok(lines.join("\n"))
}

fn operation(key: &str) -> Option<&str> {
    let value = key.strip_prefix("automatic-host-result-")?;
    let value = value
        .rsplit_once("-hop")
        .filter(|(_, suffix)| !suffix.is_empty() && suffix.bytes().all(|c| c.is_ascii_digit()))
        .map_or(value, |(operation, _)| operation);
    (!value.is_empty()
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-')))
    .then_some(value)
}
