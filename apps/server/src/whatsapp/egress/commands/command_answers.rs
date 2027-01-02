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
//! A command found started after a restart runs again; goal and task changes
//! keep their idempotency key. Core's `goals/sources` step is in-process: the source
//! message of a goal or task change is the command message itself.

use super::adapter_exports::{self, Audience};
use super::commands::{
    self, Author, Command, GoalsPlan, Kind as CommandKind, LedgerTransport, Resource,
    TransportError,
};
use super::kinds::{self, Kind};
use super::model_command::{self, Choices};
use super::producer::{self, Output};
use super::relay::{self, ChunkInput, Delivery, Entry};
use super::sources::{RelaySettings, SourceError};
use crate::whatsapp::rendering::DebugFooter;
use crate::AppState;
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

/// Where one binding's answerer is between passes. After a restart it starts
/// at 0, and the egress store shows which commands are answered.
#[derive(Debug, Default)]
pub struct AnswerState {
    /// Every command up to this binding sequence is answered.
    pub answered_through: u64,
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
    /// The export scrub of switch-family replies.
    pub audience: Audience,
    pub relay: RelaySettings,
    pub footer: DebugFooter,
    /// The model catalog and the settings link; `None` in a store-only pass.
    pub app: Option<&'a AppState>,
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
    };
    kinds::kind(id).expect("registered command kind")
}

/// The relay route path for one command reply: the export scrub when the
/// kind scrubs, the reply prefix and the compact notice footer. No command
/// reply reaches the default budget; over a smaller one it is refused.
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
    pub async fn drive(&self, state: &mut AnswerState) -> Result<usize, SourceError> {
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
                    if reply == CommandReply::Pending && !self.start(&command, &identity).await? {
                        return Ok(queued);
                    }
                    let text = self.answer(&ingress, &command).await;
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
                state.answered_through = ingress.sequence;
            }
            if !full {
                return Ok(queued);
            }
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
    async fn answer(&self, ingress: &IngressCommand, command: &Command) -> String {
        let author = author(ingress.author_role);
        let message = ingress.message_id.0;
        match command.kind {
            CommandKind::Switch => match commands::switch_reply(&command.text, author) {
                Some(text) => text,
                None if !commands::is_status(&command.text) => {
                    let text = self.model(&command.text, message).await;
                    model_command::with_footer(
                        text.as_deref().unwrap_or(model_command::MODEL_FAILED),
                    )
                }
                None => {
                    let response = if author == Author::Owner {
                        self.store
                            .whatsapp_command_status(&self.owner, &self.conversation, message)
                            .await
                            .ok()
                            .map(|text| json!({ "text": text }))
                    } else {
                        None
                    };
                    commands::status_reply(author, response.as_ref())
                }
            },
            CommandKind::Caps => commands::CAPS_REPLY.to_owned(),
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
        }
    }

    /// The owner's `/model` or `/switch`: the list, a refusal or the saved change.
    async fn model(&self, text: &str, message: Uuid) -> Result<String, ResourceError> {
        let (owner, conversation) = (&self.owner, &self.conversation);
        let (settings, provider_fixed) = self
            .store
            .whatsapp_command_settings(owner, conversation, message)
            .await?;
        let catalog = match self.app.and_then(|app| app.window_controller.as_ref()) {
            Some(controller) => controller.codex_model_catalog().await,
            None => None,
        };
        let choices = Choices {
            provider: settings.provider,
            model: settings.model,
            effort: settings.reasoning_effort,
            codex_default: orkestr_v2_store_sqlite::codex_default_model(),
            codex: catalog.map(|c| c.models).filter(|m| !m.is_empty()),
            claude: self.app.is_some_and(|app| app.claude_turns),
            provider_fixed,
            settings_link: self
                .app
                .map(|app| format!("{}/#conversation/{conversation}/settings", app.origin)),
        };
        let change = match model_command::plan(text, &choices) {
            Ok(change) => change,
            Err(reply) => return Ok(reply),
        };
        self.store
            .whatsapp_command_model_change(
                owner,
                conversation,
                message,
                change.provider,
                change.model.clone(),
                change.effort.clone(),
            )
            .await?;
        Ok(model_command::changed(&change, &choices.codex_default))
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
            reply_prefix: "assistant:".into(),
            limit: relay::DEFAULT_REPLY_CHARS,
            append_debug_footer: footer,
            footer_suppressed: false,
        }
    }

    #[test]
    fn help_is_a_prefixed_notice_with_the_compact_footer() {
        let command = capture("/help", false).unwrap();
        let text = commands::switch_reply(&command.text, Author::Member).unwrap();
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
                "assistant: {}{SWITCH_FOOTER}\n\n{}",
                commands::WHATSAPP_HELP,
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
                "assistant: {}{SWITCH_FOOTER}",
                commands::WHATSAPP_HELP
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
        ] {
            let command = capture(text, false).unwrap();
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
