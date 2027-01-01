//! Recording an answer that the owner typed in any wording.
//!
//! The agent says which request an owner message answers and how. The server
//! never takes the agent's word for the rest: the message must be the owner's
//! own (Core's WhatsApp intake or the web composer), received after the
//! request's current text was shown, and must not say the opposite, name only
//! other requests or answer an older text. The owner's words are stored with
//! the answer, and `ledger_responses.source_message_id` names the message as
//! proof. WhatsApp knows whole seconds only: what happened in the second of a
//! change does not count for the changed text.
//!
//! The message may be older than the running turn: an answer that nobody
//! recorded in time. An approval may also stand in another conversation of the
//! same owner. The agent of the chat where it stands may record it for the chat
//! that asked, which then gets the answer as an input of its own.
//!
//! Any other question needs an answer in its own chat. With several questions
//! open there, a bare "Go" that points to none of them answers only the one
//! that the chat asked last.
use super::bind::{names_request, Recorder};
use super::binding_text::{
    after_leading_ref, approval_decision, owner_words, request_numbers, unclipped_quote,
};
use super::command::Ctx;
use super::rows::load_request;
use super::source::{received_ms, task_input, NOT_OWNER, UNKNOWN};
use super::whatsapp::question_words;
use super::*;
use crate::intake::ReplyContext;
use orkestr_v2_contracts::ReplyTo;

/// Before or after a number: this one is left out ("all except 2", "2 hariç").
const EXCEPT: [&str; 10] = [
    "except",
    "not",
    "without",
    "außer",
    "ausser",
    "nicht",
    "ohne",
    "hariç",
    "haric",
    "dışında",
];

pub(super) async fn check(
    c: &mut Conn,
    ctx: &Ctx<'_>,
    request: &LedgerRequest,
    message: Uuid,
    value: &ResponseValue,
    covers_several: bool,
) -> Result<Recorder> {
    if !value.fits(request.kind) {
        return Err(ResourceError::Invalid);
    }
    let approval = match value {
        ResponseValue::Approval {
            decision,
            action_digest,
            ..
        } => Some((*decision, action_digest)),
        _ => None,
    };
    let too_old = ResourceError::Conflict("ledger_source_too_old");
    let unsupported = ResourceError::Conflict("ledger_binding_unsupported");
    let Typed {
        home,
        input,
        received,
    } = typed(c, &ctx.owner, message).await?;
    let foreign = ctx.outside(&request.conversation_id.to_string());
    if foreign && ctx.outside(&home) {
        return Err(ResourceError::NotFound);
    }
    if approval.is_none() && home != request.conversation_id.to_string() {
        return Err(UNKNOWN);
    }
    let revised = revised_ms(c, &ctx.owner, request).await?;
    if received <= revised
        || !shown(
            c,
            &ctx.owner,
            request,
            &home,
            input.channel,
            received,
            revised,
        )
        .await?
    {
        return Err(too_old);
    }
    let mut words = input.words().trim();
    let number = parse_request_ref(&request.short_ref).ok_or(ResourceError::Unavailable)?;
    // The explicit web form says which text it answers.
    let form = super::binding_web::form(words).filter(|(named, ..)| *named == number);
    if let Some((_, revision, operation, said)) = form {
        if revision != request.revision || approval.is_some_and(|(_, digest)| said != digest) {
            return Err(too_old);
        }
        let same = match (super::binding_web::value(request, operation, said), value) {
            (
                Some(ResponseValue::Approval { decision: said, .. }),
                ResponseValue::Approval { decision, .. },
            ) => said == *decision,
            (
                Some(ResponseValue::Choice { option: said, .. }),
                ResponseValue::Choice { option, .. },
            ) => said == *option,
            (Some(ResponseValue::Text { .. }), ResponseValue::Text { .. }) => {
                words = said;
                true
            }
            _ => false,
        };
        if !same {
            return Err(unsupported);
        }
    }
    let exact = decision_of(words, number);
    let otherwise = match approval {
        Some((decision, _)) => {
            exact.is_some_and(|said| said != decision)
                || contradicts(words, number, decision)
                || (decision == ApprovalDecision::Approve && refuses(words, number))
        }
        None => form.is_none() && says_otherwise(request, value, words, number),
    };
    if otherwise {
        return Err(unsupported);
    }
    // A quoted question names its request too, in the revision it showed.
    let quote = input
        .context
        .as_ref()
        .and_then(ReplyContext::quote_ref)
        .filter(|quote| quote.is_own_reply && !quote.unavailable);
    let mut points_here = form.is_some();
    if let Some(quote) = quote {
        let quoted = quoted_question(c, ctx, request, quote, revised).await?;
        points_here |= quoted == Quoted::This;
        if quoted == Quoted::Older {
            return Err(too_old);
        }
        if quoted == Quoted::Other && !covers_several {
            return Err(ResourceError::Conflict("ledger_binding_ambiguous"));
        }
    }
    // A bare "yes" speaks of the card it quotes. Other words may answer a whole
    // list whose clipped quote shows only one number.
    let quoted = quote
        .filter(|_| exact.is_some() || approval.is_none())
        .map_or("", |quote| unclipped_quote(&quote.text));
    let mut named = named_requests(c, request, &home, words, quoted, received).await?;
    if approval.is_none() {
        // "3 days" may be the answer itself: a plain number names a question
        // only in front of other words, and another one only for a choice
        // whose options do not have it ("118 go").
        let mut said = lower_words(words);
        let first = (said.len() > 1).then(|| said.swap_remove(0));
        let first = first.and_then(|word| word.parse::<i64>().ok());
        let in_answer = |name: i64| match value {
            ResponseValue::Choice { .. } => request.options.iter().any(|of| {
                plain_numbers(&of.key).contains(&name) || plain_numbers(&of.label).contains(&name)
            }),
            _ => true,
        };
        let leads = |name: i64| first == Some(name) && (name == number || !in_answer(name));
        let refs = [request_numbers(words), request_numbers(quoted)].concat();
        named.retain(|name| refs.contains(name) || leads(*name));
    }
    if !named.is_empty() && !named.contains(&number) && !covers_several {
        return Err(ResourceError::Conflict("ledger_binding_ambiguous"));
    }
    if approval.is_none() {
        let open = open_at(c, ctx, request, &home, received).await?;
        let mut others = open.iter().filter(|other| other.id != request.id);
        let quotes_other = others.any(|other| quotes(quoted, other));
        if quotes_other && !points_here && !named.contains(&number) && !covers_several {
            return Err(ResourceError::Conflict("ledger_binding_ambiguous"));
        }
        let points_here = named == [number]
            || (points_here && named.len() < 2 && !quotes_other)
            || request_numbers(words).contains(&number);
        if !points_here
            && is_bare(words)
            && !asked_last(c, ctx, request, &open, &input, received).await?
        {
            return Err(ResourceError::Conflict("ledger_binding_ambiguous"));
        }
    }
    // A message settles one request, unless the agent says that it clearly
    // covers several.
    let already_used = if covers_several {
        None
    } else {
        answered_other(c, &ctx.owner, message, request).await?
    };
    // The owner's words, never the agent's.
    let value = match value {
        ResponseValue::Approval {
            decision,
            action_digest,
            ..
        } => ResponseValue::Approval {
            decision: *decision,
            action_digest: action_digest.clone(),
            note: one_line(words),
        },
        ResponseValue::Choice { option, .. } => ResponseValue::Choice {
            option: option.clone(),
            note: one_line(words),
        },
        ResponseValue::Text { .. } => ResponseValue::Text {
            text: owner_words(words, Some(number)).ok_or(unsupported)?,
        },
    };
    Ok(Recorder {
        channel: input.channel,
        source_message: Some(message),
        // From another chat the answer becomes an input of the asking one.
        carrier: if foreign {
            None
        } else {
            Some(carrier(c, ctx, request, message).await?)
        },
        binding: Some(MessageBinding::AgentProposed),
        value: Some(value),
        already_used,
    })
}

/// A message that the owner typed.
struct Typed {
    /// The conversation it stands in.
    home: String,
    input: OwnerInput,
    /// When it arrived, not when a waiting input was admitted.
    received: i64,
}

/// Only Core's WhatsApp intake and the web composer prove that the owner typed
/// a message. A service session (a connector, the former adapter) does not.
async fn typed(c: &mut Conn, owner: &str, message: Uuid) -> Result<Typed> {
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
    let input = match task_input(c, message, &found).await? {
        Some(input) => input,
        // The current words of an edited message, cited by its edit notice.
        None => binding_input(c, owner, &home, message, found)
            .await?
            .ok_or(NOT_OWNER)?,
    };
    let received = if input.channel == LedgerChannel::Web {
        input.accepted_ms
    } else {
        received_ms(c, owner, &home, message).await?
    };
    Ok(Typed {
        home,
        input,
        received: received.ok_or(NOT_OWNER)?,
    })
}

/// When the request got its current text.
pub(super) async fn revised_ms(c: &mut Conn, owner: &str, request: &LedgerRequest) -> Result<i64> {
    sqlx::query_scalar(
        "SELECT coalesce(max(occurred_ms),?) FROM ledger_events
         WHERE owner_id=? AND entity='request' AND entity_id=?
           AND event IN ('request.opened','request.revised')",
    )
    .bind(request.updated_ms)
    .bind(owner)
    .bind(request.id.to_string())
    .fetch_one(c)
    .await
    .map_err(unavailable)
}

/// Whether the owner saw the request's current text before `received`. In a
/// chat on WhatsApp that is a message which WhatsApp had taken by then and
/// which names the request, holds its question or lists it in its footer. The
/// web shows an open request itself, so there Core's own record is enough: its
/// question, a reply of its conversation, or a post that names it.
pub(super) async fn shown(
    c: &mut Conn,
    owner: &str,
    request: &LedgerRequest,
    home: &str,
    channel: LedgerChannel,
    received: i64,
    revised: i64,
) -> Result<bool> {
    let conversation = request.conversation_id.to_string();
    let source = super::request_source::source(c, request, owner).await?;
    let published = match &source {
        Some(source) => {
            super::request_source::text(c, owner, &conversation, &source.reference).await?
        }
        None => None,
    };
    // A send keeps its time in whole seconds. The first text of a request
    // often goes out in the second that opens it, and there is no older one.
    let since = if request.revision == 1 {
        revised / 1000 * 1000
    } else {
        revised + 1
    };
    let sent: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT json_extract(s.action_json,'$.text') FROM whatsapp_sends s
         WHERE s.owner_id=?1 AND s.conversation_id IN (?2,?3) AND s.created_ms BETWEEN ?4 AND ?5
           AND EXISTS(SELECT 1 FROM whatsapp_send_attempts a JOIN whatsapp_send_evidence v ON v.attempt_id=a.attempt_id
             WHERE a.send_id=s.send_id AND v.outcome IN ('accepted','delivered','read') AND v.observed_ms<=?5)
         ORDER BY s.created_ms,s.sequence",
    )
    .bind(owner)
    .bind(&conversation)
    .bind(home)
    .bind(since)
    .bind(received)
    .fetch_all(&mut *c)
    .await
    .map_err(unavailable)?;
    // A long text goes out in parts.
    let sent = sent.into_iter().flatten().collect::<Vec<_>>().join("\n");
    if shows(&sent, request)
        || published.as_deref().is_some_and(|text| {
            let start: String = question_words(text).chars().take(200).collect();
            question_words(&sent).contains(&start)
        })
    {
        return Ok(true);
    }
    let whatsapp = channel == LedgerChannel::Whatsapp;
    if whatsapp && on_whatsapp(c, &conversation, received, revised).await? {
        return Ok(false);
    }
    if let Some(source) = source {
        let created: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM ledger_request_sources
             WHERE owner_id=? AND request_id=? AND request_revision=? AND created_ms<=?)",
        )
        .bind(owner)
        .bind(request.id.to_string())
        .bind(request.revision)
        .bind(received)
        .fetch_one(&mut *c)
        .await
        .map_err(unavailable)?;
        return Ok(
            created && published.is_some_and(|text| crate::digest(&text) == source.text_sha256)
        );
    }
    let replied: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM production_acceptances a JOIN events e ON e.id=a.event_id
         WHERE a.owner_id=?1 AND a.conversation_id=?2
           AND CAST(ROUND(unixepoch(e.occurred_at,'subsec')*1000) AS INTEGER) BETWEEN ?3 AND ?4)",
    )
    .bind(owner)
    .bind(&conversation)
    .bind(revised)
    .bind(received)
    .fetch_one(&mut *c)
    .await
    .map_err(unavailable)?;
    if replied {
        return Ok(true);
    }
    let home = if whatsapp && on_whatsapp(c, home, received, revised).await? {
        &conversation
    } else {
        home
    };
    let posts: Vec<String> = sqlx::query_scalar(
        "SELECT text FROM conversation_posts
         WHERE owner_id=?1 AND conversation_id IN (?2,?3) AND created_ms BETWEEN ?4 AND ?5",
    )
    .bind(owner)
    .bind(&conversation)
    .bind(home)
    .bind(revised)
    .bind(received)
    .fetch_all(&mut *c)
    .await
    .map_err(unavailable)?;
    Ok(posts.iter().any(|text| shows(text, request)))
}

/// Whether Core sent this chat to WhatsApp by `received`, and already owned
/// WhatsApp when the request got its text: else no send can prove anything.
async fn on_whatsapp(
    c: &mut Conn,
    conversation: &str,
    received: i64,
    revised: i64,
) -> Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM whatsapp_sends WHERE conversation_id=?1 AND created_ms<=?2)
           AND coalesce((SELECT min(created_ms) FROM whatsapp_sends)<=?3,0)",
    )
    .bind(conversation)
    .bind(received)
    .bind(revised)
    .fetch_one(c)
    .await
    .map_err(unavailable)
}

/// Whether `text` names the request, holds its question, or has its footer line.
fn shows(text: &str, request: &LedgerRequest) -> bool {
    let line = parse_request_ref(&request.short_ref).map(|number| format!("{number} · "));
    names_request(text, &request.short_ref)
        || question_words(text).contains(&question_words(&request.question))
        || line.is_some_and(|line| text.lines().any(|text| text.starts_with(&line)))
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
    let numbers = plain_numbers(words);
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

#[derive(PartialEq)]
enum Quoted {
    This,
    /// Nothing says which one.
    Unknown,
    /// This request with an earlier text.
    Older,
    /// The question of another request.
    Other,
}

/// Which question the quoted text asked. WhatsApp's quote has no message id,
/// but the time of its send; a text from before the request's current one that
/// shows it answers the older text.
async fn quoted_question(
    c: &mut Conn,
    ctx: &Ctx<'_>,
    request: &LedgerRequest,
    quote: &ReplyTo,
    revised: i64,
) -> Result<Quoted> {
    if let Some(id) = quote.message_id.as_deref() {
        let asked: Vec<(String, i64)> = sqlx::query_as(
            "SELECT request_id,request_revision FROM ledger_request_sources WHERE owner_id=? AND source_id=?",
        )
        .bind(&ctx.owner)
        .bind(id)
        .fetch_all(c)
        .await
        .map_err(unavailable)?;
        let this = request.id.to_string();
        return Ok(if asked == [(this.clone(), request.revision)] {
            Quoted::This
        } else if asked.is_empty() || asked.contains(&(this.clone(), request.revision)) {
            Quoted::Unknown
        } else if asked.iter().any(|(id, _)| *id == this) {
            Quoted::Older
        } else {
            Quoted::Other
        });
    }
    let text = unclipped_quote(&quote.text);
    let current = if quotes(text, request) {
        Quoted::This
    } else {
        Quoted::Unknown
    };
    let Some(sent) = quote.sent_at.as_deref() else {
        return Ok(current);
    };
    let sent = super::binding::card_time(c, sent).await?;
    if request.revision == 1 || sent.is_none_or(|sent| sent > revised) {
        return Ok(current);
    }
    if shows(text, request) {
        return Ok(Quoted::Older);
    }
    let earlier: Vec<(String, String)> = sqlx::query_as(
        "SELECT source_kind,source_id FROM ledger_request_sources
         WHERE owner_id=? AND request_id=? AND request_revision<?",
    )
    .bind(&ctx.owner)
    .bind(request.id.to_string())
    .bind(request.revision)
    .fetch_all(&mut *c)
    .await
    .map_err(unavailable)?;
    let quoted = question_words(text);
    for (kind, id) in earlier {
        let source = RequestSourceRef {
            kind: super::request_source::kind(&kind)?,
            id: Uuid::parse_str(&id).map_err(unavailable)?,
        };
        let asked = super::request_source::text(
            c,
            &ctx.owner,
            &request.conversation_id.to_string(),
            &source,
        )
        .await?;
        if asked.is_some_and(|asked| question_words(&asked).contains(&quoted)) {
            return Ok(Quoted::Older);
        }
    }
    Ok(Quoted::Unknown)
}

/// Whether the quoted text is this question, also when the quote is clipped.
pub(super) fn quotes(quoted: &str, request: &LedgerRequest) -> bool {
    let words = question_words(quoted);
    shows(quoted, request)
        || (words.split_whitespace().count() > 2
            && question_words(&request.question).contains(&words))
}

/// The questions of the chat that were open at `received`, the last one first.
/// Core's own questions do not count.
async fn open_at(
    c: &mut Conn,
    ctx: &Ctx<'_>,
    request: &LedgerRequest,
    home: &str,
    received: i64,
) -> Result<Vec<LedgerRequest>> {
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT r.id FROM ledger_requests r
         JOIN ledger_events e ON e.sequence=(SELECT v.sequence FROM ledger_events v
           WHERE v.entity='request' AND v.entity_id=r.id AND v.occurred_ms<?3
             AND v.event IN ('request.opened','request.revised','request.responded','request.satisfied','request.declined',
                             'request.cancelled','request.expired','request.superseded')
           ORDER BY v.sequence DESC LIMIT 1)
         WHERE r.owner_id=?1 AND r.conversation_id=?2 AND r.addressee='owner'
           AND e.event IN ('request.opened','request.revised')
         ORDER BY e.sequence DESC",
    )
    .bind(&ctx.owner)
    .bind(home)
    .bind(received)
    .fetch_all(&mut *c)
    .await
    .map_err(unavailable)?;
    let mut open = Vec::new();
    for id in ids {
        let id = Uuid::parse_str(&id).map_err(unavailable)?;
        let found = load_request(c, &ctx.owner, id).await?;
        if found.id == request.id || !super::system_limits::chat_decides(&found.request_key) {
            open.push(found);
        }
    }
    Ok(open)
}

/// Whether this question was the last one that the owner had seen in its chat
/// at `received`, of those still `open` then.
async fn asked_last(
    c: &mut Conn,
    ctx: &Ctx<'_>,
    request: &LedgerRequest,
    open: &[LedgerRequest],
    input: &OwnerInput,
    received: i64,
) -> Result<bool> {
    let home = request.conversation_id.to_string();
    for newer in open.iter().take_while(|other| other.id != request.id) {
        let revised = revised_ms(c, &ctx.owner, newer).await?;
        // A text changed since then is no longer known: it counts as seen.
        if received <= revised
            || shown(
                c,
                &ctx.owner,
                newer,
                &home,
                input.channel,
                received,
                revised,
            )
            .await?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Words that only agree or refuse, and say nothing of the matter ("Go").
const BARE: [&str; 50] = [
    "ahead",
    "alles",
    "alright",
    "approve",
    "approved",
    "continue",
    "correct",
    "das",
    "decline",
    "declined",
    "devam",
    "do",
    "es",
    "et",
    "evet",
    "fine",
    "genehmigt",
    "gerne",
    "go",
    "good",
    "great",
    "gut",
    "hayır",
    "it",
    "ja",
    "klar",
    "los",
    "mach",
    "nein",
    "no",
    "ok",
    "okay",
    "olur",
    "onay",
    "passt",
    "peki",
    "perfect",
    "proceed",
    "reject",
    "so",
    "start",
    "sure",
    "tamam",
    "that",
    "this",
    "yap",
    "yeah",
    "yep",
    "yes",
    "yok",
];

fn is_bare(words: &str) -> bool {
    lower_words(words)
        .iter()
        .all(|word| BARE.contains(&word.as_str()) || POLITE.contains(&word.as_str()))
}

/// Whether `text` has the option's label or key as whole words. A key of one
/// letter counts only at the end of a clause ("take b"): "a" is also a word.
fn mentions(text: &str, option: &RequestOption) -> bool {
    let has = |phrase: &str| {
        let (text, phrase) = (lower_words(text), lower_words(phrase));
        !phrase.is_empty() && text.windows(phrase.len()).any(|part| part == phrase)
    };
    if option.key.chars().count() > 1 {
        return has(&option.key) || has(&option.label);
    }
    let key = option.key.to_lowercase();
    has(&option.label)
        || text.split(['.', ',', ';', '!', '?', '\n']).any(|clause| {
            let mut clause = lower_words(clause);
            clause.retain(|word| !POLITE.contains(&word.as_str()));
            clause.last() == Some(&key)
        })
}

/// Whether the words cannot be this answer: only a question back, only the
/// name of another option, or a refusal where the agent read "as recommended".
fn says_otherwise(
    request: &LedgerRequest,
    value: &ResponseValue,
    words: &str,
    number: i64,
) -> bool {
    let words = after_leading_ref(words, number).trim();
    let asks_back = words
        .strip_suffix('?')
        .is_some_and(|words| !words.contains(['.', ',', ';', '!', '?', '\n']));
    let ResponseValue::Choice { option, .. } = value else {
        return asks_back;
    };
    let plain = |text: &str| {
        let mut words = lower_words(text);
        words.retain(|word| !POLITE.contains(&word.as_str()));
        words
    };
    let said = plain(words);
    let names = |of: &RequestOption| said == plain(&of.key) || said == plain(&of.label);
    let (mut chosen, mut other) = (false, false);
    for of in &request.options {
        if mentions(words, of) {
            chosen |= &of.key == option;
            other |= &of.key != option;
        }
    }
    let refused =
        decision_of(words, number) == Some(ApprovalDecision::Decline) || refuses(words, number);
    (asks_back && (other || !chosen))
        || (!chosen && request.options.iter().any(names))
        || (!chosen && refused && request.recommended.as_ref() == Some(option))
}

async fn answered_other(
    c: &mut Conn,
    owner: &str,
    message: Uuid,
    request: &LedgerRequest,
) -> Result<Option<i64>> {
    sqlx::query_scalar(
        "SELECT q.number FROM ledger_responses r JOIN ledger_requests q ON q.id=r.request_id
         WHERE r.owner_id=? AND r.source_message_id=? AND r.request_id<>? AND r.validation='accepted'
         ORDER BY r.created_ms LIMIT 1",
    )
    .bind(owner)
    .bind(message.to_string())
    .bind(request.id.to_string())
    .fetch_optional(c)
    .await
    .map_err(unavailable)
}

/// Politeness around a decision changes nothing ("no thanks", "ja bitte").
const POLITE: [&str; 11] = [
    "please",
    "thanks",
    "thank",
    "you",
    "bitte",
    "danke",
    "lütfen",
    "teşekkürler",
    "teşekkür",
    "ederim",
    "sağol",
];

/// `approval_decision`, where the request's number may stand without `R-`,
/// with polite words and two more ways to say no.
fn decision_of(words: &str, number: i64) -> Option<ApprovalDecision> {
    let plain = number.to_string();
    let words: String = words
        .split_inclusive(|ch: char| !(ch.is_alphanumeric() || ch == '-'))
        .map(|part| {
            let word = part.trim_end_matches(|ch: char| !ch.is_alphanumeric());
            let lower = word.to_lowercase();
            if POLITE.contains(&lower.as_str()) {
                return part[word.len()..].to_owned();
            }
            if ["nope", "yok"].contains(&lower.as_str()) {
                return format!("no{}", &part[word.len()..]);
            }
            match part.strip_prefix(&plain) {
                Some(rest) if !rest.starts_with(|ch: char| ch.is_alphanumeric()) => {
                    format!("R-{plain} {}", rest.trim_start_matches('-'))
                }
                _ => part.to_owned(),
            }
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

/// Numbers that stand alone in the words, such as the 79 of "79 yes".
pub(super) fn plain_numbers(words: &str) -> Vec<i64> {
    words
        .split(|ch: char| !(ch.is_alphanumeric() || ch == '-'))
        .filter_map(|word| word.trim_matches('-').parse().ok())
        .collect()
}

/// Each number in `words` with its place: `2`, `R-2`.
fn numbered(words: &str) -> Vec<(usize, usize, i64)> {
    let mut found = Vec::new();
    let mut end = 0;
    while let Some(start) = words[end..].find(char::is_alphanumeric).map(|at| at + end) {
        let run = |from: usize| {
            words[from..]
                .find(|ch: char| !ch.is_alphanumeric())
                .map_or(words.len(), |at| at + from)
        };
        end = run(start);
        if words[start..end].eq_ignore_ascii_case("r") && words[end..].starts_with('-') {
            end = run(end + 1);
        }
        let word = &words[start..end];
        if let Some(number) = parse_request_ref(word).or_else(|| word.parse().ok()) {
            found.push((start, end, number));
        }
    }
    found
}

fn lower_words(text: &str) -> Vec<String> {
    text.split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Whether the words addressed to the request say the opposite of `decision`:
/// the "no" of "1- yes 2- no" or of "yes to 1, no to 2" for request 2, or
/// "all except 2". Only what is plain; the agent reads the rest.
fn contradicts(words: &str, number: i64, decision: ApprovalDecision) -> bool {
    let said = |clause: &str| {
        const JOINTS: [&str; 14] = [
            "and", "but", "to", "for", "on", "is", "und", "aber", "zu", "für", "bei", "ist", "ve",
            "ama",
        ];
        let clause = lower_words(clause);
        let clause: Vec<_> = clause
            .iter()
            .filter(|word| !JOINTS.contains(&word.as_str()))
            .map(String::as_str)
            .collect();
        decision_of(&clause.join(" "), number)
    };
    let places = numbered(words);
    let (mut same, mut opposite) = (false, false);
    for (at, (start, end, _)) in places.iter().enumerate().filter(|(_, p)| p.2 == number) {
        let before = &words[at.checked_sub(1).map_or(0, |last| places[last].1)..*start];
        let after = &words[*end..places.get(at + 1).map_or(words.len(), |next| next.0)];
        let lead = lower_words(before);
        let last = lead.last().map_or("", String::as_str);
        let next = lower_words(after);
        if decision == ApprovalDecision::Approve
            && (EXCEPT[..7].contains(&last)
                || next
                    .first()
                    .is_some_and(|word| EXCEPT[7..].contains(&word.as_str()))
                || (last == "but"
                    && lead.len() > 1
                    && ["all", "both", "everything"].contains(&lead[lead.len() - 2].as_str())))
        {
            return true;
        }
        let clause = if ["to", "for", "on", "zu", "für", "bei"].contains(&last) {
            before
        } else {
            after
        };
        match said(clause) {
            Some(said) if said == decision => same = true,
            Some(_) => opposite = true,
            None => {}
        }
    }
    opposite && !same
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
