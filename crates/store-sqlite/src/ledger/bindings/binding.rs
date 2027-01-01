//! Binding the owner's own replies to ledger requests: records which request, if any,
//! each owner message admitted through the ordinary input path answers.

// owner message answers.
//
// Authority: the verified owner's input must come from the WhatsApp adapter's service
// credential; members, relays, external senders, relayed agents and the connected
// assistant are never considered. A reference (`R-n`) resolves only to a request of
// the message's own conversation that existed when the message was accepted. Several
// requests are ambiguous and nothing is guessed. Only exact forms bind
// (`binding_text.rs`).

use super::binding_text::{
    after_leading_ref, approval_decision, chosen, owner_words, request_numbers, unclipped_quote,
    REFS_MAX,
};
use super::rows::load_request;
use super::source::received_ms;
use super::*;
use crate::intake::ReplyContext;
use sqlx::Connection;

#[path = "binding/natural.rs"]
mod natural;
#[path = "binding/numbered.rs"]
mod numbered;
#[path = "binding/plain.rs"]
mod plain;
pub(super) use natural::discussion;
pub(crate) use natural::on_admission;
pub(super) use plain::PASSED_KEY;

/// One owner message to consider.
pub(super) struct Candidate {
    pub message: Uuid,
    pub owner: String,
    pub conversation: String,
}

/// What considering one message concluded.
struct Link {
    binding: MessageBinding,
    request: Option<Uuid>,
    response: Option<Uuid>,
}
impl Link {
    fn unbound(binding: MessageBinding, request: Option<Uuid>) -> Self {
        Self {
            binding,
            request,
            response: None,
        }
    }
}

/// A reference resolved to a request of the message's conversation.
#[derive(Clone, Copy)]
struct Named {
    number: i64,
    request: Uuid,
    /// The request's revision when the message was accepted.
    revision: i64,
    /// Named by the quoted own reply (else by the owner's own words).
    quoted: bool,
}

/// Consider one message inside the caller's transaction: its link row and any
/// response are written together. `false`: nothing to do (already linked, no
/// longer enrolled, or accepted before the enrollment).
pub(super) async fn consider(
    tx: &mut Transaction<'_, Sqlite>,
    candidate: &Candidate,
) -> Result<bool> {
    let Candidate {
        message,
        owner,
        conversation,
    } = candidate;
    let linked: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM ledger_message_links WHERE owner_id=? AND message_id=?",
    )
    .bind(owner)
    .bind(message.to_string())
    .fetch_one(&mut **tx)
    .await
    .map_err(unavailable)?;
    if linked != 0 {
        return Ok(false);
    }
    let participating = enrollment::PARTICIPATING;
    let enrolled_ms: Option<i64> = sqlx::query_scalar(&format!(
        "SELECT n.enrolled_ms FROM ledger_enrollments n
         JOIN messages m ON m.id=? AND m.owner_id=n.owner_id AND m.conversation_id=n.conversation_id
         WHERE n.owner_id=? AND n.conversation_id=? AND {participating}
         AND m.sequence>coalesce((SELECT p.binding_floor FROM ledger_enrollment_policy p
                                  WHERE p.owner_id=n.owner_id AND p.conversation_id=n.conversation_id),0)",
    ))
    .bind(message.to_string())
    .bind(owner)
    .bind(conversation)
    .fetch_optional(&mut **tx)
    .await
    .map_err(unavailable)?;
    let Some(enrolled_ms) = enrolled_ms else {
        return Ok(false);
    };
    let found = match owner_message(tx, owner, conversation, *message).await {
        Ok(found) => found,
        Err(ResourceError::Conflict(_)) => return Ok(false),
        Err(error) => return Err(error),
    };
    let Some(accepted) = found.accepted_ms.filter(|accepted| *accepted > enrolled_ms) else {
        return Ok(false);
    };
    let input = match binding_input(tx, owner, conversation, *message, found).await {
        Ok(input) => input,
        Err(ResourceError::Conflict(_)) => return Ok(false),
        Err(error) => return Err(error),
    };
    // The adapter's task command route consumes these sources. The binder
    // can reach the message first, including when it quotes a request.
    if input.as_ref().is_some_and(|input| {
        super::whatsapp_binding::task_command(binding_text::body(&input.text)).is_some()
    }) {
        return Ok(false);
    }
    // Its goal command route consumes registered goal sources, whose quoted
    // titles can name a request.
    let goal_source: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM owner_input_retirements WHERE owner_id=? AND message_id=? AND reason=?)",
    )
    .bind(owner)
    .bind(message.to_string())
    .bind(crate::production_runtime::retired_inputs::WHATSAPP_GOAL_SOURCE)
    .fetch_one(&mut **tx)
    .await
    .map_err(unavailable)?;
    if goal_source {
        return Ok(false);
    }
    // When WhatsApp received it, not when a waiting input was admitted.
    let received = received_ms(tx, owner, conversation, *message).await?;
    let link = decide(tx, candidate, input.as_ref(), received.unwrap_or(accepted)).await?;
    sqlx::query("INSERT INTO ledger_message_links(owner_id,message_id,conversation_id,binding,request_id,response_id,considered_ms) VALUES(?,?,?,?,?,?,?)")
        .bind(owner).bind(message.to_string()).bind(conversation).bind(link.binding.as_str())
        .bind(link.request.map(|r| r.to_string())).bind(link.response.map(|r| r.to_string())).bind(now_ms())
        .execute(&mut **tx).await.map_err(unavailable)?;
    Ok(true)
}

async fn decide(
    tx: &mut Transaction<'_, Sqlite>,
    candidate: &Candidate,
    input: Option<&OwnerInput>,
    accepted: i64,
) -> Result<Link> {
    let Candidate {
        message,
        owner,
        conversation,
    } = candidate;
    let id = message.to_string();
    // The agent already bound this message (`request.bind_message`).
    let bound: Option<(String, String, Option<String>)> = sqlx::query_as("SELECT r.id,r.request_id,r.binding FROM ledger_responses r JOIN ledger_requests q ON q.id=r.request_id AND q.owner_id=r.owner_id AND q.conversation_id=? WHERE r.owner_id=? AND r.source_message_id=? ORDER BY r.created_ms,r.id LIMIT 1")
        .bind(conversation).bind(owner).bind(&id)
        .fetch_optional(&mut **tx).await.map_err(unavailable)?;
    if let Some((response, request, binding)) = bound {
        return Ok(Link {
            binding: binding
                .as_deref()
                .and_then(MessageBinding::parse)
                .unwrap_or(MessageBinding::AgentProposed),
            request: Some(Uuid::parse_str(&request).map_err(unavailable)?),
            response: Some(Uuid::parse_str(&response).map_err(unavailable)?),
        });
    }
    let Some(input) = input else {
        return Ok(Link::unbound(MessageBinding::None, None));
    };
    if input.channel == LedgerChannel::Web {
        if natural::quoted_source(tx, candidate, input).await? {
            return natural::web(tx, candidate, input, accepted).await;
        }
        let Some((number, revision, operation, words)) = super::binding_web::form(&input.text)
        else {
            return Ok(Link::unbound(MessageBinding::None, None));
        };
        let Some((request_id, seen_revision)) =
            resolve(tx, owner, conversation, number, accepted, accepted).await?
        else {
            return Ok(Link::unbound(MessageBinding::None, None));
        };
        let request = load_request(tx, owner, request_id).await?;
        if seen_revision != revision || request.revision != revision {
            return Ok(Link::unbound(MessageBinding::Ambiguous, Some(request_id)));
        }
        let Some(value) = super::binding_web::value(&request, operation, words) else {
            return Ok(Link::unbound(MessageBinding::Ambiguous, Some(request_id)));
        };
        return apply_channel(
            tx,
            candidate,
            Named {
                number,
                request: request_id,
                revision,
                quoted: false,
            },
            value,
            LedgerChannel::Web,
        )
        .await;
    }
    if let Some(ReplyContext::Whatsapp { whatsapp, .. }) = &input.context {
        return numbered::bind(tx, candidate, input, accepted, whatsapp).await;
    }
    // His own words name the question by its number: no quote is needed.
    if let Some(answer) = plain::read(tx, owner, conversation, input, accepted).await? {
        return plain::bind(tx, candidate, answer).await;
    }
    // Only the assistant's own reply can carry a request card.
    let quote = input
        .context
        .as_ref()
        .and_then(ReplyContext::quote_ref)
        .filter(|quote| quote.is_own_reply && !quote.unavailable);
    // A card answered through its quote is answered as it was when sent.
    let card_ms = match quote.and_then(|quote| quote.sent_at.as_deref()) {
        Some(sent) => card_time(tx, sent).await?,
        None => None,
    };
    let quoted = quote.map_or("", |quote| unclipped_quote(&quote.text));
    let body = input.words();
    let mut refs: Vec<(i64, bool)> = request_numbers(quoted)
        .into_iter()
        .map(|n| (n, true))
        .collect();
    for number in request_numbers(body) {
        if !refs.iter().any(|(n, _)| *n == number) {
            refs.push((number, false));
        }
    }
    if refs.len() > REFS_MAX {
        return Ok(Link::unbound(MessageBinding::Ambiguous, None));
    }
    let mut named = Vec::new();
    for (number, quoted) in refs {
        let at = match card_ms {
            Some(card) if quoted => card.min(accepted),
            _ => accepted,
        };
        if let Some((request, revision)) =
            resolve(tx, owner, conversation, number, at, accepted).await?
        {
            named.push(Named {
                number,
                request,
                revision,
                quoted,
            });
        }
    }
    let [named] = named[..] else {
        let binding = if named.is_empty() {
            MessageBinding::None
        } else {
            MessageBinding::Ambiguous
        };
        return Ok(Link::unbound(binding, None));
    };
    let request = load_request(tx, owner, named.request).await?;
    let words = after_leading_ref(body, named.number);
    if words != body && plain::refused(&request, words) {
        return plain::close(tx, candidate, named, &request).await;
    }
    let value = match request.kind {
        // Only the owner's own words name an approved request: a quote never
        // supplies the reference of a decision. The digest is the current
        // one; a revised action after the owner wrote is a revised request,
        // so the answer to the old revision is stale.
        RequestKind::Approval if request_numbers(body) == [named.number] => {
            approval_decision(body, named.number)
                .zip(request.action.as_ref())
                .map(|(decision, action)| ResponseValue::Approval {
                    decision,
                    action_digest: action.digest.clone(),
                    note: None,
                })
        }
        RequestKind::Approval => None,
        RequestKind::Choice => chosen(words, &request.options)
            .map(|option| ResponseValue::Choice { option, note: None }),
        _ => {
            if super::request_source::source(tx, &request, owner)
                .await?
                .is_some()
            {
                // Thread-native questions distinguish a discussion from an
                // explicit answer. Naming/quoting a request alone is context.
                super::binding_web::form(body)
                    .filter(|(number, revision, _, _)| {
                        *number == named.number && *revision == named.revision
                    })
                    .and_then(|(_, _, operation, words)| {
                        super::binding_web::value(&request, operation, words)
                    })
                    .or_else(|| super::binding_web::explicit_text(words))
                    .or_else(|| plain::text(body, words))
            } else {
                owner_words(body, Some(named.number)).map(|text| ResponseValue::Text { text })
            }
        }
    };
    let Some(value) = value else {
        return Ok(Link::unbound(
            MessageBinding::Ambiguous,
            Some(named.request),
        ));
    };
    apply(tx, candidate, named, value).await
}

/// Record the answer as the owner's `request.respond` from this message,
/// inside a savepoint: a refused command leaves only the link behind.
async fn apply(
    tx: &mut Transaction<'_, Sqlite>,
    candidate: &Candidate,
    named: Named,
    value: ResponseValue,
) -> Result<Link> {
    apply_channel(tx, candidate, named, value, LedgerChannel::Whatsapp).await
}

async fn apply_channel(
    tx: &mut Transaction<'_, Sqlite>,
    candidate: &Candidate,
    named: Named,
    value: ResponseValue,
    channel: LedgerChannel,
) -> Result<Link> {
    let binding = if named.quoted {
        MessageBinding::ReplyQuote
    } else {
        MessageBinding::ExplicitRef
    };
    if channel == LedgerChannel::Whatsapp
        && matches!(value, ResponseValue::Approval { .. })
        && received_ms(
            tx,
            &candidate.owner,
            &candidate.conversation,
            candidate.message,
        )
        .await?
        .is_none()
    {
        return Ok(Link::unbound(
            MessageBinding::Ambiguous,
            Some(named.request),
        ));
    }
    let caller = Caller::Owner {
        owner: OwnerId(Uuid::parse_str(&candidate.owner).map_err(unavailable)?),
        channel,
        source_message: Some(candidate.message),
        binding: Some(binding),
    };
    let envelope = LedgerCommandEnvelope {
        command_id: format!("bind:{}", named.request),
        command: LedgerCommand::RequestRespond(RequestRespond {
            request_id: LedgerRequestId(named.request),
            expected_request_revision: named.revision,
            response: value,
            source: None,
        }),
    };
    run(tx, candidate, named, binding, &caller, &envelope).await
}

/// One owner command of the binder in its own savepoint.
async fn run(
    tx: &mut Transaction<'_, Sqlite>,
    candidate: &Candidate,
    named: Named,
    binding: MessageBinding,
    caller: &Caller,
    envelope: &LedgerCommandEnvelope,
) -> Result<Link> {
    let asked = load_request(tx, &candidate.owner, named.request).await?;
    let elsewhere = asked.conversation_id.to_string() != candidate.conversation;
    let mut savepoint = Connection::begin(&mut **tx).await.map_err(unavailable)?;
    let applied = if elsewhere {
        // His message starts nothing in the chat that asked: the answer becomes its
        // input. The dispatcher reads the queue every few seconds.
        elsewhere_in(&mut savepoint, caller, envelope).await
    } else {
        ledger_apply(&mut savepoint, caller, envelope).await
    };
    match applied {
        Ok(receipt) => {
            savepoint.commit().await.map_err(unavailable)?;
            Ok(Link {
                binding,
                request: Some(named.request),
                response: receipt.response.map(|response| response.id.0),
            })
        }
        Err(ResourceError::Unavailable) => Err(ResourceError::Unavailable),
        Err(_) => {
            savepoint.rollback().await.map_err(unavailable)?;
            Ok(Link::unbound(
                MessageBinding::Ambiguous,
                Some(named.request),
            ))
        }
    }
}

/// [`ledger_apply`] for a request of another chat.
async fn elsewhere_in(
    tx: &mut Transaction<'_, Sqlite>,
    caller: &Caller,
    envelope: &LedgerCommandEnvelope,
) -> Result<LedgerReceipt> {
    use super::command::{apply_unstored, Applied};
    match apply_unstored(tx, caller, envelope).await? {
        Applied::Replay(receipt) => Ok(receipt),
        Applied::Fresh(mut fresh) => {
            let (owner, command) = (caller.owner(), &envelope.command);
            super::continue_web::continue_web(tx, None, owner, command, &mut fresh).await?;
            fresh.store(tx).await
        }
    }
}

/// Request `R-number` of this conversation with its revision at `at` (when
/// the owner saw it). `None` for another conversation's request and for one
/// opened only after the message. A card time before the request existed is
/// a clock difference, not an earlier request: its first text.
async fn resolve(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &str,
    conversation: &str,
    number: i64,
    at: i64,
    accepted: i64,
) -> Result<Option<(Uuid, i64)>> {
    const REVISION: &str = "(v.entity_revision) FROM ledger_events v WHERE v.owner_id=q.owner_id AND v.entity='request' AND v.entity_id=q.id AND v.event IN ('request.opened','request.revised') AND v.occurred_ms<";
    let row: Option<(String, Option<i64>)> = sqlx::query_as(&format!("SELECT q.id,coalesce((SELECT max{REVISION}?1),(SELECT min{REVISION}?2)) FROM ledger_requests q WHERE q.owner_id=?3 AND q.conversation_id=?4 AND q.number=?5"))
        .bind(at).bind(accepted).bind(owner).bind(conversation).bind(number)
        .fetch_optional(&mut **tx).await.map_err(unavailable)?;
    match row {
        Some((id, Some(revision))) => {
            Ok(Some((Uuid::parse_str(&id).map_err(unavailable)?, revision)))
        }
        _ => Ok(None),
    }
}

/// The second in which a quoted card was sent (UTC ms). A text from later in
/// that second does not count as shown.
pub(super) async fn card_time(c: &mut Conn, sent: &str) -> Result<Option<i64>> {
    sqlx::query_scalar("SELECT unixepoch(?)*1000")
        .bind(sent)
        .fetch_one(c)
        .await
        .map_err(unavailable)
}

/// The reply binder's own answer to `request` from `message`, if it recorded
/// one (an agent binding the same message gets it back as a duplicate).
pub(super) async fn bound_answer(
    c: &mut Conn,
    owner: &str,
    message: Uuid,
    request: LedgerRequestId,
) -> Result<Option<ResponseRef>> {
    let row: Option<(String, String)> = sqlx::query_as("SELECT r.id,r.validation FROM ledger_message_links l JOIN ledger_responses r ON r.id=l.response_id AND r.owner_id=l.owner_id WHERE l.owner_id=? AND l.message_id=? AND l.request_id=?")
        .bind(owner).bind(message.to_string()).bind(request.to_string())
        .fetch_optional(c).await.map_err(unavailable)?;
    row.map(|(id, validation)| {
        Ok(ResponseRef {
            id: LedgerResponseId(Uuid::parse_str(&id).map_err(unavailable)?),
            validation: ResponseValidation::parse(&validation).ok_or(ResourceError::Unavailable)?,
        })
    })
    .transpose()
}
