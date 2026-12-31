//! Client presentation only. Accepted input is not model completion.
#[path = "results/acceptance.rs"]
pub mod acceptance;
#[path = "results/accepted_payloads.rs"]
pub mod accepted_payloads;
#[path = "results/accepted_results.rs"]
pub mod accepted_results;
#[path = "sites/app_links.rs"]
pub mod app_links;
#[path = "messages/archived_history.rs"]
pub mod archived_history;
#[path = "tasks/ledger.rs"]
pub mod ledger;
#[path = "results/payload.rs"]
pub mod payload;
use orkestr_v2_contracts::{ConversationSnapshot, Message, MessageInput, Scope};
use std::collections::BTreeMap;

#[path = "chats/chat_settings.rs"]
pub mod chat_settings;
#[path = "runs/execution.rs"]
pub mod execution;
#[path = "host/host_resources.rs"]
pub mod host_resources;
#[path = "settings/model_settings.rs"]
pub mod model_settings;
#[path = "runs/provider_handoff.rs"]
pub mod provider_handoff;
#[path = "messages/reconcile.rs"]
mod reconcile;
#[path = "runs/run_state.rs"]
pub mod run_state;
#[path = "client/session_scope.rs"]
pub mod session_scope;
#[path = "sites/sites.rs"]
pub mod sites;
#[path = "runs/stop.rs"]
pub mod stop;
#[path = "chats/whatsapp_chat.rs"]
pub mod whatsapp_chat;
pub use reconcile::{newest_page, reconcile};

pub const WINDOW: usize = 100;

#[derive(Clone, Default)]
pub struct Draft {
    pub text: String,
    pub revision: u64,
    pub pending: Option<Submission>,
    /// The message this draft replies to (web UI reply), sent with it.
    pub quote: Option<orkestr_v2_contracts::ReplyTo>,
}

#[derive(Clone)]
pub struct Submission {
    pub input: MessageInput,
    pub revision: u64,
}

impl Draft {
    pub fn edit(&mut self, text: String) {
        self.text = text;
        self.revision += 1;
    }

    pub fn prepare(&mut self, key: String) -> Result<MessageInput, &'static str> {
        if let Some(pending) = &self.pending {
            return Ok(pending.input.clone());
        }
        if self.text.trim().is_empty() || self.text.len() > 32768 {
            return Err("Message must contain 1–32768 UTF-8 bytes.");
        }
        let input = MessageInput {
            client_message_id: key,
            text: self.text.clone(),
        };
        self.pending = Some(Submission {
            input: input.clone(),
            revision: self.revision,
        });
        Ok(input)
    }

    pub fn accepted(&mut self) {
        if let Some(pending) = self.pending.take() {
            if pending.revision == self.revision {
                self.text.clear();
                self.revision += 1;
            }
        }
    }
}

#[derive(Clone, Default)]
pub struct Projection {
    pub messages: BTreeMap<i64, Message>,
    pub watermark: i64,
    pub scope: Option<Scope>,
    pub conversation_id: Option<String>,
}

impl Projection {
    pub fn page(&mut self, page: ConversationSnapshot) -> Result<(), &'static str> {
        if self
            .scope
            .as_ref()
            .is_some_and(|scope| scope != &page.scope)
            || self
                .conversation_id
                .as_ref()
                .is_some_and(|id| id != &page.conversation_id.to_string())
        {
            return Err("Snapshot scope mismatch");
        }
        if page.last_sequence < 0 {
            return Err("Invalid snapshot watermark");
        }
        let mut incoming = BTreeMap::new();
        for message in &page.messages {
            if message.sequence <= 0 || message.sequence > page.last_sequence {
                return Err("Invalid message sequence");
            }
            let old = incoming
                .insert(message.sequence, message)
                .or_else(|| self.messages.get(&message.sequence));
            if let Some(old) = old {
                if old.message_id != message.message_id
                    || old.text != message.text
                    || old.actor_kind != message.actor_kind
                {
                    return Err("Conflicting snapshot; reconnect required");
                }
            }
        }
        self.scope = Some(page.scope);
        self.conversation_id = Some(page.conversation_id.to_string());
        let notices: Vec<_> = page
            .messages
            .iter()
            .filter_map(|message| message.revisions.as_ref()?.notice_for.clone())
            .collect();
        // A re-admitted input names the earlier attempt it replaces (ORK-780):
        // the chat keeps one message for it, even when the earlier attempt is
        // already shown or arrives in this same page.
        let replaced: Vec<_> = page
            .messages
            .iter()
            .filter_map(|message| message.retry_of.clone())
            .collect();
        for message in page.messages {
            self.messages.insert(message.sequence, message);
            while self.messages.len() > WINDOW {
                self.messages.pop_first();
            }
        }
        if !replaced.is_empty() {
            self.messages
                .retain(|_, message| !replaced.contains(&message.message_id));
        }
        // A catch-up page holds only new rows. An edit or removal of an older
        // message arrives as a notice row, so it updates the row it names here.
        for notice in notices {
            self.announce(notice);
        }
        self.watermark = self.watermark.max(page.last_sequence);
        Ok(())
    }
}

impl Projection {
    fn announce(&mut self, notice: orkestr_v2_contracts::MessageRevisionNotice) {
        // One merged WhatsApp message changed; the text shown here did not.
        if notice.part {
            return;
        }
        let Some(target) = self
            .messages
            .values_mut()
            .find(|message| message.message_id == notice.target_message_id)
        else {
            return;
        };
        let state = target.revisions.get_or_insert_with(Default::default);
        if state
            .latest
            .as_ref()
            .is_some_and(|latest| latest.revision >= notice.change.revision)
        {
            return;
        }
        state.latest = Some(notice.change);
    }
}

#[path = "composer/held_inputs.rs"]
pub mod held_inputs;
#[path = "runs/live_answer.rs"]
pub mod live_answer;
#[path = "client/live_stream.rs"]
pub mod live_stream;

#[path = "timers/timer_labels.rs"]
pub mod timer_labels;
#[path = "timers/timer_rules.rs"]
pub mod timer_rules;
#[path = "timers/timers.rs"]
pub mod timers;

#[path = "page/build_identity.rs"]
pub mod build_identity;

#[path = "runs/steering.rs"]
pub mod steering;

#[path = "settings/beta_window.rs"]
pub mod beta_window;

#[path = "settings/beta_inputs.rs"]
pub mod beta_inputs;
#[path = "client/page_memory.rs"]
pub mod page_memory;

#[path = "files/chat_files.rs"]
pub mod chat_files;
#[path = "messages/chat_timeline.rs"]
pub mod chat_timeline;
#[path = "composer/composer_attachments.rs"]
pub mod composer_attachments;
#[path = "chats/conversation_directory.rs"]
pub mod conversation_directory;
#[path = "chats/conversation_status.rs"]
pub mod conversation_status;
#[path = "settings/credentials.rs"]
pub mod credentials;
#[path = "host/host_metrics.rs"]
pub mod host_metrics;
#[path = "host/intelligence.rs"]
pub mod intelligence;
#[path = "host/live_map.rs"]
pub mod live_map;
#[path = "messages/message_time.rs"]
pub mod message_time;
#[path = "composer/outbox.rs"]
pub mod outbox;
#[path = "messages/rich_text.rs"]
pub mod rich_text;
#[path = "client/route.rs"]
pub mod route;
#[path = "runs/run_updates.rs"]
pub mod run_updates;
#[path = "composer/send_intent.rs"]
pub mod send_intent;
#[path = "chats/sidebar.rs"]
pub mod sidebar;

#[path = "files/upload_progress.rs"]
pub mod upload_progress;
#[path = "files/workspace_files.rs"]
pub mod workspace_files;

#[path = "host/deployment_times.rs"]
pub mod deployment_times;
#[path = "desks/desk_presentation.rs"]
pub mod desk_presentation;
#[path = "files/message_file_refs.rs"]
pub mod message_file_refs;
#[path = "messages/oversized_message.rs"]
pub mod oversized_message;

#[path = "tasks/task_center.rs"]
pub mod task_center;
#[path = "messages/thread_answer.rs"]
pub mod thread_answer;
