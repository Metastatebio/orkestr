//! An answer the owner starts with the question's plain number ("12 - Monday").
//! It names an open question of its own chat, or one of another chat that the
//! daily list showed here. Else it is ordinary text.
use super::super::bind_answer::{quotes, revised_ms, shown};
use super::super::binding_text::{answer_text, dropped, leads};
use super::*;
use orkestr_v2_contracts::{InputAuthor, MessageInput};

/// What the words after the number say.
enum Said {
    Value(ResponseValue),
    /// The owner refuses the question: it closes without an answer.
    Refused,
}

impl Said {
    fn approves(&self) -> bool {
        matches!(
            self,
            Self::Value(ResponseValue::Approval {
                decision: ApprovalDecision::Approve,
                ..
            })
        )
    }
}

/// Whether a line whose number is not open is plainly an answer with a wrong
/// number ("23 - no", "23 - yes, send it"), not words about the other lines.
fn decided(words: &str, number: i64) -> bool {
    let first = words.split([' ', ',', '.', '!']).next().unwrap_or_default();
    !words.contains('\n')
        && (dropped(words)
            || approval_decision(words, number).is_some()
            || approval_decision(first, number) == Some(ApprovalDecision::Approve))
}

/// One question the message names, and what it says about it.
struct One {
    named: Named,
    request: Box<LedgerRequest>,
    said: Option<Said>,
    /// A question back about the question of another chat.
    asks: Option<String>,
}

pub(super) struct Answer {
    /// In the order of his lines.
    all: Vec<One>,
    /// The message is one line for one question, and names no other.
    single: bool,
    clear: bool,
}

impl Answer {
    /// The binder records at least one answer without the agent.
    pub(super) fn settles(&self) -> bool {
        self.clear && self.all.iter().any(|one| one.said.is_some())
    }
}

/// `None`: the words do not start with a number, or name no open question.
/// A quote of something else, a yes to an approval whose current text had not
/// arrived, or a numbered line that is no clear answer leaves it to the agent.
/// Several lines are several answers, each to a question shown here before; a
/// line that says nothing clear, or has a wrong number, does not stop the others.
/// Only a yes to an approval needs every other line to be clear and to have a
/// number: the line can be its condition.
pub(super) async fn read(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &str,
    conversation: &str,
    input: &OwnerInput,
    accepted: i64,
) -> Result<Option<Answer>> {
    let text = input.words().trim();
    let quote = input
        .context
        .as_ref()
        .and_then(ReplyContext::quote_ref)
        .filter(|quote| quote.is_own_reply && !quote.unavailable)
        .map(|quote| unclipped_quote(&quote.text));
    let leads = leads(text);
    if leads.len() > REFS_MAX {
        return Ok(None);
    }
    let mut lines = Vec::new();
    for (start, lead) in leads {
        let question = open(tx, owner, conversation, lead.number, accepted).await?;
        if question.is_some() || lines.is_empty() || lead.own_line() {
            lines.push((start, lead, question));
        }
    }
    let several = lines.len() > 1;
    let numbers: Vec<i64> = lines.iter().map(|(_, lead, _)| lead.number).collect();
    let ends: Vec<usize> = lines.iter().skip(1).map(|(start, ..)| *start).collect();
    let (mut clear, mut vague) = (true, false);
    let mut all: Vec<One> = Vec::new();
    for (at, (_, lead, question)) in lines.into_iter().enumerate() {
        let end = ends.get(at).copied().unwrap_or(text.len());
        let begin = lead.words.as_ptr() as usize - text.as_ptr() as usize;
        // A number alone on its line: its words would be those of the next line.
        let words = text.get(begin..end).unwrap_or_default().trim();
        let Some(question) = question else {
            vague |= !decided(words, lead.number);
            continue;
        };
        let Question {
            request,
            revision,
            here,
        } = question;
        let bare = lead.bare || lead.glued;
        let mut said = said(&request, words, bare);
        // "12 people" is a figure, "12 yes" an answer.
        if !several && ((bare && said.is_none()) || (lead.reference && here)) {
            return Ok(None);
        }
        let mut asks = said.is_none() && words.contains('?');
        let other = |n: &i64| *n != lead.number;
        let twice = numbers.iter().filter(|n| !other(n)).count() > 1;
        if twice || request_numbers(words).iter().any(other) {
            (said, asks, clear) = (None, false, several);
        }
        if let Some(quote) = quote.filter(|quote| !quotes(quote, &request) && !list(quote)) {
            (said, asks) = (None, false);
            clear &= request_numbers(quote).is_empty();
        }
        let approves = said.as_ref().is_some_and(Said::approves);
        // The list of another chat's question was checked when it was found.
        if here && (several || approves) {
            let revised = revised_ms(tx, owner, &request).await?;
            let channel = LedgerChannel::Whatsapp;
            let (home, at) = (conversation, accepted);
            if at <= revised || !shown(tx, owner, &request, home, channel, at, revised).await? {
                said = None;
            }
        }
        vague |= words.contains('\n') || (said.is_none() && !(asks && words.ends_with('?')));
        // What he wrote below his question is not for the other chat.
        let asked = words.rfind('?').and_then(|last| {
            let end = words[last..].find('\n').map_or(words.len(), |at| last + at);
            answer_text(&words[..end])
        });
        let named = Named {
            number: lead.number,
            request: request.id.0,
            revision,
            quoted: false,
        };
        all.push(One {
            named,
            request,
            said,
            asks: asked.filter(|_| asks && !here),
        });
    }
    if several && vague {
        for one in &mut all {
            one.said.take_if(|said| said.approves());
        }
    }
    Ok((!all.is_empty()).then_some(Answer {
        all,
        single: !several,
        clear,
    }))
}

/// Whether a quote of Core's message is the daily list. WhatsApp quotes it with the
/// prefix of the chat's replies in front of the title ("name: *Waiting for you*").
fn list(quote: &str) -> bool {
    let title = quote.lines().next().unwrap_or_default();
    title
        .trim_end_matches(['*', ' '])
        .strip_suffix(goals::LIST_HEADER.trim_matches('*'))
        .map(|before| before.trim_matches(['*', ' ']))
        .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with(':'))
}

/// An open question that a number in this chat means.
struct Question {
    request: Box<LedgerRequest>,
    revision: i64,
    /// Asked in this chat, not only listed in it.
    here: bool,
}

async fn open(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &str,
    conversation: &str,
    number: i64,
    accepted: i64,
) -> Result<Option<Question>> {
    let own = resolve(tx, owner, conversation, number, accepted, accepted).await?;
    let here = own.is_some();
    let found = match own {
        Some(own) => Some(own),
        None => listed(tx, owner, conversation, number, accepted).await?,
    };
    let Some((id, revision)) = found else {
        return Ok(None);
    };
    let request = load_request(tx, owner, id).await?;
    let open = request.state == RequestState::Open
        && request.expires_ms.is_none_or(|expires| expires > now_ms())
        && super::super::whatsapp::answerable(&request);
    Ok(open.then(|| Question {
        request: Box::new(request),
        revision,
        here,
    }))
}

/// The question `number` of another chat, if Core's own daily list with its
/// current text had reached this chat on WhatsApp before the message. A text of
/// an agent that looks like the list shows nothing: no one else can write a post
/// with its key. Request numbers are unique for the owner, so the number means
/// one question.
async fn listed(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &str,
    here: &str,
    number: i64,
    accepted: i64,
) -> Result<Option<(Uuid, i64)>> {
    let asked: Option<String> = sqlx::query_scalar(
        "SELECT conversation_id FROM ledger_requests WHERE owner_id=? AND number=? AND conversation_id<>?",
    )
    .bind(owner)
    .bind(number)
    .bind(here)
    .fetch_optional(&mut **tx)
    .await
    .map_err(unavailable)?;
    let Some(asked) = asked else {
        return Ok(None);
    };
    let Some(found) = resolve(tx, owner, &asked, number, accepted, accepted).await? else {
        return Ok(None);
    };
    let request = load_request(tx, owner, found.0).await?;
    let revised = revised_ms(tx, owner, &request).await?;
    let line = format!("{number} · ");
    // A long list goes out in parts. A send knows whole seconds only.
    let lists: Vec<String> = sqlx::query_scalar(
        "SELECT p.text FROM conversation_posts p
         WHERE p.owner_id=?1 AND p.conversation_id=?2 AND p.created_ms BETWEEN ?3 AND ?4
           AND p.request_key GLOB ?5
           AND EXISTS(SELECT 1 FROM whatsapp_sends s
             JOIN whatsapp_send_attempts a ON a.send_id=s.send_id
             JOIN whatsapp_send_evidence v ON v.attempt_id=a.attempt_id
             WHERE s.owner_id=?1 AND s.conversation_id=?2
               AND s.source_effect_id GLOB 'whatsapp-egress:post_weekly_overview:*'
               AND s.created_ms BETWEEN p.created_ms-999 AND ?4
               AND instr(char(10)||json_extract(s.action_json,'$.text'),char(10)||?6)>0
               AND v.outcome IN ('accepted','delivered','read') AND v.observed_ms<=?4)",
    )
    .bind(owner)
    .bind(here)
    .bind(revised)
    .bind(accepted)
    .bind(goals::list_keys())
    .bind(&line)
    .fetch_all(&mut **tx)
    .await
    .map_err(unavailable)?;
    let mut lines = lists.iter().flat_map(|text| text.lines());
    Ok(lines.any(|text| text.starts_with(&line)).then_some(found))
}

fn said(request: &LedgerRequest, words: &str, bare: bool) -> Option<Said> {
    let number = parse_request_ref(&request.short_ref)?;
    if refused(request, words) {
        return Some(Said::Refused);
    }
    let decision = approval_decision(words, number);
    let value = match request.kind {
        RequestKind::Approval => decision
            .zip(request.action.as_ref())
            .map(|(decision, action)| ResponseValue::Approval {
                decision,
                action_digest: action.digest.clone(),
                note: None,
            }),
        RequestKind::Choice => chosen(words, &request.options)
            .map(|option| ResponseValue::Choice { option, note: None }),
        // A question back is no answer: the agent reads it.
        _ if discussion(words) || (bare && decision.is_none()) => None,
        _ => answer_text(words).map(|text| ResponseValue::Text { text }),
    };
    value.map(Said::Value)
}

/// The words after a leading `R-n`, unless they ask something back.
pub(super) fn text(body: &str, words: &str) -> Option<ResponseValue> {
    (words != body && !discussion(words))
        .then(|| answer_text(words))
        .flatten()
        .map(|text| ResponseValue::Text { text })
}

/// Whether the words refuse a question that has no other way to say so. For
/// information they are its answer.
pub(super) fn refused(request: &LedgerRequest, words: &str) -> bool {
    dropped(words)
        && match request.kind {
            RequestKind::Approval => true,
            RequestKind::Choice => chosen(words, &request.options).is_none(),
            _ => false,
        }
}

/// Record each clear answer and hand each question back to the chat that asked.
/// The link names the first answer, else the first question that stays open.
pub(super) async fn bind(
    tx: &mut Transaction<'_, Sqlite>,
    candidate: &Candidate,
    answer: Answer,
) -> Result<Link> {
    if !answer.clear {
        return Ok(Link::unbound(MessageBinding::Ambiguous, None));
    }
    let (mut recorded, mut left) = (None, None);
    for one in answer.all {
        let request = one.named.request;
        if let Some(words) = &one.asks {
            pass_on(tx, candidate, &one.request, words).await?;
        }
        if one.said.is_some() {
            let mut point = Connection::begin(&mut **tx).await.map_err(unavailable)?;
            let link = record(&mut point, candidate, one).await?;
            let refused: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM ledger_responses WHERE id=? AND validation<>'accepted')",
            )
            .bind(link.response.map(|response| response.to_string()))
            .fetch_one(&mut *point)
            .await
            .map_err(unavailable)?;
            if answer.single || (!refused && link.binding == MessageBinding::ExplicitRef) {
                point.commit().await.map_err(unavailable)?;
                recorded.get_or_insert(link);
                continue;
            }
            point.rollback().await.map_err(unavailable)?;
        }
        left.get_or_insert(request);
    }
    Ok(recorded.unwrap_or_else(|| Link::unbound(MessageBinding::Ambiguous, left)))
}

/// The key of the input with the owner's words about a question of another chat.
pub(in crate::ledger) const PASSED_KEY: &str = "ledger-word:";

/// Hand the owner's question back to the chat that asked, as its input. It
/// answers nothing. An input that can't be queued is left to the agent here.
async fn pass_on(
    tx: &mut Transaction<'_, Sqlite>,
    candidate: &Candidate,
    request: &LedgerRequest,
    words: &str,
) -> Result<()> {
    use crate::intake::{admit_with_request_source_in, IntakeRoute};
    use orkestr_v2_application::{runtime::RuntimeStoreError, StoreError};
    let owner = OwnerId(Uuid::parse_str(&candidate.owner).map_err(unavailable)?);
    let chat = ConversationId(request.conversation_id);
    let input = MessageInput {
        client_message_id: format!("{PASSED_KEY}{}:{}", candidate.message, request.id),
        text: format!(
            "[Task ledger] The owner asks about {} (revision {}): {words}\n\n\
             This is no answer: nothing is recorded and the question stays open. \
             Reply to him in this chat.",
            request.short_ref, request.revision
        ),
    };
    // No room for it: the clear answers of the message still count.
    match crate::production_runtime::ensure_queue_capacity(tx, &owner).await {
        Ok(()) => {}
        Err(RuntimeStoreError::Busy) => return Ok(()),
        Err(error) => return Err(unavailable(error)),
    }
    let mut point = Connection::begin(&mut **tx).await.map_err(unavailable)?;
    let author = Some(InputAuthor::Owner);
    let route = IntakeRoute::Internal;
    let admitted = admit_with_request_source_in(
        &mut point, &owner, &chat, &input, None, None, None, author, None, None, false, route, None,
    )
    .await;
    let queued = match admitted {
        Ok(admission) if !admission.duplicate => {
            let receipt = &admission.receipt;
            crate::source_continuation::enqueue(&mut point, &owner, &chat, &input, receipt)
                .await
                .map(|()| receipt.message_id.to_string())
        }
        Ok(_) => Err(StoreError::Conflict),
        Err(error) => Err(error),
    };
    match queued {
        Ok(message) => {
            // The binder must not read it as a new reply of the owner.
            sqlx::query("INSERT INTO ledger_message_links(owner_id,message_id,conversation_id,binding,considered_ms) VALUES(?,?,?,'none',?)")
                .bind(&candidate.owner)
                .bind(message)
                .bind(chat.to_string())
                .bind(now_ms())
                .execute(&mut *point)
                .await
                .map_err(unavailable)?;
            point.commit().await.map_err(unavailable)
        }
        Err(StoreError::Unavailable) => Err(ResourceError::Unavailable),
        Err(_) => point.rollback().await.map_err(unavailable),
    }
}

async fn record(tx: &mut Transaction<'_, Sqlite>, candidate: &Candidate, one: One) -> Result<Link> {
    match one.said {
        Some(Said::Value(value)) => apply(tx, candidate, one.named, value).await,
        _ => close(tx, candidate, one.named, &one.request).await,
    }
}

/// Close a refused question: an approval is declined, a choice takes its
/// option "decline" or is cancelled.
pub(super) async fn close(
    tx: &mut Transaction<'_, Sqlite>,
    candidate: &Candidate,
    named: Named,
    request: &LedgerRequest,
) -> Result<Link> {
    let value = match &request.action {
        Some(action) if request.kind == RequestKind::Approval => Some(ResponseValue::Approval {
            decision: ApprovalDecision::Decline,
            action_digest: action.digest.clone(),
            note: None,
        }),
        _ => request
            .options
            .iter()
            .find(|option| option.key == "decline")
            .map(|option| ResponseValue::Choice {
                option: option.key.clone(),
                note: None,
            }),
    };
    if let Some(value) = value {
        return apply(tx, candidate, named, value).await;
    }
    let binding = MessageBinding::ExplicitRef;
    let caller = Caller::Owner {
        owner: OwnerId(Uuid::parse_str(&candidate.owner).map_err(unavailable)?),
        channel: LedgerChannel::Whatsapp,
        source_message: Some(candidate.message),
        binding: Some(binding),
    };
    let envelope = LedgerCommandEnvelope {
        command_id: format!("bind:{}:{}", named.request, candidate.message),
        command: LedgerCommand::RequestCancel(RequestCancel {
            request_id: request.id,
            reason: None,
            expected_request_revision: Some(named.revision),
        }),
    };
    run(tx, candidate, named, binding, &caller, &envelope).await
}
