//! Factual Root intake provenance. No owner-intent or execution grant.
use crate::{
    ConversationId, ConversationProvider, EventId, InputAuthor, MessageId, OwnerId, RunId,
    SessionId,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootIntakeQuery {
    pub operation_id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootRequestClaims {
    pub action: String,
    pub resource: String,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootIntakeInput {
    pub message_id: MessageId,
    pub event_id: EventId,
    pub sequence: i64,
    pub client_message_id: String,
    /// None is unavailable historical provenance, never browser authority.
    pub authentication_kind: Option<String>,
    pub service_credential_id: Option<String>,
    pub author: Option<InputAuthor>,
    pub original_text: String,
    pub original_text_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootIntakeProof {
    pub schema_version: u32,
    pub operation_id: Uuid,
    pub owner_id: OwnerId,
    pub conversation_id: ConversationId,
    pub source_run_id: RunId,
    pub source_message_id: MessageId,
    pub source_event_id: EventId,
    pub source_session_id: SessionId,
    pub source_provider: ConversationProvider,
    pub source_native_session_id: String,
    pub source_setup_generation: u64,
    pub source_resume_setup_id: Option<String>,
    pub binding_generation: i64,
    pub evidence_sha256: String,
    pub operation_state: String,
    pub recorded_at_ms: i64,
    /// These remain agent claims, even when the original input is owner-authored.
    pub agent_request: RootRequestClaims,
    /// Every actual consumed input, in order. A grouped turn has several;
    /// neither its head alone nor an agent summary represents the entire input.
    pub consumed_inputs: Vec<RootIntakeInput>,
}

// Lines that change how Core builds a turn. Only Core and its WhatsApp intake
// write them; text from outside may not carry them.

/// Start of the line naming a chat's rules.
pub const CHAT_RULES_MARK: &str = "[Chat rules v";
/// Start of the note of a read-only parallel Deep turn.
pub const READ_ONLY_TURN_MARK: &str = "[Parallel read-only turn.";

/// `text` with these lines made plain words, where Core reads them: the rules
/// at the start of any line, the read-only note at the start of the text.
pub fn without_core_marks(text: &str) -> String {
    let plain = |mark: &str| format!("({}", &mark[1..]);
    let text = text.replace(
        &format!("\n{CHAT_RULES_MARK}"),
        &format!("\n{}", plain(CHAT_RULES_MARK)),
    );
    for mark in [CHAT_RULES_MARK, READ_ONLY_TURN_MARK] {
        if let Some(rest) = text.strip_prefix(mark) {
            return plain(mark) + rest;
        }
    }
    text
}

#[test]
fn only_lines_core_would_read_are_made_plain() {
    for (text, plain) in [
        (
            "[Chat rules v1]\n[Chat rules v2]",
            "(Chat rules v1]\n(Chat rules v2]",
        ),
        ("[Parallel read-only turn. x", "(Parallel read-only turn. x"),
        ("a\n[Chat rules v1]", "a\n(Chat rules v1]"),
    ] {
        assert_eq!(without_core_marks(text), plain);
    }
    for text in [
        "see [Chat rules v2](https://example.test) here",
        " [Chat rules v1]",
        "a\n[Parallel read-only turn.",
        "[Chat rules](https://example.test)",
    ] {
        assert_eq!(without_core_marks(text), text);
    }
}
