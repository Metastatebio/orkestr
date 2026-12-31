//! Version 0 HTTP contracts. No storage or provider dependencies.
#[path = "messages/accepted_results.rs"]
mod accepted_results;
pub use accepted_results::*;
#[path = "runs/run_updates.rs"]
mod run_updates;
pub use run_updates::*;
#[path = "messages/message_revisions.rs"]
mod message_revisions;
pub use message_revisions::*;
#[path = "messages/source_receipts.rs"]
mod source_receipts;
pub use source_receipts::*;
#[path = "messages/source_intake.rs"]
mod source_intake;
pub use source_intake::*;
#[path = "runs/fast_run_receipt.rs"]
mod fast_run_receipt;
pub use fast_run_receipt::*;
#[path = "messages/archived_history.rs"]
mod archived_history;
pub use archived_history::*;
#[path = "chats/conversations.rs"]
mod conversations;
#[path = "host/live_map.rs"]
mod live_map;
pub use conversations::*;
pub use live_map::*;
#[path = "runs/fast_role_settings.rs"]
mod fast_role_settings;
pub use fast_role_settings::*;
#[path = "settings/conversation_settings.rs"]
mod conversation_settings;
pub use conversation_settings::*;
#[path = "settings/claude_native_reset.rs"]
mod claude_native_reset;
pub use claude_native_reset::*;
#[path = "settings/provider_handoff.rs"]
mod provider_handoff;
pub use provider_handoff::*;
#[path = "settings/provider_sign_in.rs"]
mod provider_sign_in;
pub use provider_sign_in::*;
#[path = "settings/model_policy.rs"]
mod model_policy;
pub use model_policy::*;
#[path = "timers/calendar_rule.rs"]
mod calendar_rule;
pub use calendar_rule::*;
#[path = "timers/timer_results.rs"]
mod timer_results;
pub use timer_results::*;
#[path = "desktops/desktop_leases.rs"]
mod desktop_leases;
pub use desktop_leases::*;
#[path = "timers/agent_timers.rs"]
mod agent_timers;
pub use agent_timers::*;
#[path = "files/local_files.rs"]
mod local_files;
pub use local_files::*;
#[path = "files/workspace_files.rs"]
mod workspace_files;
pub use workspace_files::*;
#[path = "chats/sidebar.rs"]
mod sidebar;
pub use sidebar::*;
#[path = "files/message_attachments.rs"]
mod message_attachments;
pub use message_attachments::*;
#[path = "files/agent_attachments.rs"]
mod agent_attachments;
pub use agent_attachments::*;
#[path = "messages/message_times.rs"]
mod message_times;
pub use message_times::*;
#[path = "messages/conversation_posts.rs"]
mod conversation_posts;
pub use conversation_posts::*;
#[path = "chats/whatsapp_chats.rs"]
mod whatsapp_chats;
pub use whatsapp_chats::*;
#[path = "host/beta.rs"]
mod beta;
#[path = "chats/whatsapp_transport/mod.rs"]
pub mod whatsapp_transport;
pub use beta::*;
#[path = "host/intelligence.rs"]
mod intelligence;
pub use intelligence::*;
#[path = "runs/cancellation.rs"]
mod cancellation;
#[path = "messages/held_inputs.rs"]
mod held_inputs;
pub use held_inputs::*;
#[path = "messages/retired_inputs.rs"]
mod retired_inputs;
pub use retired_inputs::*;
#[path = "runs/execution.rs"]
mod execution;
#[path = "runs/execution_models.rs"]
mod execution_models;
pub use execution::*;
pub use execution_models::*;
#[path = "messages/events.rs"]
mod events;
#[path = "runs/production_events.rs"]
mod production_events;
pub use production_events::*;
#[path = "host/resource_health.rs"]
mod resource_health;
pub use resource_health::*;
#[path = "host/host_metrics.rs"]
mod host_metrics;
pub use host_metrics::*;
#[path = "runs/stopped.rs"]
mod stopped;
pub use cancellation::*;
pub use stopped::*;
#[path = "runs/runtime.rs"]
pub mod runtime;
pub use events::*;
use serde::{Deserialize, Serialize};
use std::fmt;

macro_rules! id {
    ($($name:ident),+ $(,)?) => {$(
        #[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub uuid::Uuid);
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { self.0.fmt(f) }
        }
    )+};
}
id!(
    OwnerId,
    ProjectId,
    ConversationId,
    MessageId,
    TaskId,
    RunId,
    SessionId,
    EventId,
    EffectId,
    ApprovalId,
    ResourceId,
    PayloadId
);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Scope {
    Global,
    Project { project_id: ProjectId },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageInput {
    pub client_message_id: String,
    pub text: String,
}
/// The earlier chat message an owner input replied to (WhatsApp "reply"/quote),
/// kept with the input so the quoted context is never lost. `unavailable` marks a
/// quote that could not be resolved; nothing is guessed in that case.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplyTo {
    #[serde(default)]
    pub message_id: Option<String>,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub sent_at: Option<String>,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub is_own_reply: bool,
    #[serde(default)]
    pub unavailable: bool,
}
impl ReplyTo {
    pub const TEXT_MAX: usize = 500;
    pub const SNIPPET_MAX: usize = 80;
    const FIELD_MAX: usize = 300;

    /// The one-line excerpt interpolated into a textual reply header.
    /// Keep the header's quote and bracket delimiters outside the excerpt.
    pub fn header_snippet(&self) -> String {
        self.excerpt(Self::SNIPPET_MAX)
    }

    /// `header_snippet` with at most `max` characters.
    pub fn excerpt(&self, max: usize) -> String {
        let collapsed = self.text.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut chars = collapsed.chars();
        let mut snippet: String = chars
            .by_ref()
            .take(max)
            .map(|ch| match ch {
                '"' => '\'',
                '[' => '(',
                ']' => ')',
                _ => ch,
            })
            .collect();
        if chars.next().is_some() {
            snippet.pop();
            snippet.truncate(snippet.trim_end().len());
            snippet.push('…');
        }
        snippet
    }

    /// Bounded and non-empty: an empty or oversized quote is refused, not trimmed silently.
    pub fn valid(&self) -> bool {
        let field = |v: &Option<String>| {
            v.as_ref()
                .is_none_or(|s| !s.is_empty() && s.len() <= Self::FIELD_MAX)
        };
        field(&self.message_id)
            && field(&self.author)
            && field(&self.sent_at)
            && self.text.len() <= Self::TEXT_MAX * 4
            && (self.message_id.is_some() || !self.text.is_empty() || self.unavailable)
    }
}
/// `POST /messages` body: the input plus its optional quoted context.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageRequest {
    pub client_message_id: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<ReplyTo>,
    /// Optional fence for an automatic continuation. Checked atomically with
    /// fresh admission; an exact-key receipt retry creates no new input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_provider_generation: Option<i64>,
    /// Exact prior run whose session must still belong to this provider epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuation_source_run_id: Option<RunId>,
    /// Who authored the input, as stated by the caller that verified it (the
    /// web composer: `owner`; the delivery adapter: the sender it checked).
    /// Absent: unattributed. A session never implies an author. Servers that
    /// accept it advertise `message_author` in `/api/v2/health` `features`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<InputAuthor>,
    /// Composer intent. Core verifies the interactive session, owner author
    /// and composer key before recording web provenance. The adapter marker
    /// is derived from the authenticated service session, independent of this
    /// field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_input_source: Option<OwnerInputSource>,
    /// The earlier attempt of this same input that Core retired for
    /// re-admission (ORK-780). Message lists then show this message only.
    /// Servers that accept it advertise `message_retries_v1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_of: Option<MessageId>,
    /// Adapter-only evidence for the WhatsApp numbered answer forms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub whatsapp_ledger_reply: Option<ledger::WhatsappLedgerReply>,
    /// Verified local origin supplied by the adapter service at intake.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_origin: Option<LocalMessageOrigin>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalMessageOrigin {
    pub label: String,
    pub source: String,
    pub sender_ref: Option<String>,
    pub group_reply: bool,
    pub request_spans: Option<LocalRequestSpans>,
}

/// One or two ordered UTF-8 byte ranges in the immutable admitted text. A
/// second range lets the adapter omit an inserted quote ID from the request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct LocalRequestSpans(pub Vec<[u32; 2]>);

impl LocalRequestSpans {
    pub fn slices<'a>(&self, text: &'a str) -> Option<[&'a str; 2]> {
        let slice = |start: u32, end: u32| text.get(start as usize..end as usize);
        match self.0.as_slice() {
            [[start, end]] => Some([slice(*start, *end)?, ""]),
            [[start, first_end], [second_start, end]] if first_end < second_start => {
                Some([slice(*start, *first_end)?, slice(*second_start, *end)?])
            }
            _ => None,
        }
    }
}

impl LocalMessageOrigin {
    pub fn valid(&self) -> bool {
        (1..=64).contains(&self.label.chars().count())
            && self.label.trim() == self.label
            && !self
                .label
                .chars()
                .any(|c| c < ' ' || c == ':' || c == '\u{7f}')
            && (1..=64).contains(&self.source.len())
            && self
                .source
                .as_bytes()
                .first()
                .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            && self
                .source
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"_.:-".contains(&c))
            && !matches!(
                self.source.as_str(),
                "whatsapp_inbound" | "whatsapp_group_relay"
            )
            && self.sender_ref.as_ref().is_none_or(|value| {
                (1..=128).contains(&value.len())
                    && value
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"_.:@-".contains(&c))
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnerInputSource {
    WebComposer,
    WhatsappAdapter,
}
/// Verified author of an admitted input. Only `Owner` may command a thread ask.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputAuthor {
    Owner,
    Member,
    V1Owner,
    V1Agent,
    V1External,
}
impl InputAuthor {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Member => "member",
            Self::V1Owner => "v1_owner",
            Self::V1Agent => "v1_agent",
            Self::V1External => "v1_external",
        }
    }
}
impl MessageRequest {
    pub fn into_parts(self) -> (MessageInput, Option<ReplyTo>) {
        (
            MessageInput {
                client_message_id: self.client_message_id,
                text: self.text,
            },
            self.reply_to,
        )
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcceptanceStatus {
    Accepted,
}
/// Terminal disposition of an accepted input which starts no work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputDisposition {
    CoordinatorAttached,
}
impl InputDisposition {
    pub const COORDINATOR_ATTACHED: &'static str = "coordinator_attached";
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub message_id: MessageId,
    pub event_id: EventId,
    pub sequence: i64,
    pub status: AcceptanceStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disposition: Option<InputDisposition>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectInput {
    pub client_request_id: String,
    pub name: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResourceReadiness {
    pub local_git: String,
    pub local_oxrm: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Project {
    pub project_id: ProjectId,
    pub conversation_id: ConversationId,
    pub name: String,
    pub resources: ResourceReadiness,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectPage {
    pub projects: Vec<Project>,
    pub next_cursor: Option<i64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub message_id: MessageId,
    pub sequence: i64,
    pub actor_kind: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<ReplyTo>,
    /// Where an owner message is routed, normally derived from its idempotency key:
    /// `web` (the web composer's bare UUID), `api` (any other owner-API key),
    /// or the system path (`timer`, `steering`, `thread_ask`). A coordinator
    /// retirement is `coordinator_attached` and stays in this chat. Absent in
    /// exports, so their canonical bytes are unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// Edit and removal state. `text` above is always the immutable original.
    /// Absent in exports, like `origin`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revisions: Option<MessageRevisionState>,
    /// The earlier attempt this re-admitted input replaces (ORK-780). A list
    /// that shows the earlier attempt drops it; one message stays. Absent in
    /// exports, like `origin`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_of: Option<MessageId>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationSnapshot {
    pub conversation_id: ConversationId,
    pub scope: Scope,
    pub messages: Vec<Message>,
    pub last_sequence: i64,
    pub next_cursor: Option<i64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventEnvelope {
    pub event_id: EventId,
    pub schema_version: u32,
    pub owner_id: OwnerId,
    pub scope: Scope,
    pub aggregate_id: ConversationId,
    pub aggregate_version: i64,
    pub sequence: i64,
    pub correlation_id: MessageId,
    pub causation_id: MessageId,
    pub actor_kind: String,
    pub source: String,
    pub occurred_at: String,
    pub payload_ref_or_safe_payload: MessageAccepted,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageAccepted {
    pub kind: String,
    pub message_id: MessageId,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiError {
    pub code: String,
    pub message: String,
    pub request_id: String,
    pub retryable: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Credentials {
    pub username: String,
    pub password: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionResponse {
    pub token: String,
    pub token_type: String,
    pub expires_in: u64,
    pub global_conversation_id: ConversationId,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetupResponse {
    pub global_conversation_id: ConversationId,
}

#[path = "runs/production_cancellation.rs"]
mod production_cancellation;
pub use production_cancellation::*;
#[path = "runs/production_stopped.rs"]
mod production_stopped;
pub use production_stopped::*;

#[path = "runs/execution_control.rs"]
mod execution_control;
pub use execution_control::*;

#[path = "runs/execution_stop.rs"]
mod execution_stop;
pub use execution_stop::*;

#[path = "runs/provider_payload.rs"]
mod provider_payload;
pub use provider_payload::*;

#[path = "runs/execution_acceptance.rs"]
mod execution_acceptance;
pub use execution_acceptance::*;

#[path = "runs/steering.rs"]
mod steering;
pub use steering::*;

#[path = "files/attachments.rs"]
mod attachments;
pub use attachments::*;

#[path = "files/encrypted_upload.rs"]
mod encrypted_upload;
pub use encrypted_upload::*;

#[path = "files/attachment_transfer.rs"]
mod attachment_transfer;
pub use attachment_transfer::*;

#[path = "files/attachment_keys.rs"]
mod attachment_keys;
pub use attachment_keys::*;

#[path = "settings/browser_session.rs"]
mod browser_session;
pub use browser_session::BrowserSessionProjection;

#[path = "messages/automatic_reply.rs"]
mod automatic_reply;
pub use automatic_reply::*;

#[path = "runs/execution_window.rs"]
mod execution_window;
pub use execution_window::*;
#[path = "runs/execution_window_queue.rs"]
mod execution_window_queue;
pub use execution_window_queue::*;

#[path = "runs/execution_window_reconciliation.rs"]
mod execution_window_reconciliation;
pub use execution_window_reconciliation::*;

#[path = "desktops/desktop_inventory.rs"]
mod desktop_inventory;
pub use desktop_inventory::*;

#[path = "desktops/desktop_sharing.rs"]
mod desktop_sharing;
pub use desktop_sharing::*;

#[path = "desktops/desktop_reservations.rs"]
mod desktop_reservations;
pub use desktop_reservations::*;

#[path = "host/build_times.rs"]
pub mod build_times;

/// Task Ledger (docs/v2/task-ledger-architecture.md).
#[path = "tasks/ledger/mod.rs"]
pub mod ledger;
#[path = "host/operator_alerts.rs"]
pub mod operator_alerts;

/// Task Center read models and enrollment controls.
#[path = "tasks/task_center.rs"]
pub mod task_center;
