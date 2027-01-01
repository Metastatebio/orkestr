//! An answer the owner starts with the question's plain number ("12 - Monday").
//! It names an open question of its own chat, or it is ordinary text.
use super::super::binding_text::{answer_text, dropped, leads};
use super::*;

/// What the words after the number say.
enum Said {
    Value(ResponseValue),
    /// The owner refuses the question: it closes without an answer.
    Refused,
}

pub(super) struct Answer {
    /// `None`: the message names more than one question.
    one: Option<(Named, Box<LedgerRequest>, Option<Said>)>,
}

impl Answer {
    /// The binder records it without the agent.
    pub(super) fn settles(&self) -> bool {
        matches!(&self.one, Some((_, _, Some(_))))
    }
}

/// `None`: the words do not start with the number of an open question.
pub(super) async fn read(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &str,
    conversation: &str,
    words: &str,
    accepted: i64,
) -> Result<Option<Answer>> {
    let mut one = None;
    let mut others = false;
    for lead in leads(words) {
        let number = lead.number;
        let found = resolve(tx, owner, conversation, number, accepted, accepted).await?;
        let request = match found {
            Some((id, _)) => Some(load_request(tx, owner, id).await?),
            None => None,
        };
        let request = request.filter(|request| {
            request.state == RequestState::Open
                && request.expires_ms.is_none_or(|expires| expires > now_ms())
                && super::super::whatsapp::answerable(request)
        });
        let (Some((id, revision)), Some(request)) = (found, request) else {
            if one.is_none() {
                return Ok(None);
            }
            continue;
        };
        if one.is_some() {
            others = true;
            break;
        }
        let said = said(&request, lead.words, lead.bare);
        // "12 people" is a figure, "12 yes" an answer.
        if lead.bare && said.is_none() {
            return Ok(None);
        }
        let named = Named {
            number,
            request: id,
            revision,
            quoted: false,
        };
        one = Some((named, Box::new(request), said));
    }
    Ok(one.map(|one| {
        let others = others || request_numbers(words).iter().any(|n| *n != one.0.number);
        Answer {
            one: (!others).then_some(one),
        }
    }))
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

pub(super) async fn bind(
    tx: &mut Transaction<'_, Sqlite>,
    candidate: &Candidate,
    answer: Answer,
) -> Result<Link> {
    match answer.one {
        None => Ok(Link::unbound(MessageBinding::Ambiguous, None)),
        Some((named, _, None)) => Ok(Link::unbound(
            MessageBinding::Ambiguous,
            Some(named.request),
        )),
        Some((named, _, Some(Said::Value(value)))) => apply(tx, candidate, named, value).await,
        Some((named, request, Some(Said::Refused))) => close(tx, candidate, named, &request).await,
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
        command_id: format!("bind:{}", named.request),
        command: LedgerCommand::RequestCancel(RequestCancel {
            request_id: request.id,
            reason: None,
            expected_request_revision: Some(named.revision),
        }),
    };
    run(tx, named, binding, &caller, &envelope).await
}
