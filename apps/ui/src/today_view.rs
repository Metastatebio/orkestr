//! The one list: needs you, stuck, running. One line per chat.
use crate::{
    ledger_card::AnswerControls, task_center_client, task_center_controller::TaskCenterAccess,
    task_center_rows::chat_title, transport,
};
use dioxus::prelude::*;
use orkestr_v2_contracts::{
    ledger::{BlockedOn, NeedsYouRequest},
    task_center::{
        Blocked, NeedsOwner, NotInList, NotStarted, RunningChat, StuckChat, Today, TODAY_PATH,
    },
};
use orkestr_v2_ui::{
    ledger, message_time,
    route::{Route, Tab},
    task_center::{blocked_text, broken_text, stuck_text},
    thread_answer::answer_in_list,
};
use serde_json::Value;

/// Read again this long after the last answer, while the page is visible.
const EVERY_MS: u32 = 5_000;

/// The last good reading of one group, and whether the newest one failed.
#[derive(Clone, PartialEq)]
struct Group<T> {
    read_ms: i64,
    rows: Option<T>,
    failed: bool,
}

impl<T> Default for Group<T> {
    fn default() -> Self {
        Self {
            read_ms: 0,
            rows: None,
            failed: false,
        }
    }
}

impl<T> Group<T> {
    fn update(&mut self, read_ms: i64, rows: Option<T>) {
        self.failed = rows.is_none();
        if rows.is_some() {
            (self.read_ms, self.rows) = (read_ms, rows);
        }
    }
}

#[derive(Clone, Default, PartialEq)]
struct Groups {
    needs_you: Group<NeedsOwner>,
    not_started: Group<Vec<NotStarted>>,
    stuck: Group<Vec<StuckChat>>,
    running: Group<Vec<RunningChat>>,
    blocked: Group<Vec<Blocked>>,
    not_in_list: Group<Vec<NotInList>>,
}

#[component]
pub fn TodayList(csrf: String) -> Element {
    let access = use_context::<TaskCenterAccess>();
    let ledger = access.ledger;
    let mut groups = use_signal(Groups::default);
    let mut again = use_signal(|| 0_u64);
    // A question that opens, changes or closes on the live channel reads the
    // list at once; so does the owner's own answer.
    let questions = use_memo(move || {
        let snapshot = ledger.requests.snapshot.read();
        snapshot.as_ref().map(ledger::NeedsYou::sequence)
    });
    let _read = use_resource(move || {
        let _ = (again(), questions(), (ledger.write_revision)());
        let session = access.session();
        async move {
            let result = task_center_client::get::<Today>(TODAY_PATH).await;
            if !access.current(session) {
                return;
            }
            let read = result.unwrap_or_else(|error| {
                access.read_error(error);
                Today::default()
            });
            groups.with_mut(|groups| {
                groups.needs_you.update(read.read_ms, read.needs_you);
                groups.not_started.update(read.read_ms, read.not_started);
                groups.stuck.update(read.read_ms, read.stuck);
                groups.running.update(read.read_ms, read.running);
                groups.blocked.update(read.read_ms, read.blocked);
                groups.not_in_list.update(read.read_ms, read.not_in_list);
            });
            transport::sleep(EVERY_MS).await;
            while document::eval("return document.hidden === true;")
                .join::<bool>()
                .await
                .unwrap_or_default()
            {
                transport::sleep(1_000).await;
            }
            again += 1;
        }
    });
    let groups = groups.read();
    let now = (ledger.clock)().max(groups.needs_you.read_ms);
    let needs_you = groups.needs_you.rows.as_ref();
    let requests = needs_you.map_or(&[][..], |rows| &rows.requests);
    let remaining = needs_you.map_or(0, |rows| rows.remaining);
    let alerts = needs_you.map_or(&[][..], |rows| &rows.alerts);
    let not_started = groups.not_started.rows.as_deref().unwrap_or_default();
    let stuck = groups.stuck.rows.as_deref().unwrap_or_default();
    let running = groups.running.rows.as_deref().unwrap_or_default();
    let not_in_list = groups.not_in_list.rows.as_deref().unwrap_or_default();
    let blocked = groups.blocked.rows.as_deref().unwrap_or_default();
    // Only what names nobody is put away when it gets old.
    let (unchecked, checked): (Vec<_>, Vec<_>) =
        (blocked.iter()).partition(|row| row.on.is_none() && unchecked(row, now));
    let (on_owner, on_others): (Vec<_>, Vec<_>) =
        (checked.into_iter()).partition(|row| row.on == Some(BlockedOn::Owner));
    rsx! {
        section { "aria-labelledby": "today-needs-you",
            h3 { id: "today-needs-you", "Needs you" }
            GroupState { read_ms: groups.needs_you.read_ms, now,
                failed: groups.needs_you.failed || groups.blocked.failed,
                empty: needs_you.is_some() && requests.is_empty() && alerts.is_empty() && on_owner.is_empty(),
                nothing: "Nothing needs you" }
            if remaining > 0 { p { "{remaining} more chats have a question for you. They appear when these are answered." } }
            ul {
                for row in requests {
                    Question { key: "{row.item.request.id}", item: row.item.clone(), more: row.more, now }
                }
                for (n, row) in on_owner.into_iter().enumerate() {
                    BlockedRow { key: "{n}", row: row.clone(), now }
                }
                for alert in alerts {
                    li { key: "{alert.id}", class: "today-row",
                        a { href: Route::LedgerAlerts.hash(), "{alert.title}" }
                        Since { at: alert.since_ms, now }
                        if let Some(action) = &alert.action { p { class: "today-next", "Next: {action}" } }
                    }
                }
            }
        }
        section { "aria-labelledby": "today-stuck",
            h3 { id: "today-stuck", "Stuck" }
            GroupState { read_ms: groups.stuck.read_ms, now,
                failed: groups.stuck.failed || groups.not_started.failed,
                empty: groups.stuck.rows.is_some() && stuck.is_empty() && not_started.is_empty(),
                nothing: "Nothing is stuck" }
            ul {
                for row in not_started {
                    NotStartedRow { key: "{row.message_id}", row: row.clone(), csrf: csrf.clone(), now,
                        ondone: move |()| again += 1 }
                }
                for row in stuck {
                    StuckRow { key: "{row.conversation.id}", row: row.clone(), csrf: csrf.clone(), now,
                        ondone: move |()| again += 1 }
                }
            }
        }
        section { "aria-labelledby": "today-waiting",
            h3 { id: "today-waiting", "Waiting for others" }
            GroupState { read_ms: groups.blocked.read_ms, failed: groups.blocked.failed, now,
                empty: groups.blocked.rows.is_some() && on_others.is_empty(), nothing: "Nothing waits for others" }
            ul {
                for (n, row) in on_others.into_iter().enumerate() {
                    BlockedRow { key: "{n}", row: row.clone(), now }
                }
            }
            if !unchecked.is_empty() {
                details {
                    summary { "Older blockers that do not say who must act" }
                    p { "Each chat checks its own in its next session. They may be over." }
                    ul {
                        for (n, row) in unchecked.into_iter().enumerate() {
                            BlockedRow { key: "{n}", row: row.clone(), now }
                        }
                    }
                }
            }
        }
        section { "aria-labelledby": "today-running",
            h3 { id: "today-running", "Running" }
            GroupState { read_ms: groups.running.read_ms, failed: groups.running.failed, now,
                empty: groups.running.rows.is_some() && running.is_empty(), nothing: "Nothing is running" }
            ul {
                for row in running {
                    li { key: "{row.conversation.id}", class: "today-row", "data-thread": "{row.conversation.id}",
                        a { href: chat(&row.conversation.id.to_string()), {chat_title(&row.conversation)} }
                        Since { at: row.since_ms, now }
                        if row.waiting_for_room {
                            p { "Waiting for room" }
                            p { class: "today-next", "Next: starts by itself when another chat is done" }
                        } else {
                            p { {row.task.as_deref().unwrap_or("Working on the last message")} }
                            if let Some(next) = &row.next_step { p { class: "today-next", "Next: {next}" } }
                        }
                    }
                }
            }
        }
        if groups.not_in_list.failed || !not_in_list.is_empty() {
            section { "aria-labelledby": "today-not-in-list",
                h3 { id: "today-not-in-list", "Not in the list" }
                GroupState { read_ms: groups.not_in_list.read_ms, failed: groups.not_in_list.failed, now,
                    empty: false, nothing: "" }
                ul {
                    for row in not_in_list {
                        li { key: "{row.conversation.id}", class: "today-row", "data-thread": "{row.conversation.id}",
                            a { href: chat(&row.conversation.id.to_string()), {chat_title(&row.conversation)} }
                            p {
                                if row.opted_out { "You left it out in the settings of this chat" }
                                else { "It could not be taken in yet. Orkestr tries again by itself" }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// What the owner does on one line of the list.
struct Action {
    busy: Signal<bool>,
    /// The path the server refused because the line changed.
    gone: Signal<String>,
    /// Why it was not done.
    notice: Signal<String>,
    /// Posts one body to one path, never two at a time.
    send: Callback<(String, Value)>,
}

fn use_action(csrf: String, ondone: EventHandler<()>) -> Action {
    let access = use_context::<TaskCenterAccess>();
    let mut busy = use_signal(|| false);
    let mut gone = use_signal(String::new);
    let mut notice = use_signal(String::new);
    let send = use_callback(move |(path, body): (String, Value)| {
        if busy() {
            return;
        }
        busy.set(true);
        notice.set(String::new());
        let (csrf, session) = (csrf.clone(), access.session());
        spawn(async move {
            let result = transport::request::<Value>("POST", &path, body, &csrf, "").await;
            if !access.current(session) {
                return;
            }
            busy.set(false);
            match result {
                Ok(_) => ondone.call(()),
                Err(error) if error.status == 401 => access.onexpired.call(()),
                Err(error) => {
                    notice.set(format!("Not done. {}", error.message));
                    if error.status == 409 && path.ends_with("/start-again") {
                        // The turn went on elsewhere: no second press, read the list again.
                        gone.set(path);
                        ondone.call(());
                    }
                }
            }
        });
    });
    Action {
        busy,
        gone,
        notice,
        send,
    }
}

/// What is stuck in a chat. An automatic turn that broke has its own button.
#[component]
fn StuckRow(row: StuckChat, csrf: String, now: i64, ondone: EventHandler<()>) -> Element {
    let Action {
        busy,
        gone,
        notice,
        send,
    } = use_action(csrf, ondone);
    let id = row.conversation.id.to_string();
    let (what, next) = match &row.broken {
        Some(broken) => broken_text(broken),
        None => stuck_text(row.kind),
    };
    let start = (row.broken.filter(|broken| broken.can_start)).map(|broken| {
        format!(
            "/api/v2/conversations/{id}/runs/{}/start-again",
            broken.run_id
        )
    });
    rsx! {
        li { class: "today-row", "data-thread": "{id}",
            a { href: chat(&id), {chat_title(&row.conversation)} }
            Since { at: row.since_ms, now }
            p { "{what}" More { count: row.more } }
            p { class: "today-next", "Next: {next}" }
            if let Some(start) = start.filter(|start| *start != gone()) {
                div { class: "ledger-actions",
                    button { r#type: "button", disabled: busy(), onclick: move |_| send.call((start.clone(), Value::Null)), "Start again" }
                }
            }
            if !notice().is_empty() { p { class: "ledger-error", role: "alert", "{notice}" } }
        }
    }
}

/// Nobody looked at it for a week: it may be over.
fn unchecked(row: &Blocked, now: i64) -> bool {
    row.checked_ms
        .is_none_or(|at| now - at >= 7 * 24 * 60 * 60 * 1000)
}

/// What blocks a goal, who must act and since when.
#[component]
fn BlockedRow(row: Blocked, now: i64) -> Element {
    let id = row.conversation.id.to_string();
    let next = blocked_text(row.on.as_ref());
    rsx! {
        li { class: "today-row", "data-thread": "{id}",
            a { href: chat(&id), {chat_title(&row.conversation)} }
            if let Some(at) = row.since_ms { Since { at, now } }
            p { "{row.text}" span { class: "ledger-meta", " · {row.title}" } }
            if let Some(at) = row.checked_ms {
                p { class: "ledger-meta",
                    if unchecked(&row, now) { "Not checked since " } else { "Checked " }
                    {message_time::short(at, now)}
                }
            } else if row.on.is_some() {
                p { class: "ledger-meta", "Not checked yet" }
            }
            if row.on.is_some() || row.checked_ms.is_some() {
                p { class: "today-next",
                    "Next: {next}"
                    if let Some(at) = row.until_ms { ", until {message_time::short(at, now)}" }
                }
            }
            a { class: "today-answer", href: chat(&id), "Open the chat" }
        }
    }
}

/// A message that never started: the owner starts or drops it here.
#[component]
fn NotStartedRow(row: NotStarted, csrf: String, now: i64, ondone: EventHandler<()>) -> Element {
    let Action {
        busy, notice, send, ..
    } = use_action(csrf, ondone);
    let id = row.conversation.id.to_string();
    let path = format!("/api/v2/conversations/{id}/inputs/{}", row.message_id);
    let drop = serde_json::json!({"attempt": row.attempt});
    let start = format!("{path}/start");
    rsx! {
        li { class: "today-row", "data-thread": "{id}", "data-message": "{row.message_id}",
            a { href: chat(&id), {chat_title(&row.conversation)} }
            Since { at: row.since_ms, now }
            p { "This message never started: “{row.text}”" More { count: row.more } }
            p { class: "today-next",
                if row.can_start { "Next: start it again, or drop it if you no longer need it" }
                else if row.can_drop { "Next: it does not start by itself any more. Drop it, and send it again if you still need it" }
                else { "Next: open the chat to see what holds it" }
            }
            div { class: "ledger-actions",
                if row.can_start {
                    button { r#type: "button", disabled: busy(), onclick: move |_| send.call((start.clone(), Value::Null)), "Start again" }
                }
                if row.can_drop {
                    button { r#type: "button", disabled: busy(), onclick: move |_| send.call((format!("{path}/drop"), drop.clone())), "Drop" }
                }
            }
            if !notice().is_empty() { p { class: "ledger-error", role: "alert", "{notice}" } }
        }
    }
}

fn chat(id: &str) -> String {
    let tab = Tab::Chat;
    Route::Conversation { id: id.into(), tab }.hash()
}

#[component]
fn Question(item: NeedsYouRequest, more: u32, now: i64) -> Element {
    let id = item.request.conversation_id.to_string();
    let title = ledger::conversation_label(std::slice::from_ref(&item), &id);
    let answer = Route::ConversationRequest {
        id: id.clone(),
        request: item.request.id.to_string(),
    };
    let in_list = answer_in_list(&item);
    rsx! {
        li { class: "today-row", "data-thread": "{id}", "data-request": "{item.request.short_ref}",
            a { href: chat(&id), "{title}" }
            Since { at: item.request.created_ms, now }
            p { "{item.request.question}" More { count: more } }
            if !item.request.after_answer.trim().is_empty() {
                p { class: "today-next", "Next: {item.request.after_answer}" }
            }
            if let Some(action) = &item.request.action { p { class: "ledger-action", strong { "Action " } "{action.summary}" } }
            if let Some(recommended) = item.request.recommended.as_deref() { p { class: "ledger-recommended", strong { "Recommended: " } "{recommended}" } }
            if let Some(context) = item.request.context.as_deref() { p { class: "ledger-context", "{context}" } }
            // Mounted also while the answer needs the chat: a changed question
            // must not lose the draft or count as read again.
            AnswerControls { item: item.clone(), answerable: in_list, in_list: true }
            a { class: "today-answer", href: answer.hash(), if in_list { "Open in the chat" } else { "Answer in the chat" } }
        }
    }
}

#[component]
fn Since(at: i64, now: i64) -> Element {
    rsx! { time { title: message_time::full(at), {ledger::age_label(now - at)} } }
}

#[component]
fn More(count: u32) -> Element {
    rsx! { if count > 0 { span { class: "ledger-meta", " · {count} more" } } }
}

/// A group that could not be read says so and keeps its last good reading.
#[component]
fn GroupState(read_ms: i64, failed: bool, now: i64, empty: bool, nothing: &'static str) -> Element {
    rsx! {
        if failed {
            p { class: "ledger-error", role: "status",
                "This group could not be read."
                if read_ms > 0 { " Last read {message_time::short(read_ms, now)}." }
            }
        } else if empty {
            p { "{nothing}" }
        } else if read_ms == 0 {
            p { role: "status", "Loading…" }
        }
    }
}
