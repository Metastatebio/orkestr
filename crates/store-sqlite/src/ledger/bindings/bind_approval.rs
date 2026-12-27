//! Recording an approval or refusal that the owner typed in any wording.
//!
//! The agent says which request an owner message answers and how. The server
//! never takes the agent's word for the rest: the message must be the owner's
//! own (WhatsApp or the web composer), written after the request's current
//! text was shown, and must not say the opposite, name only other requests or
//! be a mere question. The owner's words are stored with the answer, and
//! `ledger_responses.source_message_id` names the message as proof.
//!
//! The message may stand in another conversation of the same owner, and it may
//! be older than the running turn: an answer that nobody recorded in time.
use super::bind::{names_request, Recorder};
use super::binding::discussion;
use super::binding_text::{approval_decision, body, request_numbers, unclipped_quote};
use super::command::Ctx;
use super::source::{task_input, NOT_OWNER, UNKNOWN};
use super::*;
use crate::intake::ReplyContext;
use crate::whatsapp_ingress::author_prefix;
use orkestr_v2_contracts::ReplyTo;

/// Words that make an answer cover requests it does not name.
const ALL: [&str; 23] = [
    "all",
    "both",
    "every",
    "everything",
    "rest",
    "others",
    "other",
    "alle",
    "alles",
    "allen",
    "beide",
    "beides",
    "andere",
    "anderen",
    "hepsi",
    "hepsini",
    "hepsine",
    "tümü",
    "tümünü",
    "tamamı",
    "ikisi",
    "ikisini",
    "diğerleri",
];

pub(super) async fn check(
    c: &mut Conn,
    ctx: &Ctx<'_>,
    request: &LedgerRequest,
    message: Uuid,
    value: &ResponseValue,
) -> Result<Recorder> {
    let ResponseValue::Approval {
        decision,
        action_digest,
        ..
    } = value
    else {
        return Err(ResourceError::Invalid);
    };
    let too_old = ResourceError::Conflict("ledger_source_too_old");
    let (home, label, input) = typed(c, &ctx.owner, message).await?;
    let Some(accepted) = input.accepted_ms else {
        return Err(too_old);
    };
    if !shown(c, ctx, request, &home, accepted).await? {
        return Err(too_old);
    }
    let words = body(&input.text).trim();
    let words = label
        .and_then(|label| words.strip_prefix(&author_prefix(&label)))
        .unwrap_or(words)
        .trim();
    let number = parse_request_ref(&request.short_ref).ok_or(ResourceError::Unavailable)?;
    let exact = decision_of(words, number);
    if exact.is_some_and(|said| said != *decision)
        || (*decision == ApprovalDecision::Approve && refuses(words, number))
        || only_asks(words)
    {
        return Err(ResourceError::Conflict("ledger_binding_unsupported"));
    }
    // A quoted question names its request too, in the revision it showed.
    let quote = input
        .context
        .as_ref()
        .and_then(ReplyContext::quote_ref)
        .filter(|quote| quote.is_own_reply && !quote.unavailable);
    if quoted_elsewhere(c, &ctx.owner, request, &input, quote).await? && !covers_all(words) {
        return Err(too_old);
    }
    // A bare "yes" speaks of the card it quotes. Other words may answer a whole
    // list whose clipped quote shows only one number.
    let quoted = quote
        .filter(|_| exact.is_some())
        .map_or("", |quote| unclipped_quote(&quote.text));
    let named = named_requests(c, request, &home, words, quoted, accepted).await?;
    if !named.is_empty() && !named.contains(&number) && !covers_all(words) {
        return Err(ResourceError::Conflict("ledger_binding_ambiguous"));
    }
    // A bare "yes" is one answer; it cannot approve a second request.
    if exact.is_some()
        && named.is_empty()
        && answered_other(c, &ctx.owner, message, request).await?
    {
        return Err(ResourceError::Conflict("ledger_binding_ambiguous"));
    }
    Ok(Recorder {
        channel: input.channel,
        source_message: Some(message),
        carrier: Some(carrier(c, ctx, request, message).await?),
        binding: Some(MessageBinding::AgentProposed),
        value: Some(ResponseValue::Approval {
            decision: *decision,
            action_digest: action_digest.clone(),
            note: one_line(words),
        }),
    })
}

/// The conversation of `message`, the name before the words of a group, and
/// the owner's own words.
async fn typed(
    c: &mut Conn,
    owner: &str,
    message: Uuid,
) -> Result<(String, Option<String>, OwnerInput)> {
    let home: String =
        sqlx::query_scalar("SELECT conversation_id FROM messages WHERE id=? AND owner_id=?")
            .bind(message.to_string())
            .bind(owner)
            .fetch_optional(&mut *c)
            .await
            .map_err(unavailable)?
            .ok_or(UNKNOWN)?;
    let found = owner_message(c, owner, &home, message).await?;
    if found.is_ledger_input() {
        return Err(ResourceError::Conflict("ledger_source_is_answer"));
    }
    let label = found.whatsapp_label().map(str::to_owned);
    let input = match task_input(c, message, &found).await? {
        Some(input) => input,
        // The current words of an edited message, cited by its edit notice.
        None => binding_input(c, owner, &home, message, found)
            .await?
            .ok_or(NOT_OWNER)?,
    };
    Ok((home, label, input))
}

/// Whether the owner saw the request's current text before `accepted`: its
/// published question, a reply of its conversation after it was opened (the
/// reply or its footer shows it), or a post that names it.
async fn shown(
    c: &mut Conn,
    ctx: &Ctx<'_>,
    request: &LedgerRequest,
    home: &str,
    accepted: i64,
) -> Result<bool> {
    let conversation = request.conversation_id.to_string();
    let revised: i64 = sqlx::query_scalar(
        "SELECT coalesce(max(occurred_ms),?) FROM ledger_events
         WHERE owner_id=? AND entity='request' AND entity_id=?
           AND event IN ('request.opened','request.revised')",
    )
    .bind(request.updated_ms)
    .bind(&ctx.owner)
    .bind(request.id.to_string())
    .fetch_one(&mut *c)
    .await
    .map_err(unavailable)?;
    if accepted <= revised {
        return Ok(false);
    }
    if let Some(source) = super::request_source::source(c, request, &ctx.owner).await? {
        let published: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM ledger_request_sources
             WHERE owner_id=? AND request_id=? AND request_revision=? AND created_ms<=?)",
        )
        .bind(&ctx.owner)
        .bind(request.id.to_string())
        .bind(request.revision)
        .bind(accepted)
        .fetch_one(&mut *c)
        .await
        .map_err(unavailable)?;
        let text =
            super::request_source::text(c, &ctx.owner, &conversation, &source.reference).await?;
        return Ok(published && text.is_some_and(|text| crate::digest(&text) == source.text_sha256));
    }
    let replied: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM production_acceptances a JOIN events e ON e.id=a.event_id
         WHERE a.owner_id=?1 AND a.conversation_id=?2
           AND CAST(ROUND(unixepoch(e.occurred_at,'subsec')*1000) AS INTEGER) BETWEEN ?3 AND ?4)",
    )
    .bind(&ctx.owner)
    .bind(&conversation)
    .bind(revised)
    .bind(accepted)
    .fetch_one(&mut *c)
    .await
    .map_err(unavailable)?;
    if replied {
        return Ok(true);
    }
    let posts: Vec<String> = sqlx::query_scalar(
        "SELECT text FROM conversation_posts
         WHERE owner_id=?1 AND conversation_id IN (?2,?3) AND created_ms BETWEEN ?4 AND ?5",
    )
    .bind(&ctx.owner)
    .bind(&conversation)
    .bind(home)
    .bind(revised)
    .bind(accepted)
    .fetch_all(&mut *c)
    .await
    .map_err(unavailable)?;
    Ok(posts
        .iter()
        .any(|text| names_request(text, &request.short_ref)))
}

/// The requests open at `accepted` that `words` name as `R-n`, or that the
/// quoted card names. A plain number counts for the request's own conversation
/// and in an answer from another one ("79 yes"), else it may be an amount.
async fn named_requests(
    c: &mut Conn,
    request: &LedgerRequest,
    home: &str,
    words: &str,
    quoted: &str,
    accepted: i64,
) -> Result<Vec<i64>> {
    let mut refs = request_numbers(words);
    refs.extend(request_numbers(quoted));
    let mut numbers = Vec::new();
    for word in words.split(|ch: char| !(ch.is_alphanumeric() || ch == '-')) {
        if let Ok(number) = word.trim_matches('-').parse::<i64>() {
            numbers.push(number);
        }
    }
    if refs.is_empty() && numbers.is_empty() {
        return Ok(refs);
    }
    let open: Vec<i64> = sqlx::query_scalar(
        "SELECT r.number FROM ledger_requests r WHERE r.owner_id=(SELECT owner_id FROM ledger_requests WHERE id=?1)
           AND (r.number IN (SELECT value FROM json_each(?2))
                OR r.number IN (SELECT value FROM json_each(?4)) AND (r.conversation_id=?5 OR ?5<>?6))
           AND (SELECT e.event FROM ledger_events e WHERE e.entity='request' AND e.entity_id=r.id AND e.occurred_ms<?3
                AND e.event IN ('request.opened','request.revised','request.responded','request.satisfied','request.declined',
                                'request.cancelled','request.expired','request.superseded')
                ORDER BY e.sequence DESC LIMIT 1) IN ('request.opened','request.revised')",
    )
    .bind(request.id.to_string())
    .bind(serde_json::to_string(&refs).map_err(unavailable)?)
    .bind(accepted)
    .bind(serde_json::to_string(&numbers).map_err(unavailable)?)
    .bind(request.conversation_id.to_string())
    .bind(home)
    .fetch_all(c)
    .await
    .map_err(unavailable)?;
    Ok(open)
}

/// Whether the message answers another question, or an older text of this one:
/// it quotes that question, or stands under its WhatsApp card.
async fn quoted_elsewhere(
    c: &mut Conn,
    owner: &str,
    request: &LedgerRequest,
    input: &OwnerInput,
    quote: Option<&ReplyTo>,
) -> Result<bool> {
    let number = parse_request_ref(&request.short_ref);
    if let Some(ReplyContext::Whatsapp { whatsapp, .. }) = &input.context {
        if whatsapp
            .items
            .iter()
            .any(|item| Some(item.number) == number && item.revision != request.revision)
        {
            return Ok(true);
        }
    }
    let Some(id) = quote.and_then(|quote| quote.message_id.as_deref()) else {
        return Ok(false);
    };
    let shown: Vec<(String, i64)> = sqlx::query_as(
        "SELECT request_id,request_revision FROM ledger_request_sources WHERE owner_id=? AND source_id=?",
    )
    .bind(owner)
    .bind(id)
    .fetch_all(c)
    .await
    .map_err(unavailable)?;
    Ok(!shown.is_empty() && !shown.contains(&(request.id.to_string(), request.revision)))
}

async fn answered_other(
    c: &mut Conn,
    owner: &str,
    message: Uuid,
    request: &LedgerRequest,
) -> Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM ledger_responses
         WHERE owner_id=? AND source_message_id=? AND request_id<>? AND validation='accepted')",
    )
    .bind(owner)
    .bind(message.to_string())
    .bind(request.id.to_string())
    .fetch_one(c)
    .await
    .map_err(unavailable)
}

/// `approval_decision`, where the request's number may stand without `R-`.
fn decision_of(words: &str, number: i64) -> Option<ApprovalDecision> {
    let plain = number.to_string();
    let words: String = words
        .split_inclusive(|ch: char| !(ch.is_alphanumeric() || ch == '-'))
        .map(|part| match part.strip_prefix(&plain) {
            Some(rest) if !rest.starts_with(|ch: char| ch.is_alphanumeric()) => {
                format!("R-{plain} {}", rest.trim_start_matches('-'))
            }
            _ => part.to_owned(),
        })
        .collect();
    approval_decision(&words, number)
}

/// "No, leave it." opens with a refusal and approves nothing after it;
/// "no problem, go ahead" does not.
fn refuses(words: &str, number: i64) -> bool {
    let mut parts = words
        .split([',', '.', '!', ';', '\n'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(|part| decision_of(part, number));
    parts.next().flatten() == Some(ApprovalDecision::Decline)
        && !parts.any(|part| part == Some(ApprovalDecision::Approve))
}

fn covers_all(words: &str) -> bool {
    let words = words.to_lowercase();
    words
        .split(|ch: char| !ch.is_alphanumeric())
        .any(|word| ALL.contains(&word))
}

/// A lone question or a remark is no decision ("Yes. When?" is one).
fn only_asks(words: &str) -> bool {
    let words = words.trim();
    let lone = words
        .strip_suffix('?')
        .is_some_and(|rest| !rest.trim_end_matches('?').contains(['.', '!', '?', '\n']));
    words.is_empty() || lone || discussion(&words.replace('?', ""))
}

/// The words as one line of at most `LEDGER_LINE_MAX` bytes.
fn one_line(words: &str) -> Option<String> {
    let line = words.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut end = line.len().min(LEDGER_LINE_MAX);
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    let line = line[..end].trim_end();
    valid_ledger_text(line, LEDGER_LINE_MAX).then(|| line.to_owned())
}

/// Which input carries the work that follows: the owner's message while the
/// running turn serves it, else the turn's own input, because an older
/// message or one of another conversation starts nothing here.
async fn carrier(
    c: &mut Conn,
    ctx: &Ctx<'_>,
    request: &LedgerRequest,
    message: Uuid,
) -> Result<Uuid> {
    let conversation = request.conversation_id.to_string();
    match super::source::served_owner_message(c, ctx.caller, &conversation, message).await {
        Ok(_) => Ok(message),
        Err(ResourceError::Conflict(_)) => match ctx.caller {
            Caller::Agent { input, .. } => Ok(*input),
            _ => Err(ResourceError::Invalid),
        },
        Err(error) => Err(error),
    }
}
