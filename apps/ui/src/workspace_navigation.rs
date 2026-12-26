//! Keep the workspace view and the browser's history in sync.
use dioxus::prelude::*;
use orkestr_v2_contracts::{ledger::QuestionAnchor, HostMetricsRange};
use orkestr_v2_ui::{
    execution::Execution,
    route::{InputBookmark, Route, Tab},
};

pub struct WorkspaceNavigation {
    pub current: Signal<String>,
    pub tab: Signal<Tab>,
    pub ledger_route: Signal<Route>,
    pub host_charts: Signal<bool>,
    pub host_range: Signal<HostMetricsRange>,
    pub execution: Signal<Execution>,
    pub reload: Signal<u64>,
    pub question_focus: Signal<Option<(String, QuestionAnchor)>>,
    pub input_focus: Signal<Option<(String, InputBookmark)>>,
}

pub fn use_workspace_navigation(navigation: WorkspaceNavigation) {
    let ledger = use_context::<crate::ledger_controller::LedgerState>();
    let mut thread_request = ledger.thread_request;
    let mut thread_answer = ledger.thread_answer;
    let WorkspaceNavigation {
        mut current,
        mut tab,
        mut ledger_route,
        mut host_charts,
        mut host_range,
        mut execution,
        mut reload,
        mut question_focus,
        mut input_focus,
    } = navigation;
    // Answer intent is local to one visible thread and authenticated session.
    // A sidebar selection must clear it as reliably as browser history does.
    use_effect(move || {
        let selected = current();
        let chat = tab() == Tab::Chat;
        let scope = ledger.scope.read();
        if thread_answer
            .read()
            .as_ref()
            .is_some_and(|mode| !chat || !mode.belongs_to(&selected, &scope))
        {
            thread_answer.set(None);
        }
    });
    // The URL follows the view: each change the owner makes is a history entry.
    let mut shown = use_signal(|| None::<Route>);
    use_effect(move || {
        let question = question_focus().and_then(|(id, anchor)| {
            if tab() == Tab::Chat && id == current() {
                Some(Route::ConversationQuestion { id, anchor })
            } else {
                question_focus.set(None);
                None
            }
        });
        let input = input_focus().and_then(|(id, anchor)| {
            if tab() == Tab::History && id == current() {
                Some(Route::ConversationInput { id, anchor })
            } else {
                input_focus.set(None);
                None
            }
        });
        let route = match tab() {
            Tab::VirtualDesks => Route::VirtualDesks,
            Tab::OrkestrSettings => Route::OrkestrSettings,
            Tab::Credentials => Route::Credentials,
            Tab::Sites => Route::Sites,
            Tab::Apps => Route::Apps,
            Tab::Ledger => ledger_route(),
            Tab::Host => Route::Host {
                charts: host_charts(),
                range: host_range(),
            },
            _ if current().is_empty() => return,
            Tab::Chat
                if thread_request
                    .read()
                    .as_ref()
                    .is_some_and(|(id, _)| *id == current()) =>
            {
                let (id, request) = thread_request.read().as_ref().unwrap().clone();
                Route::ConversationRequest { id, request }
            }
            _ => question.or(input).unwrap_or_else(|| Route::Conversation {
                id: current(),
                tab: tab(),
            }),
        };
        if shown.peek().as_ref() != Some(&route) {
            if shown.peek().is_some() {
                crate::conversation_location::push(&route);
            }
            shown.set(Some(route));
        }
    });
    // Back and forward restore the view the fragment names.
    use_future(move || async move {
        loop {
            let Some(hash) = crate::conversation_location::next_navigation().await else {
                return;
            };
            let Some(route) = Route::parse(&hash) else {
                continue;
            };
            thread_answer.set(None);
            shown.set(Some(route.clone()));
            thread_request.set(None);
            let mut select_conversation =
                |id: String,
                 wanted_tab: Tab,
                 question: Option<QuestionAnchor>,
                 input: Option<InputBookmark>| {
                    question_focus.set(question.map(|anchor| (id.clone(), anchor)));
                    input_focus.set(input.map(|anchor| (id.clone(), anchor)));
                    if *current.peek() != id {
                        execution.write().select(&id, "");
                        current.set(id);
                        reload += 1;
                    }
                    tab.set(wanted_tab);
                };
            match route {
                Route::Conversation {
                    id,
                    tab: wanted_tab,
                } => select_conversation(id, wanted_tab, None, None),
                Route::ConversationQuestion { id, anchor } => {
                    select_conversation(id, Tab::Chat, Some(anchor), None);
                }
                Route::ConversationInput { id, anchor } => {
                    select_conversation(id, Tab::History, None, Some(anchor));
                }
                Route::ConversationRequest { id, request } => {
                    thread_request.set(Some((id.clone(), request)));
                    select_conversation(id, Tab::Chat, None, None);
                }
                Route::VirtualDesks => {
                    tab.set(Tab::VirtualDesks);
                }
                page @ (Route::OrkestrSettings
                | Route::Credentials
                | Route::Sites
                | Route::Apps) => {
                    tab.set(match page {
                        Route::Credentials => Tab::Credentials,
                        Route::Sites => Tab::Sites,
                        Route::Apps => Tab::Apps,
                        _ => Tab::OrkestrSettings,
                    });
                }
                route @ (Route::Ledger | Route::LedgerAll(_) | Route::LedgerAlerts) => {
                    ledger_route.set(route);
                    tab.set(Tab::Ledger);
                }
                Route::Host { charts, range } => {
                    host_charts.set(charts);
                    host_range.set(range);
                    tab.set(Tab::Host);
                }
            }
        }
    });
}
