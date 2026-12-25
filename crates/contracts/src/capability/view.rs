//! The one scoped capability view shared by the web app and the chat `/caps`
//! reply. Labels are authored here so every channel shows the same words.
//! A view lists only capabilities with an effective grant for the viewed chat
//! and carries no other chat's identity, no evidence, paths or secrets.
use super::registry::{
    CapabilityHealth, CapabilityKindName, CapabilityLifecycle, CapabilityStatus,
};
use super::{CapabilityId, PackageVersion, ThreadRef};
use serde::{Deserialize, Serialize};

pub const CHAT_VIEW_PATH: &str = "/api/v2/conversations/{id}/capabilities/view";
/// Chat `/caps` command, also available to the WhatsApp adapter session.
pub const CHAT_CAPS_PATH: &str = "/api/v2/conversations/{id}/capabilities/caps";
/// Alerts raised for a failing capability use this source and the capability
/// ID as the alert name; the view links the firing alert's case.
pub const ALERT_SOURCE: &str = "capability";

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CapabilityGrantView {
    /// Always true for a listed entry: ungranted entries are not listed.
    pub granted_here: bool,
    /// Other chats holding a grant. Present for the owner's browser only.
    pub other_chats: Option<u32>,
    pub label: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CapabilityAlertCase {
    pub case_id: String,
    pub label: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CapabilityView {
    pub id: CapabilityId,
    pub version: PackageVersion,
    pub owner: ThreadRef,
    pub kind: CapabilityKindName,
    pub lifecycle: CapabilityLifecycle,
    pub health: CapabilityHealth,
    pub last_run_at_ms: Option<i64>,
    pub kind_label: String,
    pub lifecycle_label: String,
    pub health_label: String,
    pub last_run_label: String,
    pub grant: CapabilityGrantView,
    /// Set only for a failed or stale capability that has a firing alert.
    pub alert: Option<CapabilityAlertCase>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CapabilityViewPage {
    pub capabilities: Vec<CapabilityView>,
    pub next_after: Option<i64>,
}

/// Reply to the chat `/caps` command.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CapsReply {
    pub text: String,
    pub count: usize,
    pub more: bool,
}

impl CapabilityKindName {
    pub fn label(self) -> &'static str {
        match self {
            Self::Skill => "Skill",
            Self::Watcher => "Watcher",
            Self::Hook => "Hook",
            Self::HostTool => "Host tool",
        }
    }
}

impl CapabilityLifecycle {
    pub fn label(self) -> &'static str {
        match self {
            Self::Proposed => "Proposed",
            Self::Reviewed => "Reviewed",
            Self::Installed => "Installed",
            Self::Active => "Active",
            Self::Disabled => "Disabled",
            Self::Retired => "Retired",
        }
    }
}

impl CapabilityHealth {
    pub fn label(self) -> &'static str {
        match self {
            Self::NotRequired => "No health check",
            Self::Unknown => "Health unknown",
            Self::Healthy => "Healthy",
            Self::Failed => "Failing",
            Self::Stale => "Health check stale",
        }
    }

    pub fn needs_attention(self) -> bool {
        matches!(self, Self::Failed | Self::Stale)
    }
}

pub fn last_run_label(last_run_at_ms: Option<i64>, now_ms: i64) -> String {
    let Some(at) = last_run_at_ms else {
        return "Never run".into();
    };
    let seconds = (now_ms.saturating_sub(at) / 1000).max(0);
    match seconds {
        0..=59 => "Ran just now".into(),
        60..=3599 => format!("Ran {} min ago", seconds / 60),
        3600..=86_399 => format!("Ran {} h ago", seconds / 3600),
        _ => format!("Ran {} d ago", seconds / 86_400),
    }
}

impl CapabilityGrantView {
    pub fn new(other_chats: Option<u32>) -> Self {
        let label = match other_chats {
            Some(0) | None => "Granted to this chat".to_owned(),
            Some(1) => "Granted to this chat and 1 other".to_owned(),
            Some(n) => format!("Granted to this chat and {n} others"),
        };
        Self {
            granted_here: true,
            other_chats,
            label,
        }
    }
}

impl CapabilityView {
    pub fn new(
        status: CapabilityStatus,
        grant: CapabilityGrantView,
        alert: Option<CapabilityAlertCase>,
        now_ms: i64,
    ) -> Self {
        Self {
            kind_label: status.kind.label().into(),
            lifecycle_label: status.lifecycle.label().into(),
            health_label: status.health.label().into(),
            last_run_label: last_run_label(status.last_run_at_ms, now_ms),
            id: status.id,
            version: status.version,
            owner: status.owner,
            kind: status.kind,
            lifecycle: status.lifecycle,
            health: status.health,
            last_run_at_ms: status.last_run_at_ms,
            grant,
            alert: alert.filter(|_| status.health.needs_attention()),
        }
    }

    pub fn summary_line(&self) -> String {
        let mut line = format!(
            "{} {} - {}, {}, {}, owner {}, {}",
            self.id.as_str(),
            self.version.as_str(),
            self.kind_label,
            self.lifecycle_label,
            self.health_label,
            self.owner.as_str(),
            self.last_run_label,
        );
        if let Some(alert) = &self.alert {
            line.push_str(&format!(", {}", alert.label));
        }
        line
    }
}

pub const CAPS_LINES_MAX: usize = 25;

impl CapabilityViewPage {
    pub fn caps_reply(&self) -> CapsReply {
        let more = self.next_after.is_some() || self.capabilities.len() > CAPS_LINES_MAX;
        let shown = &self.capabilities[..self.capabilities.len().min(CAPS_LINES_MAX)];
        let text = if shown.is_empty() {
            "No capabilities are granted to this chat.".to_owned()
        } else {
            let mut text = format!("Capabilities for this chat ({}):", shown.len());
            for view in shown {
                text.push_str("\n- ");
                text.push_str(&view.summary_line());
            }
            if more {
                text.push_str("\n(more not shown; open the web app for the full list)");
            }
            text
        };
        CapsReply {
            text,
            count: shown.len(),
            more,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_run_is_worded_by_age_and_the_caps_reply_is_bounded() {
        let now = 10 * 86_400_000;
        assert_eq!(last_run_label(None, now), "Never run");
        assert_eq!(last_run_label(Some(now - 5_000), now), "Ran just now");
        assert_eq!(last_run_label(Some(now - 5 * 60_000), now), "Ran 5 min ago");
        assert_eq!(
            last_run_label(Some(now - 3 * 3_600_000), now),
            "Ran 3 h ago"
        );
        assert_eq!(
            last_run_label(Some(now - 2 * 86_400_000), now),
            "Ran 2 d ago"
        );
        assert_eq!(last_run_label(Some(now + 9_000), now), "Ran just now");
        let empty = CapabilityViewPage {
            capabilities: vec![],
            next_after: None,
        };
        assert_eq!(
            empty.caps_reply().text,
            "No capabilities are granted to this chat."
        );
        assert_eq!(
            CapabilityGrantView::new(Some(2)).label,
            "Granted to this chat and 2 others"
        );
        assert!(
            CapabilityHealth::Failed.needs_attention()
                && !CapabilityHealth::Healthy.needs_attention()
        );
    }
}
