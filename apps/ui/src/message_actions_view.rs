//! One actions menu per message (ORK-786): Reply and Copy text. The "⋯" button
//! is always shown (never hover-only), states whether the menu is open, and the
//! menu closes on Escape (focus returns to the button) or on a click elsewhere.
//! The direct Reply button also handles the touch gesture.
use dioxus::prelude::*;
use orkestr_v2_contracts::ReplyTo;
use orkestr_v2_ui::{chat_timeline, Draft};
use serde_json::json;
use std::collections::BTreeMap;

/// What a reply quotes.
#[derive(Clone, Debug, PartialEq)]
pub struct ReplyTarget {
    pub draft_key: String,
    pub composer: String,
    pub author: chat_timeline::QuoteAuthor,
    pub text: String,
}

/// Focus the element `selector` finds inside the element with `id`, once shown.
fn focus(id: &str, selector: &str) {
    let (id, selector) = (json!(id), json!(selector));
    let _ = document::eval(&format!("for(let i=0;i<40;i++){{const el=document.getElementById({id});const target=el&&({selector}?el.querySelector({selector}):el);if(target&&target.offsetParent!==null){{target.focus();break;}}await new Promise(r=>requestAnimationFrame(r));}}return null;"));
}

#[component]
pub fn MessageMenu(
    message_id: String,
    #[props(default)] reply: Option<ReplyTarget>,
    /// Text "Copy text" puts on the clipboard.
    #[props(default)]
    copy: Option<String>,
) -> Element {
    let mut drafts = use_context::<Signal<BTreeMap<String, Draft>>>();
    let mut open = use_signal(|| false);
    let mut notice = use_signal(String::new);
    let wrap = format!("message-menu-{message_id}");
    let list = format!("{wrap}-list");
    let toggle = format!("{wrap}-toggle");
    // While open, a click or focus outside the menu closes it.
    let watched = wrap.clone();
    use_effect(move || {
        if !open() {
            return;
        }
        let wrap = json!(watched);
        spawn(async move {
            let outside = document::eval(&format!("return await new Promise(resolve=>{{const done=event=>{{const w=document.getElementById({wrap});if(w&&w.contains(event.target))return;document.removeEventListener('pointerdown',done,true);document.removeEventListener('focusin',done,true);resolve(true);}};document.addEventListener('pointerdown',done,true);document.addEventListener('focusin',done,true);}});"));
            if outside.await.is_ok() {
                open.set(false);
            }
        });
    });
    let close = {
        let toggle = toggle.clone();
        move |refocus: bool| {
            open.set(false);
            if refocus {
                focus(&toggle, "");
            }
        }
    };
    let mut on_key = close.clone();
    let mut after_reply = close.clone();
    let mut after_copy = close;
    let opened = list.clone();
    let direct_reply = reply.clone();
    let quote_id = message_id.clone();
    let start_reply = move |target: &ReplyTarget| {
        let quote: ReplyTo = chat_timeline::quote(&quote_id, target.author, &target.text);
        drafts
            .write()
            .entry(target.draft_key.clone())
            .or_default()
            .quote = Some(quote);
        let _ = document::eval(&format!(
            "document.getElementById({})?.focus(); return null;",
            json!(target.composer)
        ));
    };
    let mut reply_button = start_reply.clone();
    let mut menu_reply = start_reply.clone();
    let has_items = reply.is_some() || copy.is_some();
    if !has_items {
        return rsx! {};
    }
    rsx! {
        div { class: "message-menu", id: "{wrap}",
            if let Some(target) = direct_reply {
                button { r#type: "button", class: "reply-action", title: "Reply", "aria-label": "Reply to this message",
                    onclick: move |_| reply_button(&target), "Reply" }
            }
            button { r#type: "button", id: "{toggle}", class: "message-menu-toggle", "aria-label": "Message actions", title: "Message actions",
                "aria-haspopup": "true", "aria-expanded": "{open}", "aria-controls": "{list}",
                onclick: move |_| {
                    let next = !open();
                    open.set(next);
                    notice.set(String::new());
                    if next { focus(&opened, ".message-menu-item"); }
                },
                span { "aria-hidden": "true", "⋯" }
            }
            // The same text, one press away (owner request 2026-11-18).
            if let Some(text) = copy.clone() {
                crate::copy_button::CopyButton { text, label: "Copy message", class: "message-copy" }
            }
            if open() {
                div { id: "{list}", class: "message-menu-list", role: "group", "aria-label": "Message actions",
                    onkeydown: move |event: KeyboardEvent| { if event.key() == Key::Escape { event.stop_propagation(); on_key(true); } },
                    if let Some(target) = reply.clone() {
                        button { r#type: "button", class: "message-menu-item", onclick: move |_| { after_reply(false); menu_reply(&target); }, "Reply" }
                    }
                    if let Some(text) = copy.clone() {
                        button { r#type: "button", class: "message-menu-item",
                            onclick: move |_| {
                                let text = text.clone();
                                after_copy(true);
                                spawn(async move {
                                    let done = crate::copy_button::copy_text(text).await;
                                    notice.set(if done { "Copied." } else { "Copy unavailable in this browser. Select the text to copy it." }.into());
                                });
                            },
                            "Copy text"
                        }
                    }
                }
            }
        }
        if !notice().is_empty() { p { class: "message-menu-notice", role: "status", "{notice}" } }
    }
}
