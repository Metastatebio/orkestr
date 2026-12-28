//! The inbox: alerts from every source, read and watched only while it is open.
use crate::{
    ledger_controller::{LedgerRequests, LedgerState},
    live, transport,
};
use dioxus::prelude::*;
use orkestr_v2_contracts::{
    operator_alerts::{AlertSnapshot, AlertState, AlertsSeen, OperatorAlert, PATH, SEEN_PATH},
    task_center::{ServiceLevel, ServiceLevels, SERVICE_LEVELS_PATH},
    SidebarEntry,
};
use orkestr_v2_ui::{
    ledger,
    route::{Route, Tab},
    session_scope::SessionScope,
    sidebar::relative_time,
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
    seen: i64,
) -> Vec<(&str, Vec<&OperatorAlert>)> {
    let mut by_source = BTreeMap::<&str, Vec<&OperatorAlert>>::new();
    for alert in alerts.iter().filter(|alert| {
        alert.state == state
            && alert.copied_from().is_none()
            && alert.in_capability_digest() == digest
            && !alert.is_new(seen)
    }) {
        // A producer without a source uses the name for both.
        let source = if alert.source == alert.name {
            "Other"
        } else {
            alert.source.as_str()
        };
        by_source.entry(source).or_default().push(alert);
    }
    let mut groups: Vec<_> = by_source.into_iter().collect();
    for (_, rows) in &mut groups {
        rows.sort_by_key(|row| (Reverse(row.last_seen), row.name.as_str()));
    }
    groups.sort_by_key(|(source, rows)| (Reverse(rows[0].last_seen), *source));
    groups
}

/// The last measurement; read once when the list is opened.
#[component]
fn ServiceLevelList(now_ms: i64) -> Element {
    let read = use_resource(|| {
        crate::task_center_client::get::<Option<ServiceLevels>>(SERVICE_LEVELS_PATH)
    });
    let read = read.read();
    rsx! {
        match read.as_ref() {
            None => rsx! { p { class: "ledger-status", "Loading…" } },
            Some(Ok(Some(read))) => rsx! {
                ul { class: "service-levels",
                    for level in &read.levels {
                        li { key: "{level.name}", "{level.title} · ", strong { {level_text(level)} } }
                    }
                }
                p { class: "ledger-status", "Last 28 days, measured {relative_time(now_ms, Some(read.read_ms))}." }
            },
            Some(_) => rsx! { p { class: "ledger-error", "Unknown. The service levels could not be read." } },
        }
    }
}

fn level_text(level: &ServiceLevel) -> String {
    let Some(value) = level.value else {
        return "nothing to measure yet".into();
    };
    let (share, limit) = if level.percent {
        (" %", "at least")
    } else {
        ("", "at most")
    };
    let state = if level.met() == Some(true) {
        "met"
    } else {
        "missed"
    };
    // Cut, not rounded: 98.97 is not 99.
    let value = (value * 10.0).floor() / 10.0;
    format!("{state}: {value}{share}, {limit} {}{share}", level.limit)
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
    let mut copied = use_signal(|| false);
    let mut levels = use_signal(|| false);
    let generation = ledger.scope.peek().generation();
    let mark = use_callback(move |seen: i64| {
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
                json!({ "seen": seen }),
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
                    let mut omitted = false;
                    if let Some(snapshot) = requests.alerts.write().as_mut() {
                        snapshot.seen = snapshot.seen.max(seen.seen);
                        omitted = snapshot.truncated;
                    }
                    if omitted {
                        // New ones that did not fit take the free places.
                        retry.call(());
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
            div { class: "inbox-views", role: "group", "aria-label": "Show",
                button { r#type: "button", "aria-pressed": "{!copied()}", onclick: move |_| copied.set(false), "Alerts" }
                button { r#type: "button", "aria-pressed": "{copied}", onclick: move |_| copied.set(true), "Mail and GitHub" }
            }
            if let Some(snapshot) = snapshot.as_ref().filter(|_| copied()) {
                CopiedItems { alerts: snapshot.alerts.clone(), now_ms }
            } else if let Some(snapshot) = snapshot.as_ref() {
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
                    let fresh = new_entries(&snapshot.alerts, snapshot.seen);
                    let newest = fresh.first().map_or(0, |alert| alert.opened);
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
                                            let at = alert.opened;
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
                {render_groups(&snapshot.alerts, AlertState::Firing, false, snapshot.seen, now_ms)}
                if snapshot.alerts.iter().any(|alert| alert.in_capability_digest() && !alert.is_new(snapshot.seen)) {
                    details { class: "operator-alerts-resolved",
                        summary { "Capability alert digest" }
                        {render_groups(&snapshot.alerts, AlertState::Firing, true, snapshot.seen, now_ms)}
                    }
                }
                if snapshot.totals.resolved > 0 {
                    details { class: "operator-alerts-resolved",
                        summary { "Closed ({snapshot.totals.resolved})" }
                        if !snapshot.alerts.iter().any(|alert| alert.state == AlertState::Resolved) {
                            p { class: "ledger-status", "Closed entries are omitted from this view." }
                        }
                        {render_groups(&snapshot.alerts, AlertState::Resolved, false, snapshot.seen, now_ms)}
                    }
                }
                details { class: "operator-alerts-resolved",
                    ontoggle: move |_| levels.set(true),
                    summary { "Service levels" }
                    if levels() { ServiceLevelList { now_ms } }
                }
            } else if error.is_empty() {
                p { class: "ledger-status", role: "status", "Loading inbox…" }
            }
        }
    }
}

/// Mails and GitHub items by source, newest first. A stranger wrote the text: it
/// is shown as text with one link, and there is no way from here into a chat.
#[component]
fn CopiedItems(alerts: Vec<OperatorAlert>, now_ms: i64) -> Element {
    let mut sources = BTreeMap::<&str, Vec<&OperatorAlert>>::new();
    for item in &alerts {
        if let Some(source) = item.copied_from() {
            sources.entry(source).or_default().push(item);
        }
    }
    rsx! {
        if sources.is_empty() { p { class: "ledger-status", "Nothing here." } }
        for (source, items) in sources {
            section { class: "ledger-group operator-alert-group", key: "{source}",
                h3 { "{source}" }
                ul { class: "ledger-cards",
                    for item in items {
                        li { class: "operator-alert copied-item", key: "{item.id}",
                            h4 { "{item.title}" }
                            div { class: "operator-alert-meta",
                                if let Some(from) = &item.what { span { "{from}" } }
                                span { {ledger::ago(now_ms, item.last_seen)} }
                            }
                            if let Some(link) = item.link.as_ref().filter(|url| url.starts_with("https://")) {
                                a { href: "{link}", target: "_blank", rel: "noopener noreferrer", "aria-label": "Open {item.title}", "Open" }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// What opened after the owner's mark, newest first.
fn new_entries(alerts: &[OperatorAlert], seen: i64) -> Vec<&OperatorAlert> {
    let mut rows: Vec<_> = alerts
        .iter()
        .filter(|a| a.copied_from().is_none() && a.is_new(seen))
        .collect();
    rows.sort_by_key(|a| Reverse(a.opened));
    rows
}

fn render_groups(
    alerts: &[OperatorAlert],
    state: AlertState,
    digest: bool,
    seen: i64,
    now_ms: i64,
) -> Element {
    rsx! {
        for (source, alerts) in groups(alerts, state, digest, seen) {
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
    // The current opening; the first sighting may be a much earlier incident.
    let since = if alert.opened > 0 {
        alert.opened
    } else {
        alert.first_seen
    };
    let started = ledger::ago(now_ms, since);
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
            if alert.end_unknown() { p { strong { "How it ended " } "not successful, or unknown" } }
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
                SendToChat { alert: alert.clone(), now_ms }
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

/// The chats the sidebar last loaded; the workspace keeps them up to date.
#[derive(Clone, Copy)]
pub struct LoadedChats(pub Signal<Vec<SidebarEntry>>);

/// One chat the owner can pick.
#[derive(Debug, PartialEq)]
struct Destination {
    id: String,
    name: String,
    /// What tells it apart: its WhatsApp group, last activity and last message,
    /// and its id when another chat has the same name.
    detail: String,
}

/// A name as the page shows it: the browser drops outer spaces and shows a run
/// of them as one. Case is ignored as well.
fn shown_name(name: &str) -> String {
    let words: Vec<_> = name.split_whitespace().collect();
    words.join(" ").to_lowercase()
}

fn destinations(entries: &[SidebarEntry], search: &str, now_ms: i64) -> Vec<Destination> {
    let wanted = search.trim().to_lowercase();
    let chats = || {
        entries
            .iter()
            .filter(|entry| !entry.hidden)
            .filter_map(|entry| Some((entry, entry.conversation_id.as_ref()?.to_string())))
    };
    chats()
        .filter(|(entry, _)| entry.name.to_lowercase().contains(&wanted))
        .take(8)
        .map(|(entry, id)| {
            let mut detail = Vec::new();
            if let Some(group) = entry
                .whatsapp
                .as_ref()
                .filter(|group| **group != entry.name)
            {
                detail.push(format!("WhatsApp: {group}"));
            }
            let active = relative_time(now_ms, entry.last_activity_ms);
            if !active.is_empty() {
                detail.push(active);
            }
            if let Some(preview) = &entry.preview {
                detail.push(preview.text.chars().take(60).collect());
            }
            let same_name: Vec<_> = chats()
                .filter(|(other, other_id)| {
                    *other_id != id && shown_name(&other.name) == shown_name(&entry.name)
                })
                .map(|(_, other_id)| other_id)
                .collect();
            if !same_name.is_empty() {
                // The short id, or the whole one when even that is the same.
                let short = &id[..8];
                let whole = same_name.iter().any(|other| other.starts_with(short));
                detail.push(format!("id {}", if whole { id.as_str() } else { short }));
            }
            Destination {
                name: entry.name.clone(),
                detail: detail.join(" · "),
                id,
            }
        })
        .collect()
}

/// Puts the entry into a chat's message box and opens that chat. Nothing is
/// sent: the owner presses Send there.
#[component]
fn SendToChat(alert: OperatorAlert, now_ms: i64) -> Element {
    let chats = use_context::<LoadedChats>();
    let mut drafts = use_context::<Signal<BTreeMap<String, Draft>>>();
    let mut open = use_signal(|| false);
    let mut search = use_signal(String::new);
    let label = alert.title.clone();
    rsx! {
        button { r#type: "button", class: "inbox-send", "aria-expanded": "{open}",
            "aria-label": "Send {label} to a chat", onclick: move |_| open.toggle(), "Send to chat" }
        if open() {
            div { class: "inbox-chats", role: "group", "aria-label": "Choose a chat",
                input { r#type: "search", placeholder: "Search chats", "aria-label": "Search chats", value: "{search}",
                    oninput: move |event| search.set(event.value()) }
                if chats.0.read().is_empty() { p { role: "status", "Chats are not loaded yet." } }
                ul {
                    for chat in destinations(&chats.0.read(), &search(), now_ms) {
                        li { key: "{chat.id}",
                            button { r#type: "button", onclick: {
                                let text = handoff_text(&alert);
                                let id = chat.id.clone();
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
                            },
                                span { class: "inbox-chat-name", "{chat.name}" }
                                span { class: "inbox-chat-detail", "{chat.detail}" }
                            }
                        }
                    }
                }
                p { class: "field-help", "The text is put into that chat's message box. You send it." }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orkestr_v2_contracts::operator_alerts::Severity;

    #[test]
    fn chats_with_the_same_name_are_told_apart() {
        let chat = |id: &str, name: &str, extra: Value| {
            let mut value = json!({
                "key": format!("v2:{id}"), "source": "v2", "name": name, "conversation_id": id,
                "v1_thread_id": null, "parent_key": null, "last_activity_ms": 1_000_000,
                "preview": null, "unread": 0,
                "activity": {"fast": false, "deep": false, "workers": 0},
                "read_only": false, "coordinator": false, "read_marker": 0
            });
            for (key, field) in extra.as_object().unwrap() {
                value[key] = field.clone();
            }
            serde_json::from_value::<SidebarEntry>(value).unwrap()
        };
        let (a, b, c) = (
            "11111111-0000-4000-8000-000000000000",
            "22222222-0000-4000-8000-000000000000",
            "33333333-0000-4000-8000-000000000000",
        );
        let preview = json!({"preview": {"author": "owner", "text": "Water the plants"}});
        let entries = [
            chat(a, "Garden", preview),
            chat(b, "Garden", json!({"whatsapp": "Allotment"})),
            chat(c, "Travel", json!({})),
            chat(
                "44444444-0000-4000-8000-000000000000",
                "Garden",
                json!({"hidden": true}),
            ),
        ];
        let found = destinations(&entries, "gard", 1_000_000);
        assert_eq!(
            found.iter().map(|d| d.id.as_str()).collect::<Vec<_>>(),
            [a, b]
        );
        assert!(found[0].detail.ends_with("Water the plants · id 11111111"));
        assert!(found[1].detail.starts_with("WhatsApp: Allotment · "));
        assert!(found[1].detail.ends_with("id 22222222"));
        let travel = destinations(&entries, "travel", 1_000_000);
        assert!(!travel[0].detail.contains("id "));
        // The same first eight characters: the whole id.
        let twin = "11111111-0000-4000-8000-000000000001";
        let entries = [
            chat(a, "Garden", json!({})),
            chat(twin, "garden ", json!({})),
        ];
        let found = destinations(&entries, "", 1_000_000);
        assert!(found[0].detail.ends_with(&format!("id {a}")));
        assert!(found[1].detail.ends_with(&format!("id {twin}")));
        // The browser shows a run of spaces as one.
        let entries = [
            chat(a, "Ops East", json!({})),
            chat(b, " Ops \t East", json!({})),
            chat(c, "OpsEast", json!({})),
        ];
        let found = destinations(&entries, "", 1_000_000);
        assert!(found[0].detail.ends_with("id 11111111"));
        assert!(found[1].detail.ends_with("id 22222222"));
        assert!(!found[2].detail.contains("id "));
    }

    fn alert(id: &str, opened: i64) -> OperatorAlert {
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
            first_seen: 1,
            last_seen: opened,
            count: 3,
            resolved_at: None,
            updated_ms: opened,
            opened,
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
        let mut mail = alert("mail", 40);
        mail.source = "inbox:Mail".into();
        assert!(new_entries(std::slice::from_ref(&mail), 0).is_empty());
        assert!(groups(&[mail], AlertState::Firing, false, 50).is_empty());
        let mut plain = alert("d", 5);
        plain.source = plain.name.clone();
        assert_eq!(groups(&[plain], AlertState::Firing, false, 5)[0].0, "Other");
    }

    #[test]
    fn the_hand_off_text_names_the_problem_and_its_link() {
        assert_eq!(
            handoff_text(&alert("a", 1)),
            "From my Orkestr inbox: Disk is filling up\nSource: Monitors / disk (warn, seen 3 times)\n84% used\nAction: Look at old builds\nhttps://example.invalid/disk"
        );
    }
}
