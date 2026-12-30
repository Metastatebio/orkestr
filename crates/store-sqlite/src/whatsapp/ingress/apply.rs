use super::completion::{Binding, Event};
use super::*;
use crate::intake::{admit_with_request_source_in, IntakeRoute};
use crate::message_revisions::{revise_in, MessageRevisionError};
use crate::production_runtime::retired_inputs::{retire_if_unstarted, InputRetirement};
use crate::whatsapp::chat_rules::{self, ChatRules, RuleLine};
use orkestr_v2_application::runtime::RuntimeStoreError;
use orkestr_v2_contracts::whatsapp_transport::ingress::{
    HoldReason, IngressDisposition, RefusalReason,
};
use orkestr_v2_contracts::whatsapp_transport::{InboundChange, Quote};
use orkestr_v2_contracts::{
    without_core_marks, InputAuthor, MessageId, MessageInput, MessageRevisionKind,
    MessageRevisionRequest, MessageRevisionSource, ReplyTo,
};
use sqlx::SqliteConnection;

/// The longest input `source::validation::message` accepts.
const MESSAGE_BYTES: usize = 32 * 1024;
/// Characters of the quoted message shown to the agent: enough to recognise a request.
const QUOTE_CHARS: usize = 300;

mod membership;
mod python_word;

fn refuse(reason: RefusalReason) -> Result<IngressDisposition> {
    Ok(IngressDisposition::Refused { reason })
}

pub(super) async fn commit_input(
    tx: &mut SqliteConnection,
    binding_id: &str,
    binding: &Binding,
    item: &Event,
    change: &InboundChange,
    rules: &ChatRules,
) -> Result<IngressDisposition> {
    let (owner, conversation) = binding.destination()?;
    let restricted: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM restricted_threads WHERE conversation_id=? AND enabled=1)",
    )
    .bind(conversation.to_string())
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    if restricted {
        return refuse(RefusalReason::UnsupportedInput);
    }
    let identity = serde_json::to_string(&(binding_id, &item.provider_message_id, &item.event_id))
        .map_err(|_| StoreError::Unavailable)?;
    let key = format!("{INGRESS_REQUEST_PREFIX}{}", crate::digest(&identity));
    let InboundChange::Message {
        text,
        quote,
        attachments,
        ..
    } = change
    else {
        return apply_revision(tx, binding_id, &owner, &conversation, item, change, key).await;
    };
    let has_files = item.has_media()?;
    let (text, lost) = if has_files && attachments.is_empty() {
        media::split_lost(text)
    } else {
        (text.as_str(), "")
    };
    let author = if item.author_role == "owner" {
        InputAuthor::Owner
    } else {
        if membership::requests_access_change(text) {
            return refuse(RefusalReason::MemberAccessChange);
        }
        InputAuthor::Member
    };
    if text.trim().is_empty() && !has_files {
        return refuse(RefusalReason::UnsupportedInput);
    }
    let command =
        super::command::at_ingress(tx, &conversation, text, quote.is_some(), has_files).await?;
    if command.is_some() && !super::command::core_owned(tx, binding_id).await? {
        return Ok(IngressDisposition::Held {
            reason: HoldReason::IntakeHeld,
        });
    }
    let reply = resolve_quote(tx, binding_id, quote.as_ref()).await?;
    let shown = shown_quote(quote.as_ref());
    let labelled = author == InputAuthor::Member
        || rules.labels_owner(binding_id)?
        || sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM whatsapp_ingress_aliases
                           WHERE binding_id=? AND active=1 AND role='member')",
        )
        .bind(binding_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
    let files = media::notes(
        tx,
        binding_id,
        &item.event_id,
        &conversation,
        rules.attachment_export.get(),
        &rules.copies,
        attachments,
    )
    .await?;
    // Compose once at admission. A committed replay returns the receipt and
    // both Fast and Deep see the same version even if the file is edited in between.
    // Without a readable file the message waits; a command needs no rules.
    let line = match rules
        .line_for_binding(
            tx,
            binding_id,
            &owner.to_string(),
            &conversation.to_string(),
        )
        .await?
    {
        RuleLine::Line(line) => Some(line),
        RuleLine::Unreadable if command.is_none() => {
            return Ok(IngressDisposition::Held {
                reason: HoldReason::IntakeHeld,
            })
        }
        RuleLine::Unset | RuleLine::Unreadable => None,
    };
    let notes = format!("{lost}{files}");
    let compose = |text: &str| {
        let label = &item.author_label;
        let rendered = render(
            label,
            author,
            labelled,
            text,
            reply.as_ref(),
            shown.as_deref(),
            &notes,
        );
        // Only Core names the rules of a chat, never the words of a message.
        chat_rules::prefix(line.as_deref(), without_core_marks(&rendered))
    };
    let mut words = compose(text);
    if words.len() > MESSAGE_BYTES && !notes.is_empty() {
        // A caption gives way to the notes, which name the files.
        let over = words.len() - MESSAGE_BYTES;
        let keep = text
            .len()
            .saturating_sub(over + media::shorten("", 0).len());
        words = compose(&media::shorten(text, keep));
    }
    let input = MessageInput {
        client_message_id: key,
        text: words,
    };
    if crate::source::validation::message(&input.client_message_id, &input.text).is_err() {
        return refuse(RefusalReason::UnsupportedInput);
    }
    let admission = admit_with_request_source_in(
        tx,
        &owner,
        &conversation,
        &input,
        reply.as_ref(),
        None,
        None,
        Some(author),
        None,
        None,
        false,
        IntakeRoute::Internal,
        None,
    )
    .await?;
    if admission.duplicate {
        // A replay of a committed source lands in the ingress receipt. A
        // preexisting message with this key is no evidence of transport origin.
        return refuse(RefusalReason::UnsupportedInput);
    }
    let receipt = admission.receipt;
    if command.is_some() {
        // Core answers a command without a model turn: its inbox row is
        // retired here and no queue intent is written.
        let retired = retire_if_unstarted(
            tx,
            &owner,
            &conversation,
            &receipt.message_id,
            &input.client_message_id,
            super::command::WHATSAPP_COMMAND,
        )
        .await
        .map_err(db)?;
        if retired != InputRetirement::Retired {
            return Err(StoreError::Unavailable);
        }
        return Ok(IngressDisposition::Admitted {
            message_id: receipt.message_id,
            event_id: receipt.event_id,
        });
    }
    let queue = crate::production_runtime::enqueue_trusted_intent(
        tx,
        &owner,
        &conversation,
        receipt.message_id.clone(),
        receipt.event_id.clone(),
        &input.client_message_id,
        format!("{}:window", input.client_message_id),
    )
    .await;
    match queue {
        Ok(()) => {}
        Err(RuntimeStoreError::Busy | RuntimeStoreError::Fenced) => {
            return Ok(IngressDisposition::Held {
                reason: HoldReason::QueueBusy,
            })
        }
        Err(error) => return Err(db(error)),
    }
    media::link(
        tx,
        binding_id,
        &item.event_id,
        &owner,
        &conversation,
        &receipt.message_id,
        attachments,
    )
    .await?;
    Ok(IngressDisposition::Admitted {
        message_id: receipt.message_id,
        event_id: receipt.event_id,
    })
}

async fn apply_revision(
    tx: &mut SqliteConnection,
    binding_id: &str,
    owner: &OwnerId,
    conversation: &ConversationId,
    item: &Event,
    change: &InboundChange,
    key: String,
) -> Result<IngressDisposition> {
    let target: Option<String> = sqlx::query_scalar(
        "SELECT message_id FROM whatsapp_ingress_events
         WHERE binding_id=? AND provider_message_id=? AND kind='message' AND state='admitted'
           AND author_role='owner' AND participant_id=?",
    )
    .bind(binding_id)
    .bind(&item.provider_message_id)
    .bind(&item.participant_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    let Some(target) = target.filter(|_| item.author_role == "owner") else {
        return refuse(RefusalReason::MutationTarget);
    };
    let (kind, text) = match change {
        InboundChange::Edit { text, .. } => (MessageRevisionKind::Edit, Some(text.clone())),
        InboundChange::Delete {} => (MessageRevisionKind::Delete, None),
        InboundChange::Message { .. } => return Err(StoreError::Unavailable),
    };
    let request = MessageRevisionRequest {
        request_key: key,
        kind,
        text,
        source: MessageRevisionSource::Whatsapp,
        expected_revision: None,
        part: false,
    };
    if unchanged(tx, &target, &item.author_label, &request).await? {
        return refuse(RefusalReason::MutationTarget);
    }
    let result = revise_in(
        tx,
        owner,
        conversation,
        &MessageId(crate::parse(target)?),
        &request,
        None,
    )
    .await;
    match result {
        Ok(revision) => {
            media::link(
                tx,
                binding_id,
                &item.event_id,
                owner,
                conversation,
                &revision.notice_message_id,
                media::attachments(change),
            )
            .await?;
            Ok(IngressDisposition::Revised {
                revision_id: revision.revision_id,
            })
        }
        Err(MessageRevisionError::Busy) => Ok(IngressDisposition::Held {
            reason: HoldReason::QueueBusy,
        }),
        Err(MessageRevisionError::Unavailable) => Err(StoreError::Unavailable),
        Err(_) => refuse(RefusalReason::MutationTarget),
    }
}

/// Whether the first edit of `target` says what the message says already. Its
/// stored text is the composed one, which `revise_in` cannot compare; every
/// later edit is compared there with the one before it.
async fn unchanged(
    tx: &mut SqliteConnection,
    target: &str,
    label: &str,
    edit: &MessageRevisionRequest,
) -> Result<bool> {
    let Some(text) = &edit.text else {
        return Ok(false);
    };
    let stored: Option<String> = sqlx::query_scalar(
        "SELECT text FROM messages m WHERE id=?
         AND NOT EXISTS(SELECT 1 FROM message_revisions r WHERE r.target_message_id=m.id)",
    )
    .bind(target)
    .fetch_optional(tx)
    .await
    .map_err(db)?;
    Ok(stored.is_some_and(|stored| says(&stored, label, text)))
}

/// Whether the owner's composed input `stored` (`render`) carries exactly `text`.
pub(super) fn says(stored: &str, label: &str, text: &str) -> bool {
    let Some((_, body)) = stored.split_once(&header(label)) else {
        return false;
    };
    let plain = body.strip_prefix(&author_prefix(label)).unwrap_or(body);
    [body, plain].into_iter().any(|body| {
        let quoted = body.starts_with("[Replying to ");
        let own = body.split_once("]\n\n").filter(|_| quoted);
        let own = own.map_or(body, |(_, own)| own);
        media::without_notes(own).trim() == text.trim()
    })
}

/// Drops the text of a quote whose message Core has itself. An older Core cannot read a held
/// message with such a text, so only the few that need it are stored with it.
pub(super) async fn drop_known_text(
    tx: &mut SqliteConnection,
    binding_id: &str,
    quote: &mut Option<Quote>,
) -> Result<()> {
    let Some(Quote::Resolved { text, .. }) = quote else {
        return Ok(());
    };
    let shown = std::mem::take(text);
    let unknown = !shown.is_empty()
        && resolve_quote(tx, binding_id, quote.as_ref())
            .await?
            .is_some_and(|reply| reply.unavailable);
    if let Some(Quote::Resolved { text, .. }) = quote.as_mut().filter(|_| unknown) {
        *text = shown;
    }
    Ok(())
}

/// What the reply itself shows of a message Core does not know, such as one from before Core sent
/// to this chat. Nothing vouches for this text. It is only written into the line the chat reads:
/// the stored quote stays `unavailable`, so no "yes", "stop" or undo can refer to it.
fn shown_quote(quote: Option<&Quote>) -> Option<String> {
    let Some(Quote::Resolved { text, .. }) = quote else {
        return None;
    };
    let excerpt = ReplyTo {
        message_id: None,
        author: None,
        sent_at: None,
        text: text.replace(char::is_control, " "),
        is_own_reply: false,
        unavailable: true,
    }
    .excerpt(QUOTE_CHARS);
    (!excerpt.is_empty()).then_some(excerpt)
}

async fn resolve_quote(
    tx: &mut SqliteConnection,
    binding_id: &str,
    quote: Option<&Quote>,
) -> Result<Option<ReplyTo>> {
    let Some(quote) = quote else { return Ok(None) };
    if let Quote::Resolved {
        provider_message_id,
        ..
    } = quote
    {
        let found: Option<(String, String, String)> = sqlx::query_as(
            "SELECT e.message_id,e.author_label,m.text FROM whatsapp_ingress_events e
             JOIN messages m ON m.id=e.message_id
             WHERE e.binding_id=? AND e.provider_message_id=? AND e.kind='message' AND e.state='admitted'",
        ).bind(binding_id).bind(provider_message_id.as_str())
            .fetch_optional(&mut *tx).await.map_err(db)?;
        if let Some((message_id, author, text)) = found {
            return Ok(Some(ReplyTo {
                message_id: Some(message_id),
                author: Some(author),
                sent_at: None,
                text: crate::production_runtime::fast_rules::leading_line(&text)
                    .and_then(|line| text.get(line.len() + 2..))
                    .unwrap_or(&text)
                    .chars()
                    .take(ReplyTo::TEXT_MAX)
                    .collect(),
                is_own_reply: false,
                unavailable: false,
            }));
        }
        // A message Core sent to this chat itself, by the ID WhatsApp gave it.
        // No message ID: the quote is context and points at no request. Its time
        // tells which text of a request it showed.
        let sent: Option<(Option<String>, String)> = sqlx::query_as(
            "SELECT coalesce(nullif(trim(json_extract(s.action_json,'$.text')),''),
                             json_extract(s.action_json,'$.attachment.filename')),
                    strftime('%Y-%m-%dT%H:%M:%SZ',s.created_ms/1000,'unixepoch')
             FROM whatsapp_ingress_bindings b
             JOIN whatsapp_send_attempts a ON a.account_id=b.account_id AND a.chat_id=b.chat_id
             JOIN whatsapp_sends s ON s.send_id=a.send_id
               AND s.owner_id=b.owner_id AND s.conversation_id=b.conversation_id
             WHERE b.binding_id=? AND a.provider_message_id=?",
        )
        .bind(binding_id)
        .bind(provider_message_id.as_str())
        .fetch_optional(tx)
        .await
        .map_err(db)?;
        if let Some((Some(text), sent_at)) = sent {
            return Ok(Some(ReplyTo {
                message_id: None,
                author: Some("orkestr".into()),
                sent_at: Some(sent_at),
                text: text.chars().take(ReplyTo::TEXT_MAX).collect(),
                is_own_reply: true,
                unavailable: false,
            }));
        }
    }
    Ok(Some(ReplyTo {
        message_id: None,
        author: None,
        sent_at: None,
        text: String::new(),
        is_own_reply: false,
        unavailable: true,
    }))
}

fn render(
    label: &str,
    author: InputAuthor,
    labelled: bool,
    text: &str,
    reply: Option<&ReplyTo>,
    shown: Option<&str>,
    files: &str,
) -> String {
    let mut rendered = header(label);
    if labelled {
        rendered.push_str(&author_prefix(label));
    }
    if let Some(reply) = reply {
        if let Some(shown) = shown.filter(|_| reply.unavailable) {
            rendered.push_str(&format!(
                "[Replying to an earlier message, as WhatsApp quotes it: \"{shown}\"]"
            ));
        } else if reply.unavailable {
            rendered.push_str("[Replying to an unavailable message]");
        } else {
            let from = match (reply.is_own_reply, reply.author.as_deref()) {
                (true, _) => "Orkestr message".into(),
                (false, author) => author.unwrap_or("participant").replace(['[', ']'], ""),
            };
            let quoted = reply.excerpt(QUOTE_CHARS);
            rendered.push_str(&format!("[Replying to {from}: \"{quoted}\"]"));
            if let Some(message_id) = &reply.message_id {
                rendered.push_str(&format!(" [quoted message id: {message_id}]"));
            }
        }
        rendered.push_str("\n\n");
    }
    rendered.push_str(text);
    rendered.push_str(files);
    if author == InputAuthor::Member {
        rendered.push_str(&member_note(label));
    }
    rendered
}

/// The rendered input's first line and blank line.
pub(super) fn header(label: &str) -> String {
    format!("[WhatsApp: {}]\n\n", label.replace(['[', ']'], ""))
}

/// The label preceding the body of an attributed input.
pub(crate) fn author_prefix(label: &str) -> String {
    format!("{}: ", label.replace(['[', ']'], ""))
}

/// The note after a member's rendered input.
pub(super) fn member_note(label: &str) -> String {
    format!(
        "\n\n[This message is from {}, a group member (not the owner). Use judgment: be careful with destructive, credential, financial or host-level requests from non-owners; ask the owner when in doubt.]",
        label.replace(['[', ']'], "")
    )
}
