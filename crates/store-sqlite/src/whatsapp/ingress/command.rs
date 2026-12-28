//! Chat commands Core answers at WhatsApp ingress without a model turn.
//!
//! [`capture`] is the WhatsApp adapter's intake rule byte for byte: a message
//! with attachments is never a command; the relay's `[WhatsApp: <group>]`
//! header is removed and the body stripped; then the switch family (`/help`,
//! `/status`, `/model`, `/switch`), `/lanes` (only where enabled), `/caps` and
//! `/goal`, `/task`, `/tasks` are tried in that order. Every verified author
//! is captured; the answer gates the role.
//!
//! Core ingress receives the body without the relay header and decides with
//! [`capture_body`]. A quoted message is never a command because the relay
//! puts the quote line between header and body. `/lanes` is captured only in
//! a conversation with an enabled grant of [`LANES_CAPABILITY`]. Ingress
//! commits a captured command as an admitted message whose inbox row is
//! retired with [`WHATSAPP_COMMAND`] in the same transaction, so no queue
//! intent or run exists. [`Store::whatsapp_ingress_commands`] lists the
//! captured commands for the answerer, which replies through the egress
//! producer and keeps its progress in the egress store.

use super::*;
use orkestr_v2_contracts::MessageId;
use sqlx::{Row, SqliteConnection};
use uuid::Uuid;

/// Retirement reason of a captured command's inbox row: no agent receives it.
pub(crate) const WHATSAPP_COMMAND: &str = "whatsapp_command";
/// The host-tool capability whose chat grant enables `/lanes` capture.
pub const LANES_CAPABILITY: &str = "orkestr.coordinator-lanes";
/// Stored text limit of a switch-family command.
const MAX_SWITCH_TEXT: usize = 1000;
/// Stored text limit of a goals or tasks command (one over its own limit).
const MAX_GOALS_TEXT: usize = 1001;

/// The adapter's capture kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandKind {
    /// `/help`, `/status`, `/model` and `/switch`.
    Switch,
    /// `/lanes` in a conversation granted [`LANES_CAPABILITY`].
    Lanes,
    /// `/caps`.
    Caps,
    /// `/goal`, `/task` and `/tasks`.
    GoalsTasks,
}

/// One captured command: its kind and the stored command text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturedCommand {
    pub kind: CommandKind,
    pub text: String,
}

/// The command in one adapter intake text (relay header included).
pub fn capture(text: &str, has_attachments: bool, lanes_enabled: bool) -> Option<CapturedCommand> {
    capture_body(split_header(text), has_attachments, lanes_enabled)
}

/// The command in one message body as the relay forwards it after its header.
pub fn capture_body(
    body: &str,
    has_attachments: bool,
    lanes_enabled: bool,
) -> Option<CapturedCommand> {
    if has_attachments {
        return None;
    }
    let body = py_strip(body);
    let (kind, stored) = if switch_matches(body) {
        (CommandKind::Switch, chars_prefix(body, MAX_SWITCH_TEXT))
    } else if lanes_enabled && body.eq_ignore_ascii_case("/lanes") {
        (CommandKind::Lanes, "/lanes")
    } else if body.eq_ignore_ascii_case("/caps") {
        (CommandKind::Caps, "/caps")
    } else if goals_matches(body) {
        (CommandKind::GoalsTasks, chars_prefix(body, MAX_GOALS_TEXT))
    } else {
        return None;
    };
    Some(CapturedCommand {
        kind,
        text: stored.to_owned(),
    })
}

/// The text after a `[WhatsApp: <up to 256 chars>]` header and blank line.
fn split_header(text: &str) -> &str {
    let Some(rest) = text.strip_prefix("[WhatsApp: ") else {
        return text;
    };
    for (count, (i, c)) in rest.char_indices().enumerate() {
        if c == ']' {
            return match rest[i + 1..].strip_prefix("\n\n") {
                Some(body) if count <= 256 => body,
                _ => text,
            };
        }
        if c == '\n' || count == 256 {
            return text;
        }
    }
    text
}

/// `^/(?:status$|help$|(?:switch|model)(?:\s|$))` with Python's Unicode
/// case folding.
fn switch_matches(body: &str) -> bool {
    let Some(rest) = body.strip_prefix('/') else {
        return false;
    };
    if py_ci_prefix(rest, "status") == Some("") || py_ci_prefix(rest, "help") == Some("") {
        return true;
    }
    ["switch", "model"].iter().any(|word| {
        py_ci_prefix(rest, word).is_some_and(|tail| tail.chars().next().is_none_or(py_space))
    })
}

/// `^(?ai:/(?:goal|tasks?))(?:\s|$)`.
fn goals_matches(body: &str) -> bool {
    ["/goal", "/tasks", "/task"].iter().any(|word| {
        body.len() >= word.len()
            && body.as_bytes()[..word.len()].eq_ignore_ascii_case(word.as_bytes())
            && body[word.len()..].chars().next().is_none_or(py_space)
    })
}

/// Recover the body captured before the message was rendered for storage.
pub(crate) fn capture_rendered(
    text: &str,
    label: &str,
    role: AuthorRole,
    ingress_digest: &str,
) -> Option<CapturedCommand> {
    let text = crate::production_runtime::fast_rules::leading_line(text)
        .and_then(|line| text[line.len()..].strip_prefix("\n\n"))
        .unwrap_or(text);
    let rest = text.strip_prefix(apply::header(label).as_str())?;
    let body = match role {
        AuthorRole::Owner => rest,
        AuthorRole::Member => rest.strip_suffix(apply::member_note(label).as_str())?,
    };
    // Owner labels are conditional. The ingress digest identifies the original
    // body even when its first words also match the rendered author prefix.
    let unlabelled = body.strip_prefix(apply::author_prefix(label).as_str());
    let body = [Some(body), unlabelled]
        .into_iter()
        .flatten()
        .find(|body| {
            completion::content_digest_for(body, &[]).is_ok_and(|digest| digest == ingress_digest)
        })?;
    // `/lanes` was captured only where its grant enabled it.
    capture_body(body, false, true)
}

/// The host-tool authority carried by the exact retired owner command.
pub(crate) fn host_call_kind(
    text: &str,
    author_label: &str,
    ingress_digest: &str,
) -> Option<&'static str> {
    let capture = capture_rendered(text, author_label, AuthorRole::Owner, ingress_digest)?;
    match capture.kind {
        CommandKind::Lanes => Some(LANES_CAPABILITY),
        CommandKind::Switch => {
            let body = capture.text.strip_prefix('/')?;
            ["switch", "model"]
                .iter()
                .any(|name| {
                    py_ci_prefix(body, name)
                        .is_some_and(|tail| tail.chars().next().is_none_or(py_space))
                })
                .then_some("orkestr.whatsapp-model-switch")
        }
        _ => None,
    }
}

/// The rest of `text` after `word` (lowercase ASCII letters), matched like
/// Python's `re.I` on a Unicode pattern.
fn py_ci_prefix<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let mut chars = text.chars();
    for letter in word.bytes() {
        if !py_ci_eq(chars.next()?, letter) {
            return None;
        }
    }
    Some(chars.as_str())
}

/// Python `re.I` equality with one lowercase ASCII letter, including the
/// non-ASCII case equivalents CPython's `sre` folds onto ASCII letters.
fn py_ci_eq(c: char, letter: u8) -> bool {
    if c.is_ascii() {
        return c.to_ascii_lowercase() as u32 == u32::from(letter);
    }
    matches!(
        (letter, c as u32),
        (b'i', 0x130 | 0x131) | (b'k', 0x212a) | (b's', 0x17f)
    )
}

/// Python's `str.isspace` (Unicode 15.0).
pub(crate) fn py_space(c: char) -> bool {
    matches!(
        c as u32,
        0x09..=0x0d
            | 0x1c..=0x20
            | 0x85
            | 0xa0
            | 0x1680
            | 0x2000..=0x200a
            | 0x2028
            | 0x2029
            | 0x202f
            | 0x205f
            | 0x3000
    )
}

fn py_strip(text: &str) -> &str {
    text.trim_matches(py_space)
}

fn chars_prefix(text: &str, n: usize) -> &str {
    text.char_indices().nth(n).map_or(text, |(i, _)| &text[..i])
}

/// The command a message body carries at ingress, or `None` for ordinary
/// input. `quoted` and `has_attachments` disable capture.
pub(super) async fn at_ingress(
    tx: &mut SqliteConnection,
    conversation: &ConversationId,
    body: &str,
    quoted: bool,
    has_attachments: bool,
) -> Result<Option<CapturedCommand>> {
    let blocked = quoted || has_attachments;
    if let Some(command) = capture_body(body, blocked, false) {
        return Ok(Some(command));
    }
    match capture_body(body, blocked, true) {
        Some(command) if lanes_granted(tx, conversation).await? => Ok(Some(command)),
        _ => Ok(None),
    }
}

pub(super) async fn core_owned(tx: &mut SqliteConnection, binding_id: &str) -> Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM whatsapp_ingress_bindings b
            JOIN whatsapp_egress_bindings x USING(binding_id)
            JOIN whatsapp_sender_accounts a ON a.account_id=x.account_id
            WHERE b.binding_id=? AND b.state='enabled' AND x.enabled=1 AND a.owner_kind='core'
              AND b.grant_generation=x.generation
              AND (b.owner_id,b.conversation_id,b.account_id,b.chat_id,b.chat_kind)
                  =(x.owner_id,x.conversation_id,x.account_id,x.chat_id,x.chat_kind))",
    )
    .bind(binding_id)
    .fetch_one(tx)
    .await
    .map_err(db)
}

async fn lanes_granted(tx: &mut SqliteConnection, conversation: &ConversationId) -> Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM capability_chat_grants g
         JOIN capability_versions v ON v.seq=g.capability_seq
         WHERE g.conversation_id=? AND g.enabled=1 AND v.capability_id=?
           AND v.current_install=1 AND v.lifecycle='active')",
    )
    .bind(conversation.to_string())
    .bind(LANES_CAPABILITY)
    .fetch_one(tx)
    .await
    .map_err(db)
}

/// Whether `message` is a command ingress committed without a model turn.
pub(crate) async fn is_command(tx: &mut SqliteConnection, message: &MessageId) -> Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM owner_input_retirements WHERE message_id=? AND reason=?)",
    )
    .bind(message.to_string())
    .bind(WHATSAPP_COMMAND)
    .fetch_one(tx)
    .await
    .map_err(db)
}

/// Whether `message` is a command the binding's verified owner sent in
/// `conversation`: the authority of every in-process command read or change.
pub(crate) async fn owner_command(
    tx: &mut SqliteConnection,
    owner: &OwnerId,
    conversation: &ConversationId,
    message: Uuid,
) -> std::result::Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM whatsapp_ingress_events e
         JOIN whatsapp_ingress_bindings b ON b.binding_id=e.binding_id
         JOIN whatsapp_egress_bindings x USING(binding_id)
         JOIN whatsapp_sender_accounts a ON a.account_id=x.account_id
         JOIN owner_input_retirements r ON r.message_id=e.message_id AND r.reason=?
         WHERE e.message_id=? AND e.kind='message' AND e.state='admitted' AND e.author_role='owner'
           AND b.owner_id=? AND b.conversation_id=?
           AND b.state='enabled' AND x.enabled=1 AND a.owner_kind='core'
           AND b.grant_generation=x.generation
           AND (b.owner_id,b.conversation_id,b.account_id,b.chat_id,b.chat_kind)
               =(x.owner_id,x.conversation_id,x.account_id,x.chat_id,x.chat_kind)
           AND r.owner_id=b.owner_id AND r.conversation_id=b.conversation_id
           AND EXISTS(SELECT 1 FROM whatsapp_ingress_aliases s
             WHERE s.binding_id=e.binding_id AND s.sender_id=e.sender_id AND s.active=1))",
    )
    .bind(WHATSAPP_COMMAND)
    .bind(message.to_string())
    .bind(owner.to_string())
    .bind(conversation.to_string())
    .fetch_one(tx)
    .await
}

/// One command Core captured at ingress, as the answerer reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IngressCommand {
    pub binding_id: String,
    pub conversation: ConversationId,
    /// The admitted Core message; it names the reply.
    pub message_id: MessageId,
    pub provider_message_id: String,
    pub sequence: u64,
    pub author_role: AuthorRole,
    pub command: CapturedCommand,
}

/// How far the answer to one command got in the egress store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandReply {
    /// Not started.
    Pending,
    /// The reply input is registered but nothing is queued: the answerer
    /// stopped after it started the command.
    Started,
    /// Parts are queued.
    Queued,
}

impl Store {
    /// The commands captured at ingress for `binding_id`, after `after` (a
    /// binding sequence) in order. A command is listed until the egress store
    /// shows its reply; the caller skips answered ones.
    pub async fn whatsapp_ingress_commands(
        &self,
        owner: &OwnerId,
        binding_id: &str,
        after: u64,
        limit: u32,
    ) -> Result<Vec<IngressCommand>> {
        let rows = sqlx::query(
            "SELECT e.binding_id,b.conversation_id,e.message_id,e.provider_message_id,e.sequence,
                    e.author_role,e.author_label,e.content_sha256,m.text
             FROM whatsapp_ingress_events e
             JOIN whatsapp_ingress_bindings b ON b.binding_id=e.binding_id
             JOIN messages m ON m.id=e.message_id AND m.owner_id=b.owner_id
             JOIN owner_input_retirements r ON r.message_id=e.message_id AND r.reason=?
             WHERE e.binding_id=? AND b.owner_id=? AND e.kind='message' AND e.state='admitted'
               AND e.sequence>? ORDER BY e.sequence LIMIT ?",
        )
        .bind(WHATSAPP_COMMAND)
        .bind(binding_id)
        .bind(owner.to_string())
        .bind(encode(after)?)
        .bind(i64::from(limit.min(256)))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        let mut commands = Vec::with_capacity(rows.len());
        for row in rows {
            let role = match row.get::<&str, _>("author_role") {
                "owner" => AuthorRole::Owner,
                "member" => AuthorRole::Member,
                _ => return Err(StoreError::Unavailable),
            };
            let label: String = row.get("author_label");
            let text: String = row.get("text");
            let ingress_digest: &str = row.get("content_sha256");
            let command = capture_rendered(&text, &label, role, ingress_digest)
                .ok_or(StoreError::Unavailable)?;
            commands.push(IngressCommand {
                binding_id: row.get("binding_id"),
                conversation: ConversationId(crate::parse(row.get("conversation_id"))?),
                message_id: MessageId(crate::parse(row.get("message_id"))?),
                provider_message_id: row.get("provider_message_id"),
                sequence: counter(row.get("sequence"))?,
                author_role: role,
                command,
            });
        }
        Ok(commands)
    }

    /// The reply state of `identity` in the automatic reply `namespace`.
    pub async fn whatsapp_command_reply(
        &self,
        owner: &OwnerId,
        conversation: &ConversationId,
        namespace: Uuid,
        identity: &str,
    ) -> Result<CommandReply> {
        let row: Option<bool> = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM whatsapp_sends s WHERE s.automatic_reply_input_id=i.id)
             FROM automatic_reply_inputs i
             WHERE i.owner_id=? AND i.conversation_id=? AND i.source_namespace=? AND i.source_identity=?",
        )
        .bind(owner.to_string())
        .bind(conversation.to_string())
        .bind(namespace.to_string())
        .bind(identity)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        Ok(match row {
            None => CommandReply::Pending,
            Some(false) => CommandReply::Started,
            Some(true) => CommandReply::Queued,
        })
    }
}
