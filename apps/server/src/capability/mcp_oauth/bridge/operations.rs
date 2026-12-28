pub(super) mod files;
mod links;
mod native_status;
mod quota;
pub(super) mod send_file;
pub(super) mod voice;
mod voice_push;
mod whatsapp;
pub(crate) use files::{Download, DOWNLOAD, DOWNLOADS};
pub(crate) use links::Links;
pub(crate) use send_file::{page_origin, Link as Upload, UPLOAD, UPLOADS, UPLOAD_LIMIT};
pub(crate) use voice::{
    resource as voice_resource, Calls as VoiceCalls, Model as VoiceModel, ANSWER as VOICE_ANSWER,
    LATEST as VOICE_LATEST, LIMIT as VOICE_LIMIT, PREFIX as VOICE, PUSH as VOICE_PUSH,
    TODAY as VOICE_TODAY, TURN as VOICE_TURN,
};
pub(crate) use voice_push::Push as VoicePush;
pub(crate) use whatsapp::GermanConfig;

use super::super::now_ms;
use super::tools::{self, Operation, Output};
use crate::AppState;
use orkestr_v2_application::StoreError;
use orkestr_v2_store_sqlite::mcp_oauth::{
    self, Access, CommentError, CommentRequest, NamedThread, Permission, Principal, SendError,
    SendRequest,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::time::Instant;

#[derive(Clone)]
pub(super) struct Call {
    pub(super) state: AppState,
    pub(super) token: String,
    pub(super) resource: String,
    pub(super) principal: Principal,
    pub(super) deadline: Instant,
}

impl Call {
    pub(super) async fn current(&self) -> Option<Principal> {
        self.state
            .store
            .mcp_principal(&self.token, &self.resource, now_ms())
            .await
            .ok()
            .flatten()
            .filter(|p| p.grant.grant_id == self.principal.grant.grant_id)
    }

    async fn target(
        &self,
        principal: &Principal,
        access: Access,
        thread: &str,
    ) -> Result<mcp_oauth::BridgeConversation, &'static str> {
        if !mcp_oauth::valid_bridge_id(thread) {
            return Err("bridge_thread_not_found");
        }
        self.state
            .store
            .mcp_bridge_conversations(&principal.grant, access)
            .await
            .map_err(|_| "bridge_error")?
            .into_iter()
            .find(|row| row.thread_id == thread)
            .ok_or("bridge_thread_not_found")
    }
}

fn string<'a>(input: &'a Value, key: &str) -> &'a str {
    input[key].as_str().unwrap_or_default()
}

fn integer(input: &Value, key: &str, fallback: u32) -> u32 {
    input[key]
        .as_f64()
        .map(|number| number as u32)
        .unwrap_or(fallback)
}

fn outcome<T: Serialize>(value: Result<T, &'static str>) -> Output {
    match value {
        Ok(value) => tools::success(value),
        Err(error) => tools::error_code(error),
    }
}

fn request_id(input: &Value) -> String {
    input["request_id"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string())
}

pub(super) async fn run(
    cx: &Call,
    principal: &Principal,
    operation: Operation,
    input: &Value,
) -> Output {
    // A caller may name a conversation by either id; below only its thread id counts.
    let given = string(input, "thread_id");
    let Ok(thread) = cx
        .state
        .store
        .mcp_thread_id(&principal.grant.owner_id, given)
        .await
    else {
        return outcome::<Value>(Err("bridge_error"));
    };
    // Or by the chat's exact name, while only one chat has it.
    let thread = match cx
        .state
        .store
        .mcp_named_thread(&principal.grant.owner_id, &thread)
        .await
    {
        Ok(NamedThread::One(id)) => id,
        Ok(NamedThread::Unknown) => thread,
        Ok(NamedThread::Several) => {
            return tools::error_json(json!({
                "error":"bridge_thread_not_unique",
                "detail":"More than one chat has this name. Look it up with list_threads, then pass its thread_id.",
            }))
        }
        Err(_) => return outcome::<Value>(Err("bridge_error")),
    };
    let mut named = input.clone();
    if thread != given {
        named["thread_id"] = thread.into();
    }
    let input = &named;
    let thread = string(input, "thread_id");
    match operation {
        Operation::ListThreads => outcome(list(cx, principal).await),
        Operation::ReadThread => {
            let history = cx
                .state
                .store
                .mcp_thread_history(
                    principal,
                    thread,
                    string(input, "after"),
                    integer(input, "limit", 30),
                )
                .await;
            outcome(match history {
                Ok(history) => match current_target(cx, Access::Observe, thread).await {
                    Ok(_) => Ok(history),
                    Err(error) => Err(error),
                },
                Err(error) => Err(error),
            })
        }
        Operation::ReadChanges => outcome(changes(cx, principal, input).await),
        Operation::Comment => {
            let receipt = cx
                .state
                .store
                .mcp_bridge_comment(
                    &cx.token,
                    &cx.resource,
                    CommentRequest {
                        thread_id: thread,
                        request_id: &request_id(input),
                        text: string(input, "text"),
                        caused_by_message_id: input["caused_by_message_id"].as_str(),
                    },
                    now_ms(),
                )
                .await
                .map_err(|error| match error {
                    CommentError::Unauthorized => "bridge_grant_revoked",
                    CommentError::InsufficientScope => "insufficient_scope",
                    CommentError::ThreadNotFound => "bridge_thread_not_found",
                    CommentError::Invalid => "bridge_reply_invalid",
                    CommentError::CauseInvalid => "bridge_cause_invalid",
                    CommentError::Conflict => "bridge_idempotency_conflict",
                    CommentError::Store(_) => "bridge_error",
                });
            outcome(receipt)
        }
        Operation::Send => {
            send(
                cx,
                SendRequest {
                    thread_id: thread,
                    request_id: &request_id(input),
                    text: string(input, "text"),
                    deliver_to_whatsapp: input["deliver_to_whatsapp"].as_bool().unwrap_or(true),
                },
            )
            .await
        }
        Operation::Status => outcome(status(cx, principal, thread).await),
        Operation::Wait => outcome(
            wait(
                cx,
                thread,
                string(input, "message_id"),
                integer(input, "timeout_seconds", 30),
            )
            .await,
        ),
        Operation::Quota => outcome(quota::read(cx, principal, string(input, "provider")).await),
        Operation::WhatsApp => outcome(whatsapp::read(cx, principal, input).await),
        Operation::SendFile => send_file::run(cx, principal, input).await,
        Operation::ListFiles | Operation::GetFile => {
            files::run(cx, principal, operation, input).await
        }
    }
}

async fn current_target(
    cx: &Call,
    access: Access,
    thread: &str,
) -> Result<Principal, &'static str> {
    let current = cx.current().await.ok_or("bridge_grant_revoked")?;
    cx.target(&current, access, thread).await?;
    Ok(current)
}

async fn list(cx: &Call, principal: &Principal) -> Result<Value, &'static str> {
    let page = cx
        .state
        .store
        .mcp_bridge_journal(&principal.grant.owner_id, "", 1)
        .await
        .map_err(|_| "bridge_error")?;
    let current = cx.current().await.ok_or("bridge_grant_revoked")?;
    let threads = cx.state.store.mcp_thread_summaries(&current).await?;
    Ok(json!({"threads":threads,"changesCursor":page.current_cursor}))
}

async fn changes(cx: &Call, principal: &Principal, input: &Value) -> Result<Value, &'static str> {
    let mut page = cx
        .state
        .store
        .mcp_bridge_journal(
            &principal.grant.owner_id,
            string(input, "cursor"),
            integer(input, "limit", 100),
        )
        .await
        .map_err(|error| match error {
            StoreError::Conflict => "bridge_cursor_reset_required",
            StoreError::Invalid => "bridge_limit_invalid",
            _ => "bridge_error",
        })?;
    let current = cx.current().await.ok_or("bridge_grant_revoked")?;
    let threads = cx
        .state
        .store
        .mcp_bridge_conversations(&current.grant, Access::Observe)
        .await
        .map_err(|_| "bridge_error")?;
    let thread_ids: Vec<&str> = threads
        .iter()
        .map(|thread| thread.thread_id.as_str())
        .collect();
    page.events.retain(|event| {
        thread_ids.contains(&event.thread_id.as_str())
            && event.origin_agent_id.as_deref() != Some(&current.grant.agent_id)
    });
    let last = page.events.last().map(|event| event.cursor.as_str());
    Ok(
        json!({"events":page.events,"cursor":page.cursor,"currentCursor":page.current_cursor,
        "hasMore":page.has_more,"lastDeliveredCursor":last,"threadIds":thread_ids}),
    )
}

async fn send(cx: &Call, request: SendRequest<'_>) -> Output {
    send_outcome(
        cx.state
            .store
            .mcp_send(&cx.token, &cx.resource, request, now_ms())
            .await,
    )
}

fn send_outcome(result: Result<mcp_oauth::Sent, SendError>) -> Output {
    match result {
        Ok(receipt) => tools::success(receipt),
        Err(SendError::Code(code)) => tools::error_code(code),
        Err(SendError::RateLimited {
            retry_after_seconds,
            limit_per_hour,
        }) => tools::error_json(json!({
            "error":"bridge_message_rate_limited","retry_after_seconds":retry_after_seconds,"limit_per_hour":limit_per_hour
        })),
    }
}

async fn status(cx: &Call, principal: &Principal, thread: &str) -> Result<Value, &'static str> {
    let (target, queued, run, runtime, model) =
        cx.state.store.mcp_native_state(principal, thread).await?;
    let state = match run.as_deref() {
        Some("starting" | "running") => "working",
        _ if queued > 0 => "queued",
        Some("failed" | "blocked") => "last_turn_failed",
        _ => "idle",
    };
    let history = cx
        .state
        .store
        .mcp_thread_history(principal, thread, "", 100)
        .await?;
    let last=history.messages.into_iter().rev().find(|msg| msg.role=="assistant" && msg.actor["kind"]=="assistant").map(|msg| {
        let utf16:Vec<_>=msg.text.encode_utf16().take(600).collect();
        json!({"messageId":msg.id,"createdAt":msg.created_at,"text":String::from_utf16_lossy(&utf16),
            "truncated":msg.text.encode_utf16().count()>600})
    });
    let native = native(
        cx,
        principal,
        thread,
        &target.conversation_id,
        queued,
        runtime.clone(),
        model.clone(),
    )
    .await;
    current_target(cx, Access::Observe, thread).await?;
    let mut answer = json!({"threadId":thread,"name":target.name,"state":state,"queuedMessages":queued,
        "dispatchPaused":false,"runtime":runtime,"model":model,"lastError":null,"lastAnswer":last});
    // As V1 does for a thread whose work runs in Core: native fields win.
    if let Value::Object(fields) = &mut answer {
        fields.extend(native);
    }
    Ok(answer)
}

/// Native execution fields of get_thread_status, read from Core's own
/// execution snapshot and active Fast run; unreadable means unknown, never idle.
async fn native(
    cx: &Call,
    principal: &Principal,
    thread: &str,
    conversation: &str,
    queued: i64,
    run_provider: Option<String>,
    run_model: Option<String>,
) -> serde_json::Map<String, Value> {
    use orkestr_v2_contracts::{ConversationId, OwnerId};
    let unavailable = |reason: &str| {
        let mut out = serde_json::Map::new();
        for (key, value) in [
            ("state", json!("unknown")),
            ("source", json!("core")),
            ("runtime", json!("rust-v2")),
            ("provider", Value::Null),
            ("model", Value::Null),
            ("observedAtMs", Value::Null),
            ("queuedMessages", Value::Null),
            ("pendingForwardMessages", json!(0)),
            ("taskOutcome", json!("unknown")),
            ("lastError", json!(reason)),
            ("execution", json!({"available":false,"reason":reason})),
        ] {
            out.insert(key.into(), value);
        }
        out
    };
    let (Ok(owner), Ok(conversation)) = (
        uuid::Uuid::parse_str(&principal.grant.owner_id),
        uuid::Uuid::parse_str(conversation),
    ) else {
        return unavailable("native_status_unavailable");
    };
    let deep = match cx
        .state
        .store
        .execution_status(&OwnerId(owner), &ConversationId(conversation))
        .await
    {
        Ok(status) => status,
        Err(_) => return unavailable("native_status_unavailable"),
    };
    let fast = match cx.state.store.mcp_fast_role(principal, thread).await {
        Ok(fast) => fast.map(|(run_id, phase, provider, model)| {
            native_status::Role {
                phase,
                run_id: Some(run_id),
                observed_at_ms: now_ms(),
                provider: Some(provider),
                model,
                ..native_status::Role::default()
            }
            .checked()
        }),
        Err(_) => return unavailable("native_status_unavailable"),
    };
    let observed = deep.as_ref().map_or_else(now_ms, |s| s.observed_at_ms);
    let queue_age = deep.as_ref().and_then(|s| s.queue_age_ms);
    let deep = deep
        .as_ref()
        .map(|s| native_status::Role::deep(s, run_provider, run_model));
    native_status::fields(deep.as_ref(), fast.as_ref(), queue_age, queued, observed)
}

async fn wait(cx: &Call, thread: &str, message: &str, seconds: u32) -> Result<Value, &'static str> {
    let deadline =
        (Instant::now() + Duration::from_secs(u64::from(seconds.clamp(1, 45)))).min(cx.deadline);
    wait_until(deadline, || async {
        let current = cx.current().await.ok_or("bridge_grant_revoked")?;
        let answer = cx
            .state
            .store
            .mcp_sent_state(&current, thread, message)
            .await?;
        current_target(cx, Access::Observe, thread).await?;
        Ok(answer)
    })
    .await
}

async fn wait_until<F: std::future::Future<Output = Result<Value, &'static str>>>(
    deadline: Instant,
    mut poll: impl FnMut() -> F,
) -> Result<Value, &'static str> {
    loop {
        if Instant::now() >= deadline {
            return Err("bridge_error");
        }
        let answer = tokio::time::timeout_at(deadline, poll())
            .await
            .map_err(|_| "bridge_error")??;
        if answer["status"] != "still_working" {
            return Ok(answer);
        }
        tokio::time::sleep_until(deadline.min(Instant::now() + Duration::from_secs(1))).await;
        if Instant::now() >= deadline {
            return Ok(answer);
        }
    }
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn slow_final_poll_or_authorization_cannot_exceed_wait_deadline() {
    let start = Instant::now();
    let mut polls = 0;
    let result = wait_until(start + Duration::from_secs(45), || {
        polls += 1;
        let last = polls == 45;
        async move {
            if last {
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
            Ok(json!({"status":"still_working"}))
        }
    })
    .await;
    assert_eq!(polls, 45);
    assert_eq!(result, Err("bridge_error"));
    assert_eq!(start.elapsed(), Duration::from_secs(45));
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn time_spent_before_polling_counts_toward_the_request_deadline() {
    let start = Instant::now();
    let deadline = super::ReceivedAt(start).deadline();
    tokio::time::sleep(Duration::from_secs(44)).await;
    let result = wait_until(deadline, || async {
        tokio::time::sleep(Duration::from_secs(2)).await;
        Ok(json!({"status":"answered"}))
    })
    .await;
    assert_eq!(result, Err("bridge_error"));
    assert!(start.elapsed() <= Duration::from_secs(45));
}

fn all_observation(principal: &Principal) -> bool {
    principal.grant.observe == Permission::All
}
