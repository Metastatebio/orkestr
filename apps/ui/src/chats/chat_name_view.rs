//! Chat settings: the chat's name and its WhatsApp group's picture.
use dioxus::prelude::*;
use orkestr_v2_contracts::{
    ConversationArchive, ConversationProfile, ConversationRename, GroupChange, GroupPictureRequest,
};
use orkestr_v2_ui::session_scope::SessionScope;
use serde_json::{json, Value};

/// What the owner reads after a change. `what` is "name" or "picture".
fn outcome(what: &str, group: GroupChange) -> String {
    let saved = if what == "name" { "Chat renamed. " } else { "" };
    let group = match group {
        GroupChange::NoGroup if what == "name" => String::new(),
        GroupChange::NoGroup => "This chat has no WhatsApp group.".to_owned(),
        GroupChange::SeveralGroups => {
            format!("It has several WhatsApp groups; no group {what} was changed.")
        }
        GroupChange::Changed => format!("The WhatsApp group has the new {what}."),
        GroupChange::Refused => format!(
            "WhatsApp did not accept the group {what}. Orkestr's number may not be allowed to change this group."
        ),
        GroupChange::Unavailable => {
            format!("WhatsApp could not be reached; the group {what} is unchanged.")
        }
        GroupChange::Unknown => {
            format!("It is unclear whether the group {what} changed. You can try again.")
        }
    };
    format!("{saved}{group}").trim_end().to_owned()
}

#[component]
pub fn ChatName(
    conversation: String,
    csrf: String,
    session_scope: Signal<SessionScope>,
    onexpired: EventHandler<()>,
) -> Element {
    let owner = session_scope.read().generation();
    let mut chat = use_signal(|| None::<ConversationArchive>);
    let mut name = use_signal(String::new);
    let mut status = use_signal(String::new);
    let mut busy = use_signal(|| false);
    let root = format!("/api/v2/conversations/{conversation}");
    let read_path = format!("{root}/archive");
    use_future(move || {
        let path = read_path.clone();
        async move {
            let result =
                crate::transport::request::<ConversationArchive>("GET", &path, Value::Null, "", "")
                    .await;
            if !session_scope.read().is_current(owner) {
                return;
            }
            match result {
                Ok(value) => {
                    name.set(value.name.clone());
                    chat.set(Some(value));
                }
                Err(error) if error.status == 401 => onexpired.call(()),
                Err(error) => status.set(format!("Name unavailable: {}", error.message)),
            }
        }
    });
    let send = use_callback(move |(what, body): (&'static str, Value)| {
        if busy() {
            return;
        }
        busy.set(true);
        status.set(String::new());
        let route = if what == "name" {
            "name"
        } else {
            "group-picture"
        };
        let (path, csrf) = (format!("{root}/{route}"), csrf.clone());
        spawn(async move {
            let result =
                crate::transport::request::<ConversationProfile>("PUT", &path, body, &csrf, "")
                    .await;
            if !session_scope.read().is_current(owner) {
                return;
            }
            busy.set(false);
            match result {
                Ok(value) => {
                    if what == "name" {
                        name.set(value.name);
                    }
                    status.set(outcome(what, value.group));
                }
                Err(error) if error.status == 401 => onexpired.call(()),
                Err(error) => status.set(error.message),
            }
        });
    });
    let Some(current) = chat().filter(|chat| !chat.archived) else {
        return rsx! {
            if !status().is_empty() { p { role: "status", class: "chat-name-status", "{status}" } }
        };
    };
    let group = current.whatsapp_link == Some(true);
    rsx! {
        form { class: "settings-form chat-name", "aria-label": "Name",
            onsubmit: move |event: FormEvent| {
                event.prevent_default();
                send.call(("name", json!(ConversationRename { name: name().trim().to_owned() })));
            },
            label { r#for: "settings-name", "Name" }
            input { id: "settings-name", value: "{name}", maxlength: 100, disabled: busy(),
                oninput: move |e| name.set(e.value()) }
            if group {
                p { class: "field-help", "The WhatsApp group gets the same name. Everyone in it sees the change. The icon button replaces the group's present picture; it cannot be brought back from here." }
            }
            button { r#type: "submit", disabled: busy() || name().trim().is_empty(), "Rename" }
            if group {
                button { r#type: "button", disabled: busy(),
                    onclick: move |_| send.call(("picture", json!(GroupPictureRequest::default()))),
                    "Use the Orkestr icon as the group picture"
                }
            }
            if !status().is_empty() { p { role: "status", class: "chat-name-status", "{status}" } }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_outcome_never_claims_more_than_whatsapp_confirmed() {
        assert_eq!(outcome("name", GroupChange::NoGroup), "Chat renamed.");
        assert_eq!(
            outcome("picture", GroupChange::NoGroup),
            "This chat has no WhatsApp group."
        );
        assert_eq!(
            outcome("name", GroupChange::Changed),
            "Chat renamed. The WhatsApp group has the new name."
        );
        for group in [
            GroupChange::SeveralGroups,
            GroupChange::Refused,
            GroupChange::Unavailable,
            GroupChange::Unknown,
        ] {
            assert!(outcome("name", group).starts_with("Chat renamed. "));
            assert!(!outcome("picture", group).contains("has the new"));
        }
    }
}
