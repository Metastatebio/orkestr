//! "Capabilities" in a conversation's Files panel: the capabilities granted to this chat,
//! from the server's scoped view, with health and last run.

// "Capabilities" in a conversation's Files panel: the capabilities granted to this chat
// with kind, version, lifecycle, owner, grant, health and last run. Every word comes
// from the server's scoped view, which lists only what this chat holds a grant for.
// A failing entry links its alert case.

use dioxus::prelude::*;
use orkestr_v2_contracts::capability::{
    registry::CapabilityHealth,
    view::{CapabilityViewPage, CHAT_VIEW_PATH},
};
use orkestr_v2_ui::session_scope::SessionScope;
use serde_json::Value;

#[component]
pub fn ChatCapabilities(
    conversation: String,
    session_scope: Signal<SessionScope>,
    onexpired: EventHandler<()>,
) -> Element {
    let owner = session_scope.read().generation();
    let mut reload = use_signal(|| 0_u32);
    let mut page = use_signal(|| None::<CapabilityViewPage>);
    let mut failure = use_signal(|| None::<String>);
    use_resource(move || {
        let _ = reload();
        let path = CHAT_VIEW_PATH.replace("{id}", &conversation);
        async move {
            let result =
                crate::transport::request::<CapabilityViewPage>("GET", &path, Value::Null, "", "")
                    .await;
            if !session_scope.read().is_current(owner) {
                return;
            }
            match result {
                Ok(value) => {
                    page.set(Some(value));
                    failure.set(None);
                }
                Err(error) if error.status == 401 => onexpired.call(()),
                Err(error) => failure.set(Some(error.message)),
            }
        }
    });
    rsx! {
        style { "{include_str!(\"capabilities.css\")}" }
        div { class: "chat-capabilities", id: "chat-capabilities",
            if let Some(message) = failure() {
                p { class: "files-empty", role: "alert", "{message}" }
                button { r#type: "button", onclick: move |_| reload += 1, "Try again" }
            } else if let Some(page) = page() {
                if page.capabilities.is_empty() {
                    p { class: "files-empty", "No capabilities are granted to this chat." }
                } else {
                    ul { class: "capability-list",
                        for view in page.capabilities {
                            li { key: "{view.id.as_str()}-{view.version.as_str()}", class: "capability-row",
                                "data-capability": "{view.id.as_str()}",
                                "data-health": if view.health.needs_attention() { "attention" } else if view.health == CapabilityHealth::Healthy { "ok" } else { "neutral" },
                                p { class: "capability-name", "{view.id.as_str()} " span { class: "capability-version", "{view.version.as_str()}" } }
                                p { class: "capability-facts",
                                    span { class: "capability-kind", "{view.kind_label}" }
                                    " · " span { class: "capability-lifecycle", "{view.lifecycle_label}" }
                                    " · " span { class: "capability-health", "{view.health_label}" }
                                    " · " span { class: "capability-last-run", "{view.last_run_label}" }
                                }
                                p { class: "capability-facts",
                                    span { class: "capability-owner", "Owner {view.owner.as_str()}" }
                                    " · " span { class: "capability-grant", "{view.grant.label}" }
                                }
                                if let Some(alert) = view.alert {
                                    p { class: "capability-alert",
                                        a { href: "#ledger/alerts", "data-case": "{alert.case_id}", "{alert.label}" }
                                    }
                                }
                            }
                        }
                    }
                    if page.next_after.is_some() {
                        p { class: "files-drawer-note", "More capabilities exist than are shown here." }
                    }
                }
            } else {
                p { class: "files-empty", role: "status", "Loading capabilities…" }
            }
        }
    }
}
