//! Per-binding presentation settings the egress observers apply.

use super::super::adapter_exports::Audience;
use super::super::sources::RelaySettings;
use orkestr_v2_store_sqlite::whatsapp_egress::{AnswersSince, EgressPresentation, EgressSettings};
use serde_json::Value;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PolicyError {
    /// A field is missing or has the wrong type (`config_*` in the adapter).
    Field(&'static str),
}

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
    /// `attachments`: files are named and sent. Always, unless an adapter
    /// document says otherwise: the stored settings have no such switch.
    pub attachments: bool,
    /// Whether the operator allows staging reply files.
    pub reply_files_enabled: bool,
    /// `owner_label` (default `Owner`).
    pub owner_label: String,
    /// Maximum idle queue age before refusing an input without a window.
    pub max_input_age_s: f64,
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
            max_input_age_s: super::super::recovery::DEFAULT_MAX_INPUT_AGE_S,
            relay,
            acknowledgement: None,
            web_mirror: true,
            answers_since: AnswersSince::default(),
            switched_sequence,
            reviewed: None,
        }
    }

    /// Read the adapter's binding document (`config.binding`). `enabled` is
    /// the binding's state and `work_relay` whether
    /// `ORKESTR_V2_WORK_RELAY_V1=1` was set for the adapter.
    pub fn from_adapter_binding(
        document: &Value,
        relay: RelaySettings,
        switched_sequence: i64,
        work_relay: bool,
    ) -> Result<Self, PolicyError> {
        let object = document
            .as_object()
            .ok_or(PolicyError::Field("binding_fields"))?;
        let flag = |key: &'static str, default: Option<bool>| match object.get(key) {
            None => default.ok_or(PolicyError::Field(key)),
            Some(Value::Bool(value)) => Ok(*value),
            Some(_) => Err(PolicyError::Field(key)),
        };
        let mut policy = Self::new(relay, switched_sequence);
        if let Some(value) = object.get("max_input_age_seconds") {
            let seconds = value
                .as_u64()
                .filter(|s| (60..=604800).contains(s))
                .ok_or(PolicyError::Field("max_input_age_seconds"))?;
            policy.max_input_age_s = seconds as f64;
        }
        policy.progress_updates = flag("progress_updates", None)?;
        policy.attachments = flag("attachments", None)?;
        let enabled = flag("enabled", None)?;
        policy.owner_only_verified = flag("owner_only_verified", Some(false))?;
        policy.deep_heartbeat = flag("deep_heartbeat", Some(true))?;
        policy.local_reply_mirror = flag("local_reply_mirror", Some(true))?;
        policy.goal_footer = flag("goal_footer", Some(false))?;
        policy.deep_updates = match object.get("deep_updates") {
            None | Some(Value::Null) => None,
            Some(Value::Bool(value)) => Some(*value),
            Some(_) => return Err(PolicyError::Field("deep_updates")),
        };
        policy.participants = match object.get("participants") {
            None => false,
            Some(Value::Array(items)) => !items.is_empty(),
            Some(_) => return Err(PolicyError::Field("participants")),
        };
        policy.connected_assistant_label = match object.get("connected_assistant_label") {
            None | Some(Value::Null) => None,
            Some(Value::String(label)) => Some(label.clone()),
            Some(_) => return Err(PolicyError::Field("connected_assistant_label")),
        };
        if let Some(label) = object.get("owner_label") {
            policy.owner_label = label
                .as_str()
                .ok_or(PolicyError::Field("owner_label"))?
                .to_owned();
        }
        policy.work_notices =
            work_relay && enabled && policy.progress_updates && !policy.scrubs_paths();
        Ok(policy)
    }

    pub fn reviewed_settings(&self, switched_ms: i64) -> EgressSettings {
        EgressSettings {
            owner_only_verified: self.owner_only_verified,
            has_listed_participants: self.participants,
            progress_updates: self.progress_updates,
            deep_heartbeat: self.deep_heartbeat,
            work_notices: self.work_notices,
            presentation: EgressPresentation {
                deep_updates: self.deep_updates,
                local_reply_mirror: self.local_reply_mirror,
                connected_assistant_label: self.connected_assistant_label.clone(),
                goal_footer_default: self.goal_footer,
                reply_prefix: Some(self.relay.reply_prefix.clone()),
                max_reply_chars: i64::try_from(self.relay.limit).ok(),
                append_debug_footer: self.relay.append_debug_footer,
                footer_suppressed: self.relay.footer_suppressed,
                acknowledgement: self.acknowledgement.clone(),
                switched_sequence: self.switched_sequence,
                switched_ms,
            },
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn relay() -> RelaySettings {
        RelaySettings {
            reply_prefix: "fixture:".into(),
            limit: 40_000,
            append_debug_footer: true,
            footer_suppressed: false,
        }
    }

    #[test]
    fn adapter_document_defaults() {
        let document = json!({"enabled": true, "revoked": false, "progress_updates": true,
            "attachments": false, "owner_only_verified": true});
        let policy = BindingPolicy::from_adapter_binding(&document, relay(), 7, true).unwrap();
        assert!(policy.deep_heartbeat && policy.deep_updates_enabled());
        assert!(!policy.scrubs_paths() && policy.work_notices);
        assert_eq!(policy.switched_sequence, 7);
        let shared = json!({"enabled": true, "progress_updates": true, "attachments": true,
            "participants": [{"ids": ["49170000000@c.us"], "label": "A", "role": "member"}],
            "deep_heartbeat": false, "goal_footer": true});
        let policy = BindingPolicy::from_adapter_binding(&shared, relay(), 0, true).unwrap();
        assert!(!policy.deep_updates_enabled() && policy.scrubs_paths());
        assert!(!policy.work_notices && !policy.deep_heartbeat);
        assert!(policy.routine_footer(None) && !policy.routine_footer(Some(false)));
        assert_eq!(
            BindingPolicy::from_adapter_binding(&json!({"enabled": true}), relay(), 0, false)
                .unwrap_err(),
            PolicyError::Field("progress_updates")
        );
    }
}
