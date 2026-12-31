//! What `request.respond` and `request.bind_message` record, and how a text
//! names a request. The checks of an agent's binding: `bind_answer.rs`.
use super::*;

/// How a response is recorded (always as the owner's answer).
pub(super) struct Recorder {
    pub channel: LedgerChannel,
    pub source_message: Option<Uuid>,
    /// The input that carries the continuation of an accepted answer.
    pub carrier: Option<Uuid>,
    pub binding: Option<MessageBinding>,
    /// Replaces the submitted value: with the owner's words.
    pub value: Option<ResponseValue>,
    /// `R-n` that this message settled already.
    pub already_used: Option<i64>,
}

/// Whether `text` names the request reference as a word (case-insensitive).
pub(super) fn names_request(text: &str, short_ref: &str) -> bool {
    let wanted = parse_request_ref(short_ref);
    wanted.is_some()
        && text
            .split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '-'))
            .any(|word| parse_request_ref(word) == wanted)
}
