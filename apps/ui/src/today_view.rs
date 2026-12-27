//! The one list: needs you, stuck, running. One line per chat.
use crate::{
    ledger_card::AnswerControls, task_center_client, task_center_controller::TaskCenterAccess,
    task_center_rows::chat_title, transport,
};
use dioxus::prelude::*;
use orkestr_v2_contracts::{
    ledger::NeedsYouRequest,
    task_center::{NeedsOwner, RunningChat, StuckChat, Today, TODAY_PATH},
};
use orkestr_v2_ui::{
    ledger, message_time,
    route::{Route, Tab},
    task_center::stuck_text,
    thread_answer::answer_in_list,
};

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
    stuck: Group<Vec<StuckChat>>,
    running: Group<Vec<RunningChat>>,
}

#[component]
pub fn TodayList() -> Element {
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
                groups.stuck.update(read.read_ms, read.stuck);
                groups.running.update(read.read_ms, read.running);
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
    let stuck = groups.stuck.rows.as_deref().unwrap_or_default();
    let running = groups.running.rows.as_deref().unwrap_or_default();
    rsx! {
        section { "aria-labelledby": "today-needs-you",
            h3 { id: "today-needs-you", "Needs you" }
            GroupState { read_ms: groups.needs_you.read_ms, failed: groups.needs_you.failed, now,
                empty: needs_you.is_some() && requests.is_empty() && alerts.is_empty(),
                nothing: "Nothing needs you" }
            if remaining > 0 { p { "{remaining} more chats have a question for you. They appear when these are answered." } }
            ul {
                for row in requests {
                    Question { key: "{row.item.request.id}", item: row.item.clone(), more: row.more, now }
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
            GroupState { read_ms: groups.stuck.read_ms, failed: groups.stuck.failed, now,
                empty: groups.stuck.rows.is_some() && stuck.is_empty(), nothing: "Nothing is stuck" }
            ul {
                for row in stuck {
                    li { key: "{row.conversation.id}", class: "today-row", "data-thread": "{row.conversation.id}",
                        a { href: chat(&row.conversation.id.to_string()), {chat_title(&row.conversation)} }
                        Since { at: row.since_ms, now }
                        p { {stuck_text(row.kind).0} More { count: row.more } }
                        p { class: "today-next", {format!("Next: {}", stuck_text(row.kind).1)} }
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
