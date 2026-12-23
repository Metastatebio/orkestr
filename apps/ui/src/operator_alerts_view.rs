//! The inbox: alerts from every source, read and watched only while it is open.
use crate::{
    ledger_controller::{LedgerRequests, LedgerState},
    live, transport,
};
use dioxus::prelude::*;
use orkestr_v2_contracts::{
    operator_alerts::{AlertSnapshot, AlertState, AlertsSeen, OperatorAlert, PATH, SEEN_PATH},
    SidebarPage,
};
use orkestr_v2_ui::{
    ledger,
    route::{Route, Tab},
    session_scope::SessionScope,
    Draft,
};
use serde_json::{json, Value};
use std::{cmp::Reverse, collections::BTreeMap};

const WATCH_RETRY_MS: u32 = 60_000;

pub fn use_alerts(
    mut requests: LedgerRequests,
    scope: Signal<SessionScope>,
    onexpired: EventHandler<()>,
) -> Callback<()> {
    let generation = scope.peek().generation();
    let mut waiting = use_signal(|| None::<document::Eval>);
    let stop_wait = move || {
        if let Some(wait) = waiting.peek().as_ref() {
            let _ = wait.send(Value::Null);
        }
    };
    use_drop(move || {
        stop_wait();
        requests.alerts.set(None);
        requests.alerts_error.set(String::new());
    });
    use_future(move || async move {
        let mut since = Some(0);
        loop {
            let result =
                transport::request::<AlertSnapshot>("GET", PATH, Value::Null, "", "").await;
            if !scope.peek().is_current(generation) {
                return;
            }
            match result {
                Ok(snapshot) => {
                    requests.alerts.set(Some(snapshot));
                    requests.alerts_error.set(String::new());
                }
                Err(error) if error.status == 401 => {
                    onexpired.call(());
                    return;
                }
                Err(_) => requests
                    .alerts_error
                    .set("Inbox updates are unavailable.".into()),
            }
            loop {
                let wait = live::watch_only(PATH, since);
                waiting.set(Some(wait));
                let wake = wait.join::<live::Wake>().await;
                waiting.set(None);
                let Ok(wake) = wake else {
                    transport::sleep(WATCH_RETRY_MS).await;
                    continue;
                };
                since = Some(wake.version);
                if matches!(wake.reason.as_str(), "changed" | "aborted" | "retry")
                    || (wake.reason == "recovered" && !requests.alerts_error.peek().is_empty())
                {
                    break;
                }
            }
        }
    });
    use_callback(move |()| stop_wait())
}

fn groups(
    alerts: &[OperatorAlert],
    state: AlertState,
    digest: bool,
    seen_ms: i64,
) -> Vec<(&str, Vec<&OperatorAlert>)> {
    let mut by_source = BTreeMap::<&str, Vec<&OperatorAlert>>::new();
    for alert in alerts.iter().filter(|alert| {
        alert.state == state && alert.in_capability_digest() == digest && !alert.is_new(seen_ms)
    }) {
        by_source.entry(&alert.source).or_default().push(alert);
    }
    let mut groups: Vec<_> = by_source.into_iter().collect();
    for (_, rows) in &mut groups {
        rows.sort_by_key(|row| (Reverse(row.last_seen), row.name.as_str()));
    }
    groups.sort_by_key(|(source, rows)| (Reverse(rows[0].last_seen), *source));
    groups
}

/// The passive inbox: what is new on top, then what is open, then what closed
/// by itself. Nothing here notifies; the owner moves his own "seen" mark.
#[component]
pub fn Alerts(now_ms: i64, csrf: String) -> Element {
    let ledger = use_context::<LedgerState>();
    let mut requests = ledger.requests;
    let access = use_context::<crate::task_center_controller::TaskCenterAccess>();
    let retry = use_alerts(requests, ledger.scope, access.onexpired);
    let mut marking = use_signal(|| false);
    let mut notice = use_signal(String::new);
    let generation = ledger.scope.peek().generation();
    let mark = use_callback(move |seen_ms: i64| {
        if marking() {
            return;
        }
        let csrf = csrf.clone();
        marking.set(true);
        notice.set(String::new());
        spawn(async move {
            let result = transport::request::<AlertsSeen>(
                "PUT",
                SEEN_PATH,
                json!({ "seen_ms": seen_ms }),
                &csrf,
                "",
            )
            .await;
            marking.set(false);
            if !ledger.scope.peek().is_current(generation) {
                return;
            }
            match result {
                Ok(seen) => {
                    if let Some(snapshot) = requests.alerts.write().as_mut() {
                        snapshot.seen_ms = snapshot.seen_ms.max(seen.seen_ms);
                    }
                }
                Err(error) if error.status == 401 => access.onexpired.call(()),
                Err(error) => notice.set(format!("Not marked as seen. {}", error.message)),
            }
        });
    });
    let snapshot = requests.alerts.read();
    let error = requests.alerts_error.read();
    rsx! {
        section { class: "ledger-section operator-alerts", "aria-labelledby": "operator-alerts-title",
            h2 { id: "operator-alerts-title", "Inbox " span { class: "inbox-de", lang: "de", "Posteingang" } }
            if !error.is_empty() {
                p { class: "ledger-error", role: "alert", "{error}" }
                button { r#type: "button", class: "task-center-more",
                    onclick: move |_| retry.call(()), "Retry inbox" }
            }
            if !notice().is_empty() { p { class: "ledger-error", role: "alert", "{notice}" } }
            if let Some(snapshot) = snapshot.as_ref() {
                ul { class: "operator-alert-totals task-center-thread-counts", "aria-label": "Inbox totals",
                    li { "{snapshot.totals.firing} open" }
                    li { "{snapshot.totals.resolved} closed" }
                }
                if snapshot.totals.firing == 0 {
                    p { class: "ledger-status", "Nothing open." }
                }
                if snapshot.truncated {
                    p { class: "ledger-status", "Showing the most recent entries. Some are omitted." }
                }
                {
                    let fresh = new_entries(&snapshot.alerts, snapshot.seen_ms);
                    let newest = fresh.first().map_or(0, |alert| alert.first_seen);
                    let count = fresh.len();
                    rsx! {
                        if count > 0 {
                            section { class: "inbox-new", "aria-labelledby": "inbox-new-title",
                                h3 { id: "inbox-new-title", "New ({count})" }
                                button { r#type: "button", class: "task-center-more inbox-all-seen", disabled: marking(),
                                    onclick: move |_| mark.call(newest), "Mark all as seen" }
                                ul { class: "ledger-cards",
                                    for alert in fresh {
                                        {
                                            let at = alert.first_seen;
                                            rsx! {
                                                Card { key: "{alert.id}", alert: alert.clone(), now_ms, show_source: true,
                                                    button { r#type: "button", class: "inbox-seen", disabled: marking(),
                                                        "aria-label": "Mark {alert.title} and everything older as seen",
                                                        onclick: move |_| mark.call(at), "Seen up to here" }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                {render_groups(&snapshot.alerts, AlertState::Firing, false, snapshot.seen_ms, now_ms)}
                if snapshot.alerts.iter().any(OperatorAlert::in_capability_digest) {
                    details { class: "operator-alerts-resolved",
                        summary { "Capability alert digest" }
                        {render_groups(&snapshot.alerts, AlertState::Firing, true, snapshot.seen_ms, now_ms)}
                    }
                }
                if snapshot.totals.resolved > 0 {
                    details { class: "operator-alerts-resolved",
                        summary { "Closed ({snapshot.totals.resolved})" }
                        if !snapshot.alerts.iter().any(|alert| alert.state == AlertState::Resolved) {
                            p { class: "ledger-status", "Closed entries are omitted from this view." }
                        }
                        {render_groups(&snapshot.alerts, AlertState::Resolved, false, snapshot.seen_ms, now_ms)}
                    }
                }
            } else if error.is_empty() {
                p { class: "ledger-status", role: "status", "Loading inbox…" }
            }
        }
    }
}

/// What started after the owner's mark, newest first.
fn new_entries(alerts: &[OperatorAlert], seen_ms: i64) -> Vec<&OperatorAlert> {
    let mut rows: Vec<_> = alerts.iter().filter(|a| a.is_new(seen_ms)).collect();
    rows.sort_by_key(|a| (Reverse(a.first_seen), a.id.as_str()));
    rows
}

fn render_groups(
    alerts: &[OperatorAlert],
    state: AlertState,
    digest: bool,
    seen_ms: i64,
    now_ms: i64,
) -> Element {
    rsx! {
        for (source, alerts) in groups(alerts, state, digest, seen_ms) {
            section { class: "ledger-group operator-alert-group", key: "{source}",
                h3 { "{source}" }
                ul { class: "ledger-cards",
                    for alert in alerts {
                        Card { key: "{alert.id}", alert: alert.clone(), now_ms }
                    }
                }
            }
        }
    }
}

#[component]
fn Card(
    alert: OperatorAlert,
    now_ms: i64,
    #[props(default)] show_source: bool,
    #[props(default)] children: Element,
) -> Element {
    let started = ledger::ago(now_ms, alert.first_seen);
    let last = ledger::ago(now_ms, alert.last_seen);
    rsx! {
        li { class: "operator-alert",
            h4 { "{alert.title}" }
            div { class: "operator-alert-meta",
                span { class: "operator-alert-badge", "data-severity": alert.severity.as_str(), "{alert.severity.as_str()}" }
                if alert.state == AlertState::Resolved {
                    span { class: "operator-alert-badge", "closed" }
                }
                if show_source { span { "{alert.source}" } }
                span { class: "operator-alert-name", "{alert.name}" }
                span { "× {alert.count}" }
                span { "Since {started} · last {last}" }
                if let Some(case) = &alert.case_id {
                    span { "{case}" }
                }
            }
            if let Some(what) = &alert.what {
                p { "{what}" }
            }
            if let Some(impact) = &alert.impact {
                p { strong { "Impact " } "{impact}" }
            }
            if let Some(action) = &alert.action {
                p { strong { "Action " } "{action}" }
            }
            if let Some(link) = alert.link.as_ref().filter(|url| url.starts_with("https://")) {
                a { href: "{link}", target: "_blank", rel: "noopener noreferrer", "aria-label": "Details for {alert.title}", "Details" }
            }
            div { class: "inbox-actions",
                {children}
                SendToChat { alert: alert.clone() }
            }
        }
    }
}

/// The message the owner gets to edit before he sends it himself.
fn handoff_text(alert: &OperatorAlert) -> String {
    let mut lines = vec![
        format!("From my Orkestr inbox: {}", alert.title),
        format!(
            "Source: {} / {} ({}, seen {} times)",
            alert.source,
            alert.name,
            alert.severity.as_str(),
            alert.count
        ),
    ];
    lines.extend(alert.what.clone());
    lines.extend(alert.impact.as_ref().map(|text| format!("Impact: {text}")));
    lines.extend(alert.action.as_ref().map(|text| format!("Action: {text}")));
    lines.extend(alert.link.clone());
    lines.join("\n")
}

/// Puts the entry into a chat's message box and opens that chat. Nothing is
/// sent: the owner presses Send there.
#[component]
fn SendToChat(alert: OperatorAlert) -> Element {
    let ledger = use_context::<LedgerState>();
    let access = use_context::<crate::task_center_controller::TaskCenterAccess>();
    let mut drafts = use_context::<Signal<BTreeMap<String, Draft>>>();
    let mut open = use_signal(|| false);
    let mut chats = use_signal(|| None::<Result<Vec<(String, String)>, String>>);
    let mut search = use_signal(String::new);
    let generation = ledger.scope.peek().generation();
    let toggle = move |_| {
        open.toggle();
        if !open() {
            return;
        }
        chats.set(None);
        spawn(async move {
            let result =
                transport::request::<SidebarPage>("GET", "/api/v2/sidebar", Value::Null, "", "")
                    .await;
            if !ledger.scope.peek().is_current(generation) {
                return;
            }
            chats.set(Some(match result {
                Ok(page) => Ok(page
                    .entries
                    .into_iter()
                    .filter_map(|entry| Some((entry.conversation_id?.to_string(), entry.name)))
                    .collect()),
                Err(error) if error.status == 401 => {
                    access.onexpired.call(());
                    return;
                }
                Err(error) => Err(error.message),
            }));
        });
    };
    let wanted = search().trim().to_lowercase();
    let label = alert.title.clone();
    rsx! {
        button { r#type: "button", class: "inbox-send", "aria-expanded": "{open}",
            "aria-label": "Send {label} to a chat", onclick: toggle, "Send to chat" }
        if open() {
            div { class: "inbox-chats", role: "group", "aria-label": "Choose a chat",
                match chats.read().as_ref() {
                    None => rsx! { p { role: "status", "Loading chats…" } },
                    Some(Err(message)) => rsx! { p { role: "alert", "Chats unavailable. {message}" } },
                    Some(Ok(list)) => rsx! {
                        input { r#type: "search", placeholder: "Search chats", "aria-label": "Search chats", value: "{search}",
                            oninput: move |event| search.set(event.value()) }
                        ul {
                            for (id, name) in list.iter().filter(|(_, name)| name.to_lowercase().contains(&wanted)).take(8).cloned() {
                                li { key: "{id}",
                                    button { r#type: "button", onclick: {
                                        let text = handoff_text(&alert);
                                        move |_| {
                                            {
                                                let mut drafts = drafts.write();
                                                let draft = drafts.entry(id.clone()).or_default();
                                                let text = if draft.text.trim().is_empty() {
                                                    text.clone()
                                                } else {
                                                    format!("{}\n\n{text}", draft.text)
                                                };
                                                draft.edit(text);
                                            }
                                            let hash = json!(Route::Conversation { id: id.clone(), tab: Tab::Chat }.hash());
                                            let _ = document::eval(&format!("location.hash={hash};return null;"));
                                        }
                                    }, "{name}" }
                                }
                            }
                        }
                        p { class: "field-help", "The text is put into that chat's message box. You send it." }
                    },
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orkestr_v2_contracts::operator_alerts::Severity;

    fn alert(id: &str, first_seen: i64) -> OperatorAlert {
        OperatorAlert {
            id: id.into(),
            source: "Monitors".into(),
            name: "disk".into(),
            severity: Severity::Warn,
            state: AlertState::Firing,
            action_item: false,
            case_id: None,
            title: "Disk is filling up".into(),
            what: Some("84% used".into()),
            impact: None,
            action: Some("Look at old builds".into()),
            link: Some("https://example.invalid/disk".into()),
            first_seen,
            last_seen: first_seen,
            count: 3,
            resolved_at: None,
            updated_ms: first_seen,
        }
    }

    #[test]
    fn new_entries_start_after_the_mark_and_leave_their_group() {
        let alerts = [alert("a", 10), alert("b", 30), alert("c", 20)];
        let ids = |rows: Vec<&OperatorAlert>| rows.iter().map(|a| a.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(new_entries(&alerts, 0)), ["b", "c", "a"]);
        assert_eq!(ids(new_entries(&alerts, 20)), ["b"]);
        let open = groups(&alerts, AlertState::Firing, false, 20);
        assert_eq!(ids(open[0].1.clone()), ["c", "a"]);
        assert!(groups(&alerts, AlertState::Firing, false, 0).is_empty());
    }

    #[test]
    fn the_hand_off_text_names_the_problem_and_its_link() {
        assert_eq!(
            handoff_text(&alert("a", 1)),
            "From my Orkestr inbox: Disk is filling up\nSource: Monitors / disk (warn, seen 3 times)\n84% used\nAction: Look at old builds\nhttps://example.invalid/disk"
        );
    }
}
