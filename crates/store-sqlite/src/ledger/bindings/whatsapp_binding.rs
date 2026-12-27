//! Compact answer forms backed by the adapter's delivered footer evidence.
use super::{binding_text, *};

/// The frozen answer must still be the admitted owner body. The verified
/// adapter may add one participant label after its transport headers.
pub(super) fn words_match(input: &str, answer: &str) -> bool {
    let words = binding_text::body(input).trim();
    let answer = answer.trim();
    words == answer
        || words.split_once(": ").is_some_and(|(label, body)| {
            !label.is_empty() && !label.contains(['\n', '\r']) && body == answer
        })
}

pub(super) fn form<'a>(
    evidence: &'a WhatsappLedgerReply,
    words: &'a str,
) -> Option<(&'a WhatsappLedgerItem, &'a str)> {
    let words = words.trim();
    if words.lines().any(|line| card_number(line.trim()).is_some()) {
        return pasted_card_reply(evidence, words);
    }
    if let Some((digits, answer)) = words.split_once(char::is_whitespace) {
        let number = if digits.bytes().all(|byte| byte.is_ascii_digit()) {
            digits.parse().ok()
        } else {
            parse_request_ref(digits)
        };
        if let Some(number) = number {
            let item = evidence.items.iter().find(|item| item.number == number)?;
            return no_other_refs(answer.trim(), item.number).map(|answer| (item, answer));
        }
    }
    // A bare quoted answer supplies a reference only if that exact footer
    // offered a single action. Later closures must never disambiguate it.
    match evidence.items.as_slice() {
        [item] if evidence.quoted => no_other_refs(words, item.number).map(|answer| (item, answer)),
        _ => None,
    }
}

fn card_number(line: &str) -> Option<i64> {
    let (reference, _) = line.split_once(" · ")?;
    if !reference.is_empty() && reference.bytes().all(|byte| byte.is_ascii_digit()) {
        reference.parse().ok()
    } else {
        parse_request_ref(reference)
    }
}

fn footer_frame(line: &str) -> bool {
    let line = line.trim_matches('*');
    let header = line
        .strip_prefix("Needs you here (")
        .and_then(|count| count.strip_suffix(')'))
        .is_some_and(|count| !count.is_empty() && count.bytes().all(|byte| byte.is_ascii_digit()));
    line == "—" || header || line == super::whatsapp::WEB_LINK
}

/// One pasted card from the delivered footer supplies the reference. The
/// owner writes the answer after an arrow or on its own final line.
fn pasted_card_reply<'a>(
    evidence: &'a WhatsappLedgerReply,
    words: &'a str,
) -> Option<(&'a WhatsappLedgerItem, &'a str)> {
    let (pasted, answer) = words
        .rsplit_once("-->")
        .or_else(|| words.rsplit_once('\n'))?;
    let answer = answer.trim();
    if answer.is_empty()
        || answer
            .lines()
            .map(str::trim)
            .any(|line| card_number(line).is_some() || footer_frame(line))
    {
        return None;
    }
    let mut number = None;
    for line in pasted
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        if let Some(card) = card_number(line) {
            if number.replace(card).is_some() {
                return None;
            }
            continue;
        }
        if !footer_frame(line) {
            return None;
        }
    }
    let number = number?;
    no_other_refs(pasted, number)?;
    let item = evidence.items.iter().find(|item| item.number == number)?;
    no_other_refs(answer, number).map(|answer| (item, answer))
}

fn no_other_refs(answer: &str, number: i64) -> Option<&str> {
    binding_text::request_numbers(answer)
        .iter()
        .all(|named| *named == number)
        .then_some(answer)
}

pub(super) fn value(request: &LedgerRequest, answer: &str) -> Option<ResponseValue> {
    match request.kind {
        RequestKind::Approval => {
            let action = request.action.as_ref()?;
            let number = parse_request_ref(&request.short_ref)?;
            let Some(decision) = binding_text::approval_decision(answer, number) else {
                return request
                    .request_key
                    .starts_with(CONTINUOUS_NO_PROGRESS_REQUEST)
                    .then(|| super::binding_web::explicit_text(answer))
                    .flatten();
            };
            Some(ResponseValue::Approval {
                decision,
                action_digest: action.digest.clone(),
                note: None,
            })
        }
        RequestKind::Choice => binding_text::choice(answer, &request.options, false)
            .map(|option| ResponseValue::Choice { option, note: None }),
        RequestKind::Information => {
            binding_text::answer_text(answer).map(|text| ResponseValue::Text { text })
        }
        _ => None,
    }
}

/// Task actions require the owner's exact verb and explicit task reference.
pub(super) fn task_command(words: &str) -> Option<(WhatsappTaskCommandKind, i64)> {
    let mut words = words.split_whitespace();
    let verb = words.next()?;
    let kind = if verb.eq_ignore_ascii_case("done") {
        WhatsappTaskCommandKind::Done
    } else if verb.eq_ignore_ascii_case("drop") {
        WhatsappTaskCommandKind::Drop
    } else {
        return None;
    };
    let reference = words.next()?;
    let number: i64 = reference.get(2..)?.parse().ok()?;
    (number > 0 && reference.eq_ignore_ascii_case(&task_ref(number)) && words.next().is_none())
        .then_some((kind, number))
}
