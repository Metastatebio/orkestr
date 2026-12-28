//! Navigation cards and the answer controls of the thread and the one list.
use crate::ledger_controller::LedgerState;
use dioxus::prelude::*;
use orkestr_v2_contracts::ledger::{
    ApprovalDecision, LedgerCommand, LedgerTaskId, NeedsYouRequest, QuestionAnchor, RequestCancel,
    RequestDelivery, RequestKind, RequestState,
};
use orkestr_v2_ui::{ledger, route::Route};

/// Keep a focused original message connected to its current request. The
/// existing thread route owns the controls; this never mounts another form.
#[component]
pub fn SourceRequestLinks(conversation: String, anchor: QuestionAnchor) -> Element {
    let ledger = use_context::<LedgerState>();
    if !ledger.requests.read_error.read().is_empty() {
        return rsx! {};
    }
    let snapshot = ledger.requests.snapshot.read();
    let items: Vec<_> = snapshot
        .as_ref()
        .into_iter()
        .flat_map(|list| list.requests_at_source(&conversation, &anchor))
        .collect();
    if items.is_empty() {
        return rsx! {};
    }
    rsx! {
        nav { class: "request-source-links", "aria-label": "Requests for this message",
            for item in items {
                a { key: "{item.request.id}", class: "ledger-open-request",
                    href: Route::ConversationRequest { id: conversation.clone(), request: item.request.id.to_string() }.hash(),
                    title: "{item.request.question}", "Open {item.request.short_ref} request"
                }
            }
        }
    }
}

#[component]
pub fn NeedsYouCard(item: NeedsYouRequest) -> Element {
    let request = &item.request;
    rsx! {
        li { class: "ledger-card request-reminder", "data-request": "{request.short_ref}",
            a { class: "ledger-open-request", href: Route::ConversationRequest {
                    id: request.conversation_id.to_string(), request: request.id.to_string(),
                }.hash(),
                if request.question.trim().is_empty() { "Open question in thread" }
                else { "{request.question}" }
            }
        }
    }
}

/// Decision controls in the original conversation. Discussion uses that
/// conversation's normal composer.
#[component]
pub fn RequestControls(item: NeedsYouRequest, source_unavailable: bool) -> Element {
    let ledger = use_context::<LedgerState>();
    let request = item.request.clone();
    let historical = request.requires_historical_question_anchor();
    let goal_proposal = item.goal_review.is_some();
    let now = (ledger.clock)();
    let expired = request.expires_ms.is_some_and(|expires| expires <= now);
    let incomplete = source_unavailable
        || (historical && item.question_anchor.is_none())
        || request.question.trim().is_empty()
        || (request.kind == RequestKind::Approval
            && request
                .action
                .as_ref()
                .is_none_or(|action| action.summary.trim().is_empty()));
    let heading = match (&item.task_short_ref, &item.task_title) {
        (Some(r), Some(t)) => format!("{r} {t}"),
        (None, Some(t)) => t.clone(),
        (Some(r), None) => r.clone(),
        (None, None) => item
            .conversation_title
            .clone()
            .unwrap_or_else(|| "Thread request".into()),
    };
    let kind = if goal_proposal && !request.blocking {
        "Optional goal change"
    } else if goal_proposal {
        "Goal change"
    } else {
        ledger::kind_label(request.kind)
    };
    let age = ledger::ago(now, request.created_ms);
    let checking = request.state == RequestState::ResponseReceived;
    let action = request.action.clone();
    let id = request.conversation_id.to_string();
    let thread = item
        .question_anchor
        .clone()
        .map(|anchor| Route::ConversationQuestion { id, anchor });
    let checkpoint_task = request.task_id.filter(|_| {
        request.kind == RequestKind::Review
            && request
                .context
                .as_deref()
                .is_none_or(|context| context.trim().is_empty())
    });
    rsx! {
        li { class: "ledger-card ledger-thread-decision", "data-request": "{request.short_ref}",
            p { class: "ledger-card-ref",
                span { class: "ledger-kind", "{kind}" }
                span { class: "ledger-meta", "{request.short_ref}" }
            }
            if !request.question.trim().is_empty() {
                h4 { class: "ledger-question", "{request.question}" }
            }
            if let Some(review) = item.goal_review.as_ref() {
                p { class: "ledger-meta",
                    if !request.blocking { "Work can continue. " }
                    if request.delivery == RequestDelivery::WebOnly { "Answer in the web app." }
                }
                p { class: "ledger-context",
                    strong { "Current objective " }
                    {review.current_objective.as_deref().unwrap_or("No accepted objective yet")}
                }
            } else {
                p { class: "ledger-meta",
                    if request.asked_by_coordinator { "Asked by coordinator · " }
                    "{heading} · {age}"
                }
            }
            if let Some(action) = action.as_ref() {
                p { class: "ledger-action", strong { "Action " } "{action.summary}" }
            }
            if let Some(expires) = request.expires_ms.filter(|_| !expired) {
                p { class: "ledger-meta",
                    "Respond by {orkestr_v2_ui::host_metrics::clock(expires, 0, true)} UTC"
                }
            }
            if let Some(task) = checkpoint_task {
                ReviewCheckpoint { key: "{task}", task }
            } else if let Some(context) = request.context.as_deref() {
                p { class: "ledger-context",
                    if goal_proposal { strong { "Proposed outcome" } " " }
                    "{context}"
                }
            }
            if let Some(recommended) = request.recommended.as_deref() {
                p { class: "ledger-recommended",
                    strong { if goal_proposal { "Proposed next step " } else { "Recommended: " } }
                    "{recommended}"
                }
            }
            if !request.asked_by_coordinator {
                p { class: "ledger-after", "After your answer: {request.after_answer}" }
            }
            if let Some(thread) = thread {
                a { class: "request-source-link", href: thread.hash(), "View original message" }
            }
            if historical {
                p { class: "ledger-meta", "Your answer is recorded against this original question." }
            }
            if checking {
                p { class: "ledger-status", role: "status", "Your answer is recorded and is being checked." }
            } else if !request.state.is_unresolved() {
                p { class: "ledger-status", role: "status", "This request is {request.state.as_str()}." }
            } else if expired {
                p { class: "ledger-status", role: "status", "This request has expired." }
            } else if incomplete {
                p { class: "ledger-error", role: "alert",
                    if historical { "The original question is unavailable." }
                    else { "Decision details unavailable." }
                }
            }
            AnswerControls { item: item.clone(), in_list: false,
                answerable: request.state == RequestState::Open && !expired && !incomplete }
        }
    }
}

/// The answer to one request: options, a decision or, in the list, text. In
/// the chat a text answer uses that chat's composer. Every way sends the same
/// `request.respond` against the revision the owner has read.
#[component]
pub fn AnswerControls(item: NeedsYouRequest, answerable: bool, in_list: bool) -> Element {
    let ledger = use_context::<LedgerState>();
    let request = item.request.clone();
    let goal_proposal = item.goal_review.is_some();
    let busy = ledger.busy.read().contains(&request.id.to_string());
    let mut note = use_signal(String::new);
    // In the list: whether the last answer arrived.
    let mut arrived = use_signal(|| None::<bool>);
    let mut answer_mode = ledger.thread_answer;
    // The revision the owner has read; a poll that brings a newer one asks
    // him to look again before anything is sent (the draft is kept).
    let mut seen = use_hook(|| Signal::new(item.request.revision));
    let changed = request.revision != seen();
    let off = busy || changed || arrived() == Some(true);
    let submit = {
        let request = request.clone();
        let source = item.question_anchor.clone();
        use_callback(move |response| {
            if off
                || !answerable
                || request
                    .expires_ms
                    .is_some_and(|expires| expires <= (ledger.clock)())
            {
                return;
            }
            let command = ledger::respond_command(&request, response, source.clone());
            arrived.set(None);
            ledger.send_answer.call((
                request.conversation_id.to_string(),
                (request.id.to_string(), request.short_ref.clone(), command),
                Box::new(move |accepted| {
                    // The line may be gone by now.
                    if let Ok(mut arrived) = arrived.try_write() {
                        *arrived = Some(accepted);
                    }
                }),
            ));
        })
    };
    let decide = {
        let request = request.clone();
        use_callback(move |decision| {
            if let Some(response) = ledger::approval_response(&request, decision, &note.peek()) {
                submit.call(response);
            }
        })
    };
    let request_for_answer = request.clone();
    let source_for_answer = item.question_anchor.clone();
    let request_for_clear = request.clone();
    rsx! {
        if answerable && matches!(request.kind, RequestKind::Choice | RequestKind::Approval) {
            div { class: "ledger-answer", role: "group",
                "aria-label": if request.kind == RequestKind::Choice { "Options for {request.short_ref}" } else { "Approval for {request.short_ref}" },
                if !in_list {
                    label { class: "ledger-label", "Note (optional)"
                        input { r#type: "text", value: "{note}", maxlength: "120", oninput: move |e| note.set(e.value()) }
                    }
                }
                div { class: "ledger-actions",
                    if request.kind == RequestKind::Choice {
                        for option in request.options.iter() {
                            button { key: "{option.key}", r#type: "button", disabled: off,
                                onclick: {
                                    let key = option.key.clone();
                                    move |_| submit.call(ledger::choice_response(&key, &note.peek()))
                                },
                                if goal_proposal && option.key == "approve" {
                                    "Approve goal change"
                                } else if goal_proposal && option.key == "decline" {
                                    "Keep current goal"
                                } else {
                                    "{option.label}"
                                }
                            }
                        }
                    } else if request.action.is_some() {
                        button { r#type: "button", disabled: off, onclick: move |_| decide.call(ApprovalDecision::Approve), "Approve" }
                        button { r#type: "button", disabled: off, onclick: move |_| decide.call(ApprovalDecision::Decline), "Decline" }
                    }
                }
            }
        } else if answerable && in_list {
            form { class: "ledger-answer",
                onsubmit: move |event| {
                    event.prevent_default();
                    if let Some(response) = ledger::text_response(&note.peek()) { submit.call(response); }
                },
                textarea { rows: "2", "aria-label": "Your answer to {request.short_ref}", placeholder: "Your answer",
                    value: "{note}", oninput: move |e| note.set(e.value()) }
                div { class: "ledger-actions",
                    button { r#type: "submit", disabled: off || ledger::text_response(&note.read()).is_none(), "Send" }
                }
            }
        } else if answerable {
            button { r#type: "button", class: "request-answer-start", disabled: off,
                onclick: move |_| {
                    answer_mode.set(Some(orkestr_v2_ui::thread_answer::ThreadAnswer::new(request_for_answer.clone(), ledger.scope.peek().generation(), source_for_answer.clone())));
                    let _ = document::eval("document.getElementById('composer')?.focus();return null;");
                },
                "Answer this request"
            }
        }
        if !in_list && request.kind == RequestKind::Information && !request.blocking && !goal_proposal
            && request.state == RequestState::Open
            && request.expires_ms.is_none_or(|expires| expires > (ledger.clock)())
        {
            button { class: "ledger-clear-request", r#type: "button", disabled: off,
                onclick: move |_| {
                    let request = &request_for_clear;
                    let key = request.id.to_string();
                    if ledger.busy.peek().contains(&key) || request.revision != *seen.peek() {
                        return;
                    }
                    let command = LedgerCommand::RequestCancel(RequestCancel {
                        request_id: request.id,
                        reason: Some("Owner already answered in chat.".into()),
                        expected_request_revision: Some(request.revision),
                    });
                    ledger.send.call((Some(request.conversation_id.to_string()),
                        (key, request.short_ref.clone(), command)));
                },
                "Already answered in chat"
            }
        }
        if in_list && busy {
            p { class: "ledger-status", role: "status", "Sending…" }
        } else if in_list && arrived() == Some(true) {
            p { class: "ledger-status", role: "status", "Sent" }
        } else if in_list && arrived() == Some(false) && !changed {
            p { class: "ledger-error", role: "alert", "Not sent. Your answer is kept; sending it again is safe." }
        }
        if changed {
            div { class: "ledger-error", role: "alert",
                p { "This request changed while you were looking at it. Read it again before you answer; your draft is kept." }
                button { r#type: "button", onclick: move |_| {
                    seen.set(request.revision);
                    if let Some(mode) = answer_mode.write().as_mut().filter(|mode| mode.request.id == request.id) {
                        mode.seen_revision = request.revision;
                        // Continue the existing draft only after the owner
                        // explicitly acknowledges this request revision.
                        let _ = document::eval("document.getElementById('composer')?.focus();return null;");
                    }
                }, "I have read the changed request" }
            }
        }
    }
}

// Core can mark a review ready based on the task checkpoint when the request
// itself carries no result text. Read that checkpoint through task detail.
#[component]
fn ReviewCheckpoint(task: LedgerTaskId) -> Element {
    let ledger = use_context::<LedgerState>();
    let sequence = use_memo(move || {
        ledger
            .requests
            .snapshot
            .read()
            .as_ref()
            .map(ledger::NeedsYou::sequence)
    });
    let checkpoint = use_resource(move || {
        let _ = sequence();
        let generation = ledger.scope.peek().generation();
        async move {
            let path = format!("/api/v2/ledger/tasks/{task}");
            let result = crate::task_center_client::get::<CheckpointDetail>(&path).await;
            if !ledger.scope.peek().is_current(generation) {
                return None;
            }
            result.ok().and_then(|detail| detail.task.checkpoint)
        }
    });
    rsx! {
        match checkpoint.read().as_ref() {
            Some(Some(result)) => rsx! { p { class: "ledger-context", strong { "Result " } "{result}" } },
            Some(None) => rsx! { p { class: "ledger-meta", "Result unknown." } },
            None => rsx! { p { class: "ledger-status", role: "status", "Loading review result…" } },
        }
    }
}

#[derive(serde::Deserialize)]
struct CheckpointDetail {
    task: Checkpoint,
}

#[derive(serde::Deserialize)]
struct Checkpoint {
    checkpoint: Option<String>,
}
