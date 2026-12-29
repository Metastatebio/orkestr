//! What Runtime adds to the last text of a turn, or puts in its place.

/// Reply for a completed turn that produced no message at all.
pub const NO_TEXT_NOTICE: &str =
    "(The turn completed without a reply. Ask for a status update if you need one.)";
/// Marks a reply taken from the last progress message of a turn that ended
/// without a final answer.
pub const NO_FINAL_NOTE: &str = "(Ended without a final answer; last update:)";
/// Heads the questions repeated at the end of the final answer, so the
/// conversation record keeps every question the turn asked. A message sent the
/// same way that asks nothing (`send_message_to_user_async`) is not repeated.
pub const OPEN_QUESTIONS_HEADING: &str = "\u{2753} Questions asked during this turn:";
/// Ends a reply cut at the progress bound. The provider broker appends the
/// same text to a cut Claude reply (`provider-broker/protocol.py`).
pub const CLIPPED_NOTE: &str =
    "\n\n(Reply cut at the 32 KB message limit; the rest was not delivered. Ask for it as a file.)";

/// The words the turn itself wrote in its last text.
pub fn own_words(text: &str) -> &str {
    let text = text
        .find(OPEN_QUESTIONS_HEADING)
        .map_or(text, |end| &text[..end]);
    let text = text.strip_prefix(NO_FINAL_NOTE).unwrap_or(text).trim();
    let text = text.strip_suffix(CLIPPED_NOTE.trim()).unwrap_or(text);
    if text == NO_TEXT_NOTICE {
        return "";
    }
    text.trim()
}
