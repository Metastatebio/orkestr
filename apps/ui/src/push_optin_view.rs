//! Settings > This device: notifications on this device, and the switch in a
//! chat's settings that mutes its answers.
//! The browser work runs in `push_optin.mjs`. Shown only when the server
//! offers push (`push_v1`); notification permission is asked only after the
//! owner taps the button.
use dioxus::prelude::*;
use serde_json::{json, Value};

fn script(call: &str) -> String {
    let source = include_str!("push_optin.mjs").replace("export ", "");
    format!("{source}\nreturn {call};")
}

async fn run(call: &str) -> String {
    document::eval(&script(call))
        .join::<String>()
        .await
        .unwrap_or_else(|_| "error".to_owned())
}

#[component]
pub fn PushOptIn(csrf: String, onexpired: EventHandler<()>) -> Element {
    let mut state = use_signal(|| "checking".to_owned());
    let mut busy = use_signal(|| false);
    use_effect(move || {
        spawn(async move {
            state.set(run("await pushState(window)").await);
        });
    });
    use_effect(move || {
        if state() == "expired" {
            onexpired.call(());
        }
    });
    let current = state();
    if matches!(current.as_str(), "disabled" | "checking" | "expired") {
        return rsx! {};
    }
    let csrf_json = serde_json::to_string(&csrf).unwrap_or_else(|_| "\"\"".to_owned());
    let act = move |call: &'static str| {
        let csrf_json = csrf_json.clone();
        move |_| {
            let csrf_json = csrf_json.clone();
            spawn(async move {
                busy.set(true);
                state.set(run(&format!("await {call}(window, {csrf_json})")).await);
                busy.set(false);
            });
        }
    };
    rsx! {
        div { class: "push-optin", role: "group", "aria-label": "Notifications",
            "data-push-state": "{current}",
            h3 { "Notifications" }
            match current.as_str() {
                "on" => rsx! {
                    p { "This device gets a notification when a chat has an answer or a message for you, needs your approval, or an operator alert starts. Mute a chat under More → Chat settings." }
                    button { r#type: "button", disabled: busy(), onclick: act("turnOff"), "Turn off notifications" }
                },
                "off" => rsx! {
                    p { "Get a notification on this device when a chat has an answer or a message for you, needs your approval, or an operator alert starts. It names the chat or alert, never what was written." }
                    button { r#type: "button", disabled: busy(), onclick: act("turnOn"), "Turn on notifications" }
                },
                // The store did not answer: the server may or may not have it.
                // Trying again repeats the same store (no new permission prompt).
                "pending" => rsx! {
                    p { role: "status", "Orkestr could not confirm notifications with the server. They may not be on yet." }
                    button { r#type: "button", disabled: busy(), onclick: act("turnOn"), "Try again" }
                },
                // The server sends nothing any more; only the browser's own
                // cleanup is left.
                "off_cleanup" => rsx! {
                    p { role: "status", "Notifications are off. This browser could not remove its notification subscription; nothing is sent to it." }
                    button { r#type: "button", disabled: busy(), onclick: act("turnOff"), "Try again" }
                },
                "denied" => rsx! { p { role: "status", "Notifications for Orkestr are blocked in this browser. Allow them in the browser's site settings, then come back here." } },
                "not_remembered" => rsx! { p { "To get notifications on this device, sign out and sign in again with Stay signed in on this device." } },
                "unsupported" => rsx! { p { "This browser cannot show notifications from Orkestr here. Installed apps and https addresses usually can." } },
                _ => rsx! {
                    p { role: "status", "Notifications could not be changed." }
                    button { r#type: "button", disabled: busy(), onclick: move |_| {
                        spawn(async move { state.set(run("await pushState(window)").await); });
                    }, "Try again" }
                },
            }
        }
    }
}

#[derive(serde::Deserialize)]
struct Mute {
    muted: bool,
}

/// One chat's switch, for every device of the owner. Shown only when the
/// server offers notifications.
#[component]
pub fn ChatNotifications(
    conversation: String,
    csrf: String,
    onexpired: EventHandler<()>,
) -> Element {
    let path = format!("/api/v2/push/conversations/{conversation}");
    let mut muted = use_signal(|| None::<bool>);
    let mut busy = use_signal(|| false);
    let mut status = use_signal(String::new);
    let read_path = path.clone();
    use_future(move || {
        let path = read_path.clone();
        async move {
            match crate::transport::request::<Mute>("GET", &path, Value::Null, "", "").await {
                Ok(value) => muted.set(Some(value.muted)),
                Err(error) if error.status == 401 => onexpired.call(()),
                // 404: this server has notifications off, so there is no switch.
                Err(_) => {}
            }
        }
    });
    let Some(current) = muted() else {
        return rsx! {};
    };
    rsx! {
        section { class: "settings-form chat-notifications", "aria-label": "Notifications",
            h3 { "Notifications" }
            label { class: "checkbox",
                input { id: "settings-notify", r#type: "checkbox", disabled: busy(), checked: !current,
                    onchange: move |event| {
                        let wanted = !event.checked();
                        let (path, csrf) = (path.clone(), csrf.clone());
                        busy.set(true);
                        status.set(String::new());
                        spawn(async move {
                            let result = crate::transport::request::<Mute>("PUT", &path, json!({"muted": wanted}), &csrf, "").await;
                            busy.set(false);
                            match result {
                                Ok(value) => muted.set(Some(value.muted)),
                                Err(error) if error.status == 401 => onexpired.call(()),
                                Err(error) => {
                                    // Read again and show the stored choice, not the tap.
                                    muted.set(None);
                                    let stored = crate::transport::request::<Mute>("GET", &path, Value::Null, "", "").await;
                                    muted.set(Some(stored.map_or(current, |value| value.muted)));
                                    status.set(format!("Not confirmed. {}", error.message));
                                }
                            }
                        });
                    }
                }
                "Notify me about answers and messages in this chat"
            }
            p { class: "field-help", "On every device with notifications on. Approvals always notify." }
            if !status().is_empty() { p { role: "status", "{status}" } }
        }
    }
}
