use dioxus::prelude::*;
use orkestr_v2_contracts::ReplyTo;
use orkestr_v2_ui::chat_timeline;

pub fn anchor(id: &str) -> String {
    format!("transcript-message-{id}")
}

pub fn focus(target: &str) {
    let id = serde_json::json!(anchor(target));
    let _ = document::eval(&format!("const row = document.getElementById({id}); if (row) {{ row.focus({{preventScroll: true}}); row.scrollIntoView({{block: 'center', inline: 'nearest'}}); }} return null;"));
}

#[component]
pub fn TranscriptQuote(quote: ReplyTo, #[props(default)] target: Option<String>) -> Element {
    let available = target.is_some();
    let label = chat_timeline::quote_label(&quote);
    let snippet = chat_timeline::clip(&quote.text, chat_timeline::REPLY_SNIPPET_MAX);
    rsx! {
        blockquote { class: "reply-quote transcript-quote", "data-reply-quote": "true", "data-reply-unavailable": "{!available}",
            if let Some(target) = target {
                button { r#type: "button", class: "quote-jump", "aria-label": "Go to quoted message", "aria-description": "{label}. {snippet}",
                    onclick: move |_| focus(&target),
                    cite { "{label}" }
                    span { class: "quote-snippet", "{snippet}" }
                }
            } else {
                cite { "Message not available" }
            }
        }
    }
}
