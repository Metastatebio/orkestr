//! The relay's route path for an answer to a person's WhatsApp input.
//!
//! Core's [`render`](crate::whatsapp::rendering::render) produces the final
//! body with its work, Needs you and goals blocks; the relay stage then adds
//! the reply prefix, splits long text into numbered parts and puts the agent
//! footer on the last part. The accepted-final path of a WhatsApp-sourced
//! input calls [`reply_final`] and queues the result with
//! [`super::producer::enqueue`].

use super::kinds;
use super::producer::Output;
use super::relay::{self, ChunkInput, Delivery};
use super::sources::{RelaySettings, SourceError};
use crate::whatsapp::rendering::{
    render, DebugFooter, Destination, FooterDelivery, Message, ObservedAgent,
};
use orkestr_v2_contracts::{whatsapp_transport::rendering::RenderOutcome, ConversationSettings};
use uuid::Uuid;

/// The WhatsApp texts of one accepted answer, or `None` when it is silent.
/// `input_message` is the Core message ID of the person's input and becomes
/// the output identity; `message` must be [`Message::Final`].
pub fn reply_final(
    input_message: Uuid,
    mut destination: Destination,
    settings: &ConversationSettings,
    message: Message<'_>,
    agent: ObservedAgent<'_>,
    footer: &DebugFooter,
    relay_settings: &RelaySettings,
) -> Result<Option<Output>, SourceError> {
    if !matches!(message, Message::Final { .. }) {
        return Err(SourceError::Unsupported("reply_final_requires_final"));
    }
    let footer_enabled = destination.debug_footer_enabled && !destination.tenant_isolated;
    // The relay appends the footer after splitting; render the body alone.
    destination.debug_footer_enabled = false;
    let text = match render(destination, settings, message, footer) {
        RenderOutcome::Deliver { text, .. } => text,
        RenderOutcome::Silent { .. } => return Ok(None),
    };
    let footer =
        (footer_enabled && relay_settings.append_debug_footer && !relay_settings.footer_suppressed)
            .then(|| footer.block(Some((agent, FooterDelivery::Final))));
    let kind = kinds::kind("reply_final").expect("registered reply kind");
    let export_id = super::identity::uuid5(super::identity::CORE_FINAL, &input_message.to_string());
    route_output(kind, export_id, &text, footer.as_deref(), relay_settings)
}

/// The effect IDs under which an accepted reply can have been queued: as the
/// answer to a person's WhatsApp message, to a web message, thread ask, task
/// update or host result, or as a timer or ledger continuation. The input and
/// the acceptance event name it.
pub(crate) fn reply_effects(input_message: &str, acceptance_event: &str) -> Vec<String> {
    use super::identity::{uuid5, CORE_FINAL, WEB};
    let web = uuid5(WEB, &format!("answer-reply:{input_message}")).to_string();
    let person = uuid5(CORE_FINAL, input_message).to_string();
    [
        ("reply_final", person.as_str()),
        ("web_answer", web.as_str()),
        ("web_answer_noted", web.as_str()),
        ("thread_ask_answer", web.as_str()),
        ("task_update", web.as_str()),
        ("host_result_answer", web.as_str()),
        ("timer_final", acceptance_event),
        ("ledger_continuation_final", acceptance_event),
    ]
    .map(|(kind, identity)| format!("whatsapp-egress:{kind}:{identity}"))
    .into()
}

/// The relay's route path for a final body already rendered by the export
/// stage: trimmed, prefixed, split into numbered parts, with `footer` on the
/// last part. `None` when nothing is left to send.
pub fn route_output(
    kind: &'static kinds::Kind,
    export_id: Uuid,
    text: &str,
    footer: Option<&str>,
    relay_settings: &RelaySettings,
) -> Result<Option<Output>, SourceError> {
    // The route path trims the answer before splitting it.
    let text = relay::trim_js(text);
    if text.is_empty() {
        return Ok(None);
    }
    // The relay names a long reply's document after the V1 message ID, which
    // Core never sees; the export ID keeps the name reproducible instead.
    let message_id = export_id.to_string();
    let entries = relay::chunks(&ChunkInput {
        text,
        delivery: Delivery::Final,
        reply_prefix: &relay_settings.reply_prefix,
        limit: relay_settings.limit,
        strip_footer: true,
        footer,
        message_id: Some(&message_id),
    })
    .map_err(|_| SourceError::Unsupported("group_footer_too_large"))?;
    let (parts, document) = super::sources::split_entries(entries);
    if parts.is_empty() {
        return Ok(None);
    }
    Ok(Some(Output {
        kind,
        export_id,
        parts,
        quote: None,
        document,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use orkestr_v2_contracts::whatsapp_transport::{rendering::Audience, ChatKind, Scope};

    fn destination() -> Destination {
        Destination {
            scope: Scope {
                binding_id: "binding-fixture".to_owned().try_into().unwrap(),
                account_id: "account-fixture".to_owned().try_into().unwrap(),
                chat_id: "owner-fixture@g.us".to_owned().try_into().unwrap(),
                chat_kind: ChatKind::Group,
            },
            audience: Audience::Owner,
            owner_only_verified: true,
            debug_footer_enabled: true,
            tenant_isolated: false,
        }
    }

    fn relay_settings() -> RelaySettings {
        RelaySettings {
            reply_prefix: "assistant:".into(),
            limit: relay::DEFAULT_REPLY_CHARS,
            append_debug_footer: true,
            footer_suppressed: false,
        }
    }

    fn final_message(text: &str) -> Message<'_> {
        Message::Final {
            text,
            agent: ObservedAgent::default(),
            binding_goal_footer: false,
            ledger: None,
            goals: None,
        }
    }

    #[test]
    fn short_answer_is_one_prefixed_part_with_the_footer() {
        let footer = DebugFooter::default();
        let agent = ObservedAgent {
            provider: Some("codex"),
            model: Some("gpt-6.1-sol"),
            ..ObservedAgent::default()
        };
        let expected_footer = footer.block(Some((
            ObservedAgent {
                provider: Some("codex"),
                model: Some("gpt-6.1-sol"),
                ..ObservedAgent::default()
            },
            FooterDelivery::Final,
        )));
        let output = reply_final(
            Uuid::nil(),
            destination(),
            &ConversationSettings::defaults(orkestr_v2_contracts::ConversationId(Uuid::nil())),
            final_message("All done."),
            agent,
            &footer,
            &relay_settings(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            output.parts,
            vec![format!("assistant: All done.\n\n{expected_footer}")]
        );
        assert_eq!(output.kind.id, "reply_final");
    }

    #[test]
    fn long_answer_is_one_message_and_no_reply_is_silent() {
        let footer = DebugFooter::default();
        let body = "Sentence number one is here. ".repeat(400);
        let output = reply_final(
            Uuid::nil(),
            destination(),
            &ConversationSettings::defaults(orkestr_v2_contracts::ConversationId(Uuid::nil())),
            final_message(&body),
            ObservedAgent::default(),
            &footer,
            &relay_settings(),
        )
        .unwrap()
        .unwrap();
        let [text] = &output.parts[..] else {
            panic!("{} parts", output.parts.len());
        };
        assert!(text.starts_with(&format!("assistant: {}", body.trim_end())));
        assert!(text.contains("help:/help") && output.document.is_none());
        let silent = reply_final(
            Uuid::nil(),
            destination(),
            &ConversationSettings::defaults(orkestr_v2_contracts::ConversationId(Uuid::nil())),
            final_message(" NO_REPLY "),
            ObservedAgent::default(),
            &footer,
            &relay_settings(),
        )
        .unwrap();
        assert!(silent.is_none());
    }
}
