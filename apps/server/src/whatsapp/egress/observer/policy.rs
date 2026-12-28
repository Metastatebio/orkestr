//! Per-binding presentation settings the egress observers apply.

use super::super::adapter_exports::Audience;
use super::super::sources::RelaySettings;
use orkestr_v2_store_sqlite::whatsapp_egress::{AnswersSince, EgressSettings};
use serde_json::Value;

/// The binding settings of one chat, with the adapter's defaults.
#[derive(Clone, Debug)]
pub struct BindingPolicy {
    /// `progress_updates`: intermediate payloads are posted.
    pub progress_updates: bool,
    /// `deep_updates`: explicit, else on only without participants.
    pub deep_updates: Option<bool>,
    /// `deep_heartbeat` (default true): "still working" lines.
    pub deep_heartbeat: bool,
    /// `owner_only_verified`: the group holds only the owner.
    pub owner_only_verified: bool,
    /// `local_reply_mirror` (default true).
    pub local_reply_mirror: bool,
    /// `connected_assistant_label`.
    pub connected_assistant_label: Option<String>,
    /// `goal_footer` (default false): the binding's goal footer setting.
    pub goal_footer: bool,
    /// Work notices: `ORKESTR_V2_WORK_RELAY_V1`, an enabled binding,
    /// `progress_updates` and an unshared chat.
    pub work_notices: bool,
    /// The binding names participants other than the owner.
    pub participants: bool,
    /// `attachments`: files are named and sent. Always: the stored settings
    /// have no such switch.
    pub attachments: bool,
    /// Whether the operator allows staging reply files.
    pub reply_files_enabled: bool,
    /// `owner_label` (default `Owner`).
    pub owner_label: String,
    /// The relay's prefix, limit and footer settings for this group.
    pub relay: RelaySettings,
    /// The relay acknowledgement policy, kept opaque.
    pub acknowledgement: Option<Value>,
    /// Owner web messages are mirrored (`Worker.web_mirror`, always on).
    pub web_mirror: bool,
    /// Host results and notes admitted before their time are never answered
    /// in the chat.
    pub answers_since: AnswersSince,
    /// Conversation sequence at the handoff: observers adopt nothing at or
    /// before it.
    pub switched_sequence: i64,
    /// The stored settings last adopted by [`Self::apply_reviewed`].
    reviewed: Option<EgressSettings>,
}

impl BindingPolicy {
    /// The adapter defaults with `relay` and the switch point.
    pub fn new(relay: RelaySettings, switched_sequence: i64) -> Self {
        Self {
            progress_updates: false,
            deep_updates: None,
            deep_heartbeat: true,
            owner_only_verified: false,
            local_reply_mirror: true,
            connected_assistant_label: None,
            goal_footer: false,
            work_notices: false,
            participants: false,
            attachments: true,
            reply_files_enabled: true,
            owner_label: "Owner".to_owned(),
            relay,
            acknowledgement: None,
            web_mirror: true,
            answers_since: AnswersSince::default(),
            switched_sequence,
            reviewed: None,
        }
    }

    /// Adopt a reviewed policy revision's settings. Returns whether the
    /// observer must start over: not when only the footer or the reply prefix
    /// changed, because they decide how a message looks and not which ones are
    /// sent. A restart then would forget what the work notices last told.
    #[must_use]
    pub fn apply_reviewed(&mut self, settings: EgressSettings) -> bool {
        let restart = self.reviewed.as_ref().is_none_or(|known| {
            let mut known = known.clone();
            let shown = &settings.presentation;
            known.presentation.footer_suppressed = shown.footer_suppressed;
            known
                .presentation
                .reply_prefix
                .clone_from(&shown.reply_prefix);
            known != settings
        });
        self.reviewed = Some(settings.clone());
        let work_notices = settings.admits_work_notice();
        let presentation = settings.presentation;
        self.owner_only_verified = settings.owner_only_verified;
        self.participants = settings.has_listed_participants;
        self.progress_updates = settings.progress_updates;
        self.deep_heartbeat = settings.deep_heartbeat;
        self.work_notices = work_notices;
        self.deep_updates = presentation.deep_updates;
        self.local_reply_mirror = presentation.local_reply_mirror;
        self.connected_assistant_label = presentation.connected_assistant_label;
        self.goal_footer = presentation.goal_footer_default;
        self.relay.reply_prefix = presentation.reply_prefix.unwrap_or_default();
        self.relay.limit = presentation
            .max_reply_chars
            .and_then(|limit| usize::try_from(limit).ok())
            .unwrap_or(super::super::relay::reply_limit(None, None));
        self.relay.append_debug_footer = presentation.append_debug_footer;
        self.relay.footer_suppressed = presentation.footer_suppressed;
        self.acknowledgement = presentation.acknowledgement;
        self.switched_sequence = presentation.switched_sequence;
        restart
    }

    /// `deep_updates.enabled`.
    pub fn deep_updates_enabled(&self) -> bool {
        self.deep_updates.unwrap_or(!self.participants)
    }

    /// `registry.scrubs_paths`: every chat but a verified owner-only one.
    pub fn scrubs_paths(&self) -> bool {
        !(self.owner_only_verified && !self.participants)
    }

    /// The export scrub audience.
    pub fn audience(&self) -> Audience {
        Audience {
            scrub_paths: self.scrubs_paths(),
        }
    }

    /// `Ledger.routine_footer`: the conversation override, else the binding.
    pub fn routine_footer(&self, override_setting: Option<bool>) -> bool {
        override_setting.unwrap_or(self.goal_footer)
    }

    /// The ledger's work-notice gate (`Ledger.work_notices`).
    pub fn ledger_work_notices(&self) -> bool {
        self.work_notices && self.deep_heartbeat
    }
}
