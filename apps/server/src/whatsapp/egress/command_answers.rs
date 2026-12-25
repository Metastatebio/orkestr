//! Answer the chat commands Core captured at WhatsApp ingress.
//!
//! Ingress commits a captured command as an admitted message whose inbox row
//! is retired, so no queue intent or model turn exists for it. One pass reads
//! the binding's captured commands in sequence and finds each reply in the
//! egress store under `uuid5(<command namespace>, <Core message id>)`. For a
//! reply not yet queued it registers the reply input first (the adapter's
//! `started` claim), runs the handler of [`super::commands`] with Core's
//! in-process reads and changes, and queues the answer as a notice final on
//! the relay route path: reply prefix, compact notice footer, no quote.
//!
//! A command found started after a restart is answered as the adapter does:
//! the switch family except `/status` replies that it may or may not have
//! applied; every other command runs again (goal and task changes keep their
//! idempotency key). Core's `goals/sources` step is in-process: the source
//! message of a goal or task change is the command message itself.

use super::adapter_exports::{self, Audience};
use super::commands::{
    self, Author, Command, GoalsPlan, Kind as CommandKind, LedgerTransport, PendingStore, Resource,
    SwitchPlan, TransportError, CAPS_ROUTE, STATUS_ROUTE,
};
use super::host_tools::{self, Gateway, GatewaySwitchTool};
use super::kinds::{self, Kind};
use super::producer::{self, Output};
use super::relay::{self, ChunkInput, Delivery, Entry};
use super::sources::{RelaySettings, SourceError};
use crate::whatsapp::rendering::DebugFooter;
use orkestr_v2_application::runtime::RuntimeStoreError;
use orkestr_v2_contracts::ledger::{
    whatsapp_goals::{WhatsappGoalCommandEnvelope, WhatsappGoalCommandRequest},
    WhatsappTaskCommand,
};
use orkestr_v2_contracts::{ConversationId, OwnerId};
use orkestr_v2_store_sqlite::{
    whatsapp_egress::SendScope,
    whatsapp_ingress::{AuthorRole, CommandReply, IngressCommand},
    AutomaticReplyProducer, ResourceError, Store,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use uuid::Uuid;

/// Commands read per page.
pub const PAGE: u32 = 32;

/// State one binding's answerer keeps between passes. Both fields are
/// rebuildable: after a restart the cursor starts at 0 and the egress store
/// shows which commands are answered; a waiting `/switch yes` confirmation
/// lasts two minutes and is lost with the process, as a new `/switch` asks again.
#[derive(Debug, Default)]
pub struct AnswerState {
    /// Every command up to this binding sequence is answered.
    pub answered_through: u64,
    /// The waiting provider-switch confirmation.
    pub pending: Option<Value>,
    active: Option<(Uuid, f64)>,
}

impl PendingStore for Option<Value> {
    fn pop(&mut self) -> Option<Value> {
        self.take()
    }

    fn save(&mut self, value: Value) {
        *self = Some(value);
    }
}

/// One Core-owned binding whose captured commands this pass answers.
pub struct CommandAnswers<'a> {
    /// In-process reads and changes.
    pub store: &'a Store,
    /// The automatic reply producer's store handle.
    pub producer_store: &'a Store,
    pub credential: &'a str,
    pub producer: &'a AutomaticReplyProducer,
    pub scope: SendScope,
    pub owner: OwnerId,
    pub conversation: ConversationId,
    /// The export scrub of switch-family and `/lanes` replies.
    pub audience: Audience,
    pub relay: RelaySettings,
    pub footer: DebugFooter,
}

/// The output kind of one captured command.
pub fn output_kind(command: &Command) -> &'static Kind {
    let first = command
        .text
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_lowercase();
    let id = match command.kind {
        CommandKind::Switch if commands::is_status(&command.text) => "cmd_status",
        CommandKind::Switch if first == "/help" => "cmd_help",
        CommandKind::Switch if first == "/model" => "cmd_model",
        CommandKind::Switch => "cmd_switch",
        CommandKind::GoalsTasks if first == "/goal" => "cmd_goal",
        CommandKind::GoalsTasks => "cmd_tasks",
        CommandKind::Caps => "cmd_caps",
        CommandKind::Lanes => "cmd_lanes",
    };
    kinds::kind(id).expect("registered command kind")
}

/// The relay route path for one command reply: the export scrub when the
/// kind scrubs, the reply prefix, numbered parts over 4,000 units and the
/// compact notice footer on the last part.
pub fn command_output(
    command: &Command,
    message_id: Uuid,
    text: &str,
    audience: Audience,
    relay_settings: &RelaySettings,
    footer: &DebugFooter,
) -> Result<Output, SourceError> {
    let text = if command.kind.scrub_text() {
        adapter_exports::scrub(text, audience)
    } else {
        text.to_owned()
    };
    let notice = (relay_settings.append_debug_footer && !relay_settings.footer_suppressed)
        .then(|| footer.block(None));
    let entries = relay::chunks(&ChunkInput {
        text: relay::trim_js(&text),
        delivery: Delivery::Final,
        reply_prefix: &relay_settings.reply_prefix,
        limit: relay_settings.limit,
        strip_footer: true,
        footer: notice.as_deref(),
        message_id: None,
    })
    .map_err(|_| SourceError::Unsupported("group_footer_too_large"))?;
    let mut parts = Vec::with_capacity(entries.len());
    for entry in entries {
        match entry {
            Entry::Text(text) => parts.push(text),
            Entry::Document { .. } => return Err(SourceError::Unsupported("reply_long_document")),
        }
    }
    if parts.is_empty() {
        return Err(SourceError::Unsupported("empty_command_reply"));
    }
    Ok(Output {
        kind: output_kind(command),
        export_id: commands::reply_export_id(command.kind, &message_id.to_string()),
        parts,
        quote: None,
        document: None,
    })
}

/// The handler's view of a command's author.
pub fn author(role: AuthorRole) -> Author {
    match role {
        AuthorRole::Owner => Author::Owner,
        AuthorRole::Member => Author::Member,
    }
}

/// A Core ledger failure as the adapter route answers it.
fn route_failure(error: ResourceError) -> (u16, Value) {
    let (status, code) = match error {
        ResourceError::Unauthorized => (403, "adapter_required"),
        ResourceError::Invalid => (400, "ledger_invalid"),
        ResourceError::NotFound => (404, "ledger_not_found"),
        ResourceError::Conflict(code) => (409, code),
        ResourceError::Unavailable => (503, "ledger_unavailable"),
    };
    (status, json!({ "code": code }))
}

/// Core's answers to the goals and tasks requests of one command, computed
/// before the handler runs and replayed for each request it makes.
struct Prepared(HashMap<(&'static str, String), (u16, Value)>);

impl LedgerTransport for Prepared {
    fn request(
        &mut self,
        method: &str,
        route: &str,
        _body: Option<&Value>,
        allowed: &[u16],
    ) -> Result<(u16, Value), TransportError> {
        let method = if method == "GET" { "GET" } else { "POST" };
        let Some((status, value)) = self.0.get(&(method, route.to_owned())) else {
            return Err(TransportError::Client {
                status: Some(404),
                outcome: None,
            });
        };
        if !allowed.contains(status) {
            return Err(TransportError::Client {
                status: Some(*status),
                outcome: None,
            });
        }
        Ok((*status, value.clone()))
    }
}

fn to_json(value: impl serde::Serialize) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

impl CommandAnswers<'_> {
    /// Answer every captured command not yet queued, in sequence. Returns how
    /// many replies this pass queued; a binding Core does not send for
    /// queues nothing and leaves its commands for a later pass.
    pub async fn drive(
        &self,
        state: &mut AnswerState,
        mut gateway: Gateway<'_>,
        now: f64,
        utc_offset: &(dyn Fn(i64) -> i64 + Sync),
    ) -> Result<usize, SourceError> {
        let mut queued = 0;
        loop {
            let page = self
                .store
                .whatsapp_ingress_commands(
                    &self.owner,
                    &self.scope.binding_id,
                    state.answered_through,
                    PAGE,
                )
                .await
                .map_err(|_| SourceError::Source)?;
            let full = page.len() == PAGE as usize;
            for ingress in page {
                if ingress.conversation != self.conversation {
                    return Err(SourceError::Source);
                }
                let command = Command::from(ingress.command.clone());
                let identity =
                    commands::reply_export_id(command.kind, &ingress.message_id.0.to_string())
                        .to_string();
                let reply = self
                    .store
                    .whatsapp_command_reply(
                        &self.owner,
                        &self.conversation,
                        command.kind.namespace(),
                        &identity,
                    )
                    .await
                    .map_err(|_| SourceError::Source)?;
                if reply != CommandReply::Queued {
                    match self
                        .producer_store
                        .whatsapp_core_route(self.credential, self.producer, &self.scope)
                        .await
                    {
                        Ok(()) => {}
                        Err(RuntimeStoreError::Fenced) => return Ok(queued),
                        Err(error) => return Err(error.into()),
                    }
                    let active = state
                        .active
                        .filter(|(message, _)| *message == ingress.message_id.0);
                    let recovering = reply == CommandReply::Started && active.is_none();
                    if reply == CommandReply::Pending && !self.start(&command, &identity).await? {
                        return Ok(queued);
                    }
                    let started = active.map_or(now, |(_, started)| started);
                    let text = if let Some(gateway) = gateway.as_deref_mut() {
                        self.answer(
                            &ingress,
                            &command,
                            recovering,
                            &mut state.pending,
                            Some(gateway),
                            started,
                            utc_offset,
                        )
                        .await
                    } else {
                        state.active = (!recovering).then_some((ingress.message_id.0, started));
                        let Some(text) = self
                            .answer_durably(
                                &ingress,
                                &command,
                                recovering,
                                &mut state.pending,
                                started,
                                utc_offset,
                            )
                            .await?
                        else {
                            return Ok(queued);
                        };
                        text
                    };
                    let output = command_output(
                        &command,
                        ingress.message_id.0,
                        &text,
                        self.audience,
                        &self.relay,
                        &self.footer,
                    )?;
                    match producer::enqueue(
                        self.producer_store,
                        self.credential,
                        self.producer,
                        &self.scope,
                        &output,
                    )
                    .await
                    {
                        Ok(_) => queued += 1,
                        Err(RuntimeStoreError::Fenced) => return Ok(queued),
                        Err(error) => return Err(error.into()),
                    }
                }
                state.active = None;
                state.answered_through = ingress.sequence;
            }
            if !full {
                return Ok(queued);
            }
        }
    }

    async fn answer_durably(
        &self,
        ingress: &IngressCommand,
        command: &Command,
        recovering: bool,
        pending: &mut Option<Value>,
        now: f64,
        utc_offset: &(dyn Fn(i64) -> i64 + Sync),
    ) -> Result<Option<String>, SourceError> {
        use orkestr_v2_store_sqlite::capability_registry::core_calls::CallSource;

        let mut gateway = host_tools::DeferredGateway::default();
        loop {
            let mut candidate = pending.clone();
            let text = self
                .answer(
                    ingress,
                    command,
                    recovering,
                    &mut candidate,
                    Some(&mut gateway),
                    now,
                    utc_offset,
                )
                .await;
            let Some(call) = gateway.missing.take() else {
                *pending = candidate;
                return Ok(Some(text));
            };
            let result = host_tools::request(
                self.store,
                &self.owner,
                &self.conversation,
                &self.scope.binding_id,
                &ingress.message_id,
                CallSource::Command,
                &call,
            )
            .await
            .map_err(|_| SourceError::Source)?;
            let Some(result) = result else {
                return Ok(None);
            };
            gateway.results.push((call, result));
        }
    }

    /// Register the reply input: the durable `started` mark.
    async fn start(&self, command: &Command, identity: &str) -> Result<bool, SourceError> {
        match self
            .producer_store
            .register_whatsapp_command_start(
                self.credential,
                self.producer,
                &self.scope,
                command.kind.namespace(),
                identity,
            )
            .await
        {
            Ok(_) => Ok(true),
            Err(RuntimeStoreError::Fenced) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// The handler's reply text (footer included) for one command.
    #[allow(clippy::too_many_arguments)]
    async fn answer(
        &self,
        ingress: &IngressCommand,
        command: &Command,
        recovering: bool,
        pending: &mut Option<Value>,
        gateway: Gateway<'_>,
        now: f64,
        utc_offset: &(dyn Fn(i64) -> i64 + Sync),
    ) -> String {
        let author = author(ingress.author_role);
        let message = ingress.message_id.0;
        let owner = author == Author::Owner;
        match command.kind {
            CommandKind::Switch => match commands::switch_plan(&command.text, author, recovering) {
                SwitchPlan::ThreadStatus => {
                    let response = if owner {
                        self.read(STATUS_ROUTE, message).await
                    } else {
                        None
                    };
                    commands::status_reply(author, response.as_ref())
                }
                SwitchPlan::Reply(text) => text,
                SwitchPlan::Tool(op) => {
                    let mut tool = GatewaySwitchTool {
                        gateway,
                        conversation: &self.conversation,
                    };
                    commands::switch_reply(
                        &op,
                        &self.conversation.to_string(),
                        now,
                        &mut tool,
                        pending,
                    )
                }
            },
            CommandKind::Caps => {
                let response = if owner {
                    self.read(CAPS_ROUTE, message).await
                } else {
                    None
                };
                commands::caps_reply(author, response.as_ref())
            }
            CommandKind::GoalsTasks => {
                let binding = self.scope.binding_id.as_str();
                let remote_id = message.to_string();
                let plan = commands::goals_tasks_plan(&command.text, author, binding, &remote_id);
                let mut prepared = self.prepare(&plan, message).await;
                let rewrite = |text: &str| adapter_exports::scrub(text, self.audience);
                commands::goals_tasks_reply(
                    &command.text,
                    author,
                    binding,
                    &remote_id,
                    &mut prepared,
                    &rewrite,
                )
            }
            CommandKind::Lanes => {
                let file = if owner {
                    host_tools::lanes_file(gateway, &self.conversation)
                } else {
                    None
                };
                commands::lanes_reply(author, file.as_deref(), now, utc_offset)
            }
        }
    }

    /// Core's `{"text": ...}` for `/status` or `/caps`, or `None` when the
    /// read failed.
    async fn read(&self, route: &str, message: Uuid) -> Option<Value> {
        if route == STATUS_ROUTE {
            self.store
                .whatsapp_command_status(&self.owner, &self.conversation, message)
                .await
                .ok()
                .map(|text| json!({ "text": text }))
        } else {
            self.store
                .whatsapp_command_caps(&self.owner, &self.conversation, message)
                .await
                .ok()
                .map(to_json)
        }
    }

    /// Run Core's side of a goals or tasks plan in-process.
    async fn prepare(&self, plan: &GoalsPlan, message: Uuid) -> Prepared {
        let mut answers = HashMap::new();
        let (owner, conversation) = (&self.owner, &self.conversation);
        match plan {
            GoalsPlan::Reply(_) => {}
            GoalsPlan::List(Resource::Goals) => {
                let answer = match self
                    .store
                    .whatsapp_command_goals(owner, conversation, message)
                    .await
                {
                    Ok(page) => {
                        let mut value = to_json(&page);
                        value["summary"] = to_json(&page.footer);
                        (200, value)
                    }
                    Err(error) => route_failure(error),
                };
                answers.insert(("GET", Resource::Goals.route().to_owned()), answer);
            }
            GoalsPlan::List(Resource::Tasks) => {
                let answer = match self
                    .store
                    .whatsapp_command_tasks(owner, conversation, message)
                    .await
                {
                    Ok(page) => (200, to_json(&page)),
                    Err(error) => route_failure(error),
                };
                answers.insert(("GET", Resource::Tasks.route().to_owned()), answer);
            }
            GoalsPlan::Change { resource, body, .. } => {
                let route = resource.route();
                // The command message is the change's source message.
                answers.insert(
                    ("POST", format!("{route}/sources")),
                    (201, json!({ "message_id": message })),
                );
                let mut body = body.clone();
                body["source_message_id"] = json!(message);
                let answer = match resource {
                    Resource::Goals => {
                        match serde_json::from_value::<WhatsappGoalCommandRequest>(body) {
                            Ok(request) => {
                                let envelope = WhatsappGoalCommandEnvelope::from(request);
                                match self
                                    .store
                                    .whatsapp_command_goal_change(
                                        owner,
                                        conversation,
                                        message,
                                        &envelope,
                                    )
                                    .await
                                {
                                    Ok(receipt) => (
                                        if receipt.duplicate { 200 } else { 201 },
                                        to_json(receipt),
                                    ),
                                    Err(error) => route_failure(error),
                                }
                            }
                            Err(_) => route_failure(ResourceError::Invalid),
                        }
                    }
                    Resource::Tasks => match serde_json::from_value::<WhatsappTaskCommand>(body) {
                        Ok(command) => match self
                            .store
                            .whatsapp_command_task_change(owner, conversation, message, &command)
                            .await
                        {
                            Ok(receipt) => {
                                (if receipt.duplicate { 200 } else { 201 }, to_json(receipt))
                            }
                            Err(error) => route_failure(error),
                        },
                        Err(_) => route_failure(ResourceError::Invalid),
                    },
                };
                answers.insert(("POST", format!("{route}/commands")), answer);
            }
        }
        Prepared(answers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::whatsapp::egress::commands::{capture, SWITCH_FOOTER};

    fn settings(footer: bool) -> RelaySettings {
        RelaySettings {
            reply_prefix: "otcanclaw:".into(),
            limit: relay::DEFAULT_REPLY_CHARS,
            append_debug_footer: footer,
            footer_suppressed: false,
        }
    }

    #[test]
    fn help_is_a_prefixed_notice_with_the_compact_footer() {
        let command = capture("/help", false, false).unwrap();
        let text = match commands::switch_plan(&command.text, Author::Member, false) {
            SwitchPlan::Reply(text) => text,
            other => panic!("{other:?}"),
        };
        let footer = DebugFooter::default();
        let output = command_output(
            &command,
            Uuid::nil(),
            &text,
            Audience { scrub_paths: true },
            &settings(true),
            &footer,
        )
        .unwrap();
        assert_eq!(output.kind.id, "cmd_help");
        assert_eq!(
            output.export_id,
            commands::reply_export_id(command.kind, &Uuid::nil().to_string())
        );
        assert_eq!(output.parts.len(), 1);
        assert_eq!(
            output.parts[0],
            format!(
                "otcanclaw: {}{SWITCH_FOOTER}\n\n{}",
                commands::whatsapp_help(),
                footer.block(None)
            )
        );
        assert!(output.quote.is_none());
        let bare = command_output(
            &command,
            Uuid::nil(),
            &text,
            Audience { scrub_paths: true },
            &settings(false),
            &footer,
        )
        .unwrap();
        assert_eq!(
            bare.parts,
            vec![format!(
                "otcanclaw: {}{SWITCH_FOOTER}",
                commands::whatsapp_help()
            )]
        );
    }

    #[test]
    fn output_kinds_follow_the_command_word() {
        for (text, kind) in [
            ("/HELP", "cmd_help"),
            ("/status", "cmd_status"),
            ("/model x", "cmd_model"),
            ("/switch back", "cmd_switch"),
            ("/goal add x", "cmd_goal"),
            ("/tasks", "cmd_tasks"),
            ("/task 2 done", "cmd_tasks"),
            ("/caps", "cmd_caps"),
            ("/lanes", "cmd_lanes"),
        ] {
            let command = capture(text, false, true).unwrap();
            let output_kind = output_kind(&command);
            assert_eq!(output_kind.id, kind, "{text}");
            assert_eq!(output_kind.namespace, command.kind.namespace(), "{text}");
        }
    }

    #[test]
    fn ledger_failures_map_like_the_adapter_routes() {
        let mut prepared = Prepared(HashMap::from([
            (
                ("GET", Resource::Goals.route().to_owned()),
                route_failure(ResourceError::Conflict("ledger_not_enrolled")),
            ),
            (
                ("GET", Resource::Tasks.route().to_owned()),
                route_failure(ResourceError::Unavailable),
            ),
        ]));
        let rewrite = |text: &str| text.to_owned();
        let goals =
            commands::goals_tasks_reply("/goal", Author::Owner, "b", "r", &mut prepared, &rewrite);
        assert_eq!(goals, "Goals are off for this chat.");
        let tasks =
            commands::goals_tasks_reply("/tasks", Author::Owner, "b", "r", &mut prepared, &rewrite);
        assert_eq!(tasks, "Tasks are not available right now.");
    }
}
