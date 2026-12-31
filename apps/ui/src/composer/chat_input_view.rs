//! A keyed input bubble. Transcript changes such as receipts or a different
//! reply loading leave this component's props unchanged.
use dioxus::prelude::*;
use orkestr_v2_ui::{
    chat_timeline::{self, Input},
    message_file_refs,
    session_scope::SessionScope,
};

#[component]
pub fn ChatInput(
    input: Input,
    id: String,
    inline: bool,
    #[props(default)] quote_target: Option<String>,
    session_scope: Signal<SessionScope>,
) -> Element {
    let author = chat_timeline::QuoteAuthor::from_actor(&input.actor);
    if let Some(notice) = &input.revisions.notice {
        return rsx! { p { class: "revision-notice", role: "status", "{chat_timeline::notice_line(notice)}" } };
    }
    if input.revisions.deleted {
        return rsx! { article { "data-message-id": "{input.id}",
            strong { "{author.label()}" }
            p { class: "message-removed", "You deleted this message." }
        } };
    }
    let display = message_file_refs::display_text(&input.text);
    let files = message_file_refs::references(&input.text);
    rsx! { article { "data-message-id": "{input.id}",
        strong { "{author.label()}" }
        if let Some(quote) = &input.reply_to {
            crate::reply_quote_view::TranscriptQuote { quote: quote.clone(), target: quote_target }
        }
        crate::rich_text_view::RichText { text: display.clone(), attachments: !files.is_empty() }
        if !files.is_empty() {
            crate::message_files_view::MessageFiles { key: "files-{input.id}-{input.revisions.revision}", conversation: id.clone(), message: input.id.clone(), files, session_scope }
        }
        if let Some(source) = input.revisions.edited_from {
            small { class: "message-edited", "{chat_timeline::edited_label(source)}" }
        }
        if inline {
            // One actions menu: Reply and Copy text.
            crate::message_actions_view::MessageMenu { key: "menu-{input.id}-{input.revisions.revision}", message_id: input.id.clone(),
                reply: Some(crate::message_actions_view::ReplyTarget { draft_key: id.clone(), composer: "composer".into(),
                    author, text: display.clone() }),
                copy: Some(display) }
        }
        crate::outbox_view::TimelineDelivery { message_id: input.id.clone() }
    } }
}
