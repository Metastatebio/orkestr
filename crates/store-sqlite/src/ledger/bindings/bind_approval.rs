//! Recording an approval or refusal that the owner typed in any wording.
//!
//! The agent says which request an owner message answers and how. The server
//! never takes the agent's word for the rest: the message must be the owner's
//! own (Core's WhatsApp intake or the web composer), received after the
//! request's current text was shown, and must not say the opposite, name only
//! other requests, answer an older text or be a mere question. The owner's words are stored with the answer, and
//! `ledger_responses.source_message_id` names the message as proof.
//!
//! The message may stand in another conversation of the same owner, and it may
//! be older than the running turn: an answer that nobody recorded in time. The
//! agent of the chat where it stands may record it for the chat that asked,
//! which then gets the answer as an input of its own.
use super::bind::{names_request, Recorder};
use super::binding::discussion;
use super::binding_text::{approval_decision, body, request_numbers, unclipped_quote};
use super::command::Ctx;
use super::source::{task_input, NOT_OWNER, UNKNOWN};
use super::whatsapp::question_words;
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
const ONLY: [&str; 5] = ["only", "nur", "sadece", "yalnız", "yalnızca"];
const NOT: [&str; 8] = [
    "no", "not", "none", "nicht", "kein", "keine", "keinen", "hiç",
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
    let unsupported = ResourceError::Conflict("ledger_binding_unsupported");
    let Typed {
        home,
        label,
        input,
        received,
    } = typed(c, &ctx.owner, message).await?;
    let foreign = ctx.outside(&request.conversation_id.to_string());
    if foreign && ctx.outside(&home) {
        return Err(ResourceError::NotFound);
    }
    let revised = revised_ms(c, &ctx.owner, request).await?;
    if received <= revised || !shown(c, ctx, request, &home, &input, received, revised).await? {
        return Err(too_old);
    }
    let words = body(&input.text).trim();
    let words = label
        .and_then(|label| words.strip_prefix(&author_prefix(&label)))
        .unwrap_or(words)
        .trim();
    let number = parse_request_ref(&request.short_ref).ok_or(ResourceError::Unavailable)?;
    // The explicit web form says which text it answers.
    if let Some((named, revision, operation, value)) = super::binding_web::form(words) {
        if named == number {
            let said = match operation {
                "approve" => ApprovalDecision::Approve,
                "decline" => ApprovalDecision::Decline,
                _ => return Err(unsupported),
            };
            if revision != request.revision || value != action_digest {
                return Err(too_old);
            }
            if said != *decision {
                return Err(unsupported);
            }
        }
    }
    let exact = decision_of(words, number);
    if exact.is_some_and(|said| said != *decision)
        || contradicts(words, number, *decision)
        || (*decision == ApprovalDecision::Approve && refuses(words, number))
        || only_asks(words, number)
    {
        return Err(unsupported);
    }
    // A quoted question names its request too, in the revision it showed.
    let quote = input
        .context
        .as_ref()
        .and_then(ReplyContext::quote_ref)
        .filter(|quote| quote.is_own_reply && !quote.unavailable);
    if let Some(quote) = quote {
        let quoted = quoted_question(c, ctx, request, quote, revised).await?;
        if quoted == Quoted::Older || (quoted == Quoted::Other && !covers_all(words)) {
            return Err(too_old);
        }
    }
    // A bare "yes" speaks of the card it quotes. Other words may answer a whole
    // list whose clipped quote shows only one number.
    let quoted = quote
        .filter(|_| exact.is_some())
        .map_or("", |quote| unclipped_quote(&quote.text));
    let named = named_requests(c, request, &home, words, quoted, received).await?;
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
        // From another chat the answer becomes an input of the asking one.
        carrier: if foreign {
            None
        } else {
            Some(carrier(c, ctx, request, message).await?)
        },
        binding: Some(MessageBinding::AgentProposed),
        value: Some(ResponseValue::Approval {
            decision: *decision,
            action_digest: action_digest.clone(),
            note: one_line(words),
        }),
    })
}

/// A message that the owner typed.
struct Typed {
    /// The conversation it stands in.
    home: String,
    /// The name before the words of a group.
    label: Option<String>,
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
    let label = found.whatsapp_label().map(str::to_owned);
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
        sqlx::query_scalar(
            "SELECT CAST(w.observed_at_ms AS INTEGER) FROM whatsapp_ingress_events w
             JOIN whatsapp_ingress_bindings b ON b.binding_id=w.binding_id
               AND b.owner_id=?2 AND b.conversation_id=?3
             WHERE w.state='admitted' AND w.author_role='owner' AND (w.message_id=?1
               OR w.revision_id IN (SELECT id FROM message_revisions WHERE notice_message_id=?1))",
        )
        .bind(message.to_string())
        .bind(owner)
        .bind(&home)
        .fetch_optional(c)
        .await
        .map_err(unavailable)?
    };
    Ok(Typed {
        home,
        label,
        input,
        received: received.ok_or(NOT_OWNER)?,
    })
}

/// When the request got its current text.
async fn revised_ms(c: &mut Conn, owner: &str, request: &LedgerRequest) -> Result<i64> {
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
async fn shown(
    c: &mut Conn,
    ctx: &Ctx<'_>,
    request: &LedgerRequest,
    home: &str,
    input: &OwnerInput,
    received: i64,
    revised: i64,
) -> Result<bool> {
    let conversation = request.conversation_id.to_string();
    let source = super::request_source::source(c, request, &ctx.owner).await?;
    let published = match &source {
        Some(source) => {
            super::request_source::text(c, &ctx.owner, &conversation, &source.reference).await?
        }
        None => None,
    };
    // A send keeps its time in whole seconds.
    let sent: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT json_extract(s.action_json,'$.text') FROM whatsapp_sends s
         WHERE s.owner_id=?1 AND s.conversation_id IN (?2,?3) AND s.created_ms BETWEEN ?4 AND ?5
           AND EXISTS(SELECT 1 FROM whatsapp_send_attempts a JOIN whatsapp_send_evidence v ON v.attempt_id=a.attempt_id
             WHERE a.send_id=s.send_id AND v.outcome IN ('accepted','delivered','read') AND v.observed_ms<=?5)
         ORDER BY s.created_ms,s.sequence",
    )
    .bind(&ctx.owner)
    .bind(&conversation)
    .bind(home)
    .bind(revised - 999)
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
    let whatsapp = input.channel == LedgerChannel::Whatsapp;
    if whatsapp && on_whatsapp(c, &conversation, received, revised).await? {
        return Ok(false);
    }
    if let Some(source) = source {
        let created: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM ledger_request_sources
             WHERE owner_id=? AND request_id=? AND request_revision=? AND created_ms<=?)",
        )
        .bind(&ctx.owner)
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
    .bind(&ctx.owner)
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
    .bind(&ctx.owner)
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

#[derive(PartialEq)]
enum Quoted {
    /// This request, or nothing that says otherwise.
    This,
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
        return Ok(
            if asked.is_empty() || asked.contains(&(this.clone(), request.revision)) {
                Quoted::This
            } else if asked.iter().any(|(id, _)| *id == this) {
                Quoted::Older
            } else {
                Quoted::Other
            },
        );
    }
    let Some(sent) = quote.sent_at.as_deref() else {
        return Ok(Quoted::This);
    };
    let sent = super::binding::card_time(c, sent).await?;
    if sent.is_none_or(|sent| sent >= revised) {
        return Ok(Quoted::This);
    }
    let text = unclipped_quote(&quote.text);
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
    Ok(Quoted::This)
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
                    && ALL.contains(&lead[lead.len() - 2].as_str())))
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

/// "All", "both", "the others"; not "only 2, no others".
fn covers_all(words: &str) -> bool {
    let words = lower_words(words);
    !words.iter().any(|word| ONLY.contains(&word.as_str()))
        && words.iter().enumerate().any(|(at, word)| {
            ALL.contains(&word.as_str()) && !(at > 0 && NOT.contains(&words[at - 1].as_str()))
        })
}

/// A lone question or a remark is no decision; "Yes, can you send it now?" is.
fn only_asks(words: &str, number: i64) -> bool {
    let words = words.trim();
    let clauses: Vec<&str> = words
        .split_inclusive([',', '.', '!', '?', ';', ':', '\n'])
        .map(str::trim)
        .collect();
    if clauses
        .iter()
        .any(|clause| decision_of(clause, number).is_some())
    {
        return false;
    }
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
