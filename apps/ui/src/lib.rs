//! Client presentation only. Accepted input is not model completion.
pub mod acceptance;
pub mod accepted_payloads;
pub mod accepted_results;
pub mod app_links;
pub mod archived_history;
pub mod ledger;
pub mod payload;
use orkestr_v2_contracts::{ConversationSnapshot, Message, MessageInput, Scope};
use std::collections::BTreeMap;

pub mod chat_settings;
pub mod execution;
pub mod host_resources;
pub mod model_settings;
pub mod provider_handoff;
mod reconcile;
pub mod run_state;
pub mod session_scope;
pub mod sites;
pub mod stop;
pub mod tracker_setup;
pub mod tracker_table;
pub mod whatsapp_chat;
pub mod workers;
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
        if notice.change.kind == orkestr_v2_contracts::MessageRevisionKind::Delete {
            state.can_revise = false;
        }
        state.latest = Some(notice.change);
    }
}

pub mod held_inputs;
pub mod live_answer;
pub mod live_stream;

pub mod timer_labels;
pub mod timer_rules;
pub mod timers;
pub mod worker_tasks;

pub mod build_identity;

pub mod task_draft_lifetime;

pub mod steering;

pub mod worker_time_limit;

pub mod memory_client;
pub mod memory_state;

pub mod beta_window;

pub mod beta_inputs;
pub mod page_memory;

pub mod chat_files;
pub mod chat_timeline;
pub mod composer_attachments;
pub mod conversation_directory;
pub mod conversation_status;
pub mod credentials;
pub mod host_metrics;
pub mod intelligence;
pub mod live_map;
pub mod message_time;
pub mod outbox;
pub mod rich_text;
pub mod route;
pub mod run_updates;
pub mod send_intent;
pub mod sidebar;

pub mod upload_progress;
pub mod workspace_files;

pub mod deployment_times;
pub mod desk_presentation;
pub mod message_file_refs;
pub mod oversized_message;

pub mod task_center;
pub mod thread_answer;
