//! Owner conversation sidebar: conversations in one activity-ordered list. Observation only: an
//! entry never admits input, starts execution or grants authority.
use crate::ConversationId;
use serde::{Deserialize, Serialize};

pub const SIDEBAR_MAX_ENTRIES: usize = 400;
pub const SIDEBAR_PREVIEW_MAX: usize = 160;
pub const SIDEBAR_NAME_MAX: usize = 300;
pub const SIDEBAR_KEY_MAX: usize = 220;
pub const V1_THREAD_ID_MAX: usize = 200;

/// V1 thread identifiers as V1 writes them (`uuid`, hex, `worker-<parent>-<hex>`).
pub fn valid_v1_thread_id(value: &str) -> bool {
    (1..=V1_THREAD_ID_MAX).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
}
fn label(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && value.chars().count() <= max && !value.chars().any(char::is_control)
}

/// `v2:<conversation uuid>` names an entry; `v1:<V1 thread id>` only a visibility mark.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SidebarKey {
    V2(ConversationId),
    V1(String),
}
impl SidebarKey {
    pub fn parse(value: &str) -> Option<Self> {
        if value.len() > SIDEBAR_KEY_MAX {
            return None;
        }
        if let Some(id) = value.strip_prefix("v2:") {
            let id = uuid::Uuid::parse_str(id).ok().filter(|id| !id.is_nil())?;
            // Canonical form only, so one conversation has exactly one key.
            return (id.to_string() == value[3..]).then_some(Self::V2(ConversationId(id)));
        }
        let id = value.strip_prefix("v1:")?;
        valid_v1_thread_id(id).then(|| Self::V1(id.to_owned()))
    }
}
impl std::fmt::Display for SidebarKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::V2(id) => write!(f, "v2:{id}"),
            Self::V1(id) => write!(f, "v1:{id}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SidebarSource {
    /// A native V2 conversation (possibly with imported V1 history).
    V2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SidebarAuthor {
    Owner,
    Assistant,
    Participant,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SidebarPreview {
    pub author: SidebarAuthor,
    /// One line, at most `SIDEBAR_PREVIEW_MAX` characters.
    pub text: String,
}
impl SidebarPreview {
    pub fn is_valid(&self) -> bool {
        self.text.chars().count() <= SIDEBAR_PREVIEW_MAX && !self.text.chars().any(char::is_control)
    }
}

/// Live runtime state from durable window and run rows (Fast, Deep and Worker roles).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SidebarActivity {
    /// A Fast reply is being produced.
    pub fast: bool,
    /// A Deep turn is running or its window is opening.
    pub deep: bool,
    /// Running Worker runs.
    pub workers: u32,
}
impl SidebarActivity {
    pub fn active(&self) -> bool {
        self.fast || self.deep || self.workers > 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SidebarEntry {
    /// `v2:<uuid>`.
    pub key: String,
    pub source: SidebarSource,
    pub name: String,
    pub conversation_id: Option<ConversationId>,
    /// The V1 thread this conversation was imported from.
    pub v1_thread_id: Option<String>,
    /// Key of the parent entry for a sub-chat.
    pub parent_key: Option<String>,
    pub last_activity_ms: Option<i64>,
    pub preview: Option<SidebarPreview>,
    /// Replies newer than the owner's last view.
    pub unread: u32,
    pub activity: SidebarActivity,
    /// Always false; like `source` and `v1_status` only for app pages still open from before.
    pub read_only: bool,
    /// The coordinator works in this chat.
    pub coordinator: bool,
    /// Value to report as read when the owner opens this entry.
    pub read_marker: i64,
    /// Name of the WhatsApp group this chat is bound to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub whatsapp: Option<String>,
    /// A system/technical chat (probe, rehearsal, test) the owner marked
    /// hidden, or a sub-chat of one. It keeps running and stays reachable by
    /// its URL; the sidebar lists it only when system chats are shown.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
}
impl SidebarEntry {
    pub fn is_valid(&self) -> bool {
        matches!(SidebarKey::parse(&self.key), Some(SidebarKey::V2(id))
            if self.conversation_id.as_ref() == Some(&id) && !self.read_only)
            && label(&self.name, SIDEBAR_NAME_MAX)
            && self.v1_thread_id.as_deref().is_none_or(valid_v1_thread_id)
            && self
                .parent_key
                .as_deref()
                .is_none_or(|p| p != self.key && SidebarKey::parse(p).is_some())
            && self.last_activity_ms.is_none_or(|t| t > 0)
            && self.preview.as_ref().is_none_or(SidebarPreview::is_valid)
            && self.read_marker >= 0
            && self
                .whatsapp
                .as_deref()
                .is_none_or(|g| label(g, SIDEBAR_NAME_MAX))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SidebarV1Status {
    Ready,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidebarGoalPreview {
    pub title: Option<String>,
    pub total: usize,
    pub enrolled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SidebarPage {
    pub schema_version: u32,
    pub observed_at_ms: i64,
    pub v1_status: SidebarV1Status,
    /// Newest activity first; parents and children are both listed flat.
    pub entries: Vec<SidebarEntry>,
    pub truncated: bool,
    /// Hidden (system) entries: left out of `entries` unless the request
    /// asked for them (`?include_hidden=true`), then listed with `hidden`.
    #[serde(default)]
    pub hidden_count: u32,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub main_goals: std::collections::BTreeMap<String, SidebarGoalPreview>,
}
impl SidebarPage {
    pub fn is_valid(&self) -> bool {
        let mut keys = std::collections::HashSet::new();
        self.schema_version == 1
            && self.observed_at_ms > 0
            && self.entries.len() <= SIDEBAR_MAX_ENTRIES
            && self.hidden_count as usize <= SIDEBAR_MAX_ENTRIES
            && self.main_goals.len() <= self.entries.len()
            && self.entries.iter().filter(|e| e.hidden).count() <= self.hidden_count as usize
            && self
                .entries
                .iter()
                .all(|e| e.is_valid() && keys.insert(e.key.as_str()))
    }
}

/// `PUT /api/v2/sidebar/read`: the owner viewed `key` up to `marker`
/// (conversation sequence). Marks never move back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SidebarReadMark {
    pub key: String,
    pub marker: i64,
}
impl SidebarReadMark {
    pub fn is_valid(&self) -> bool {
        SidebarKey::parse(&self.key).is_some() && self.marker >= 0
    }
}

pub const SIDEBAR_HIDDEN_REASON_MAX: usize = 200;

/// `PUT /api/v2/sidebar/visibility`: mark a sidebar entry (`v2:<uuid>` or
/// `v1:<thread>`) as a hidden system chat, or show it again. Visibility only:
/// a hidden chat keeps running, keeps its bindings and opens by its URL.
/// Hiding a V1 thread hides the conversation it moved to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SidebarVisibility {
    pub key: String,
    pub hidden: bool,
    /// Why it is hidden (ops note, e.g. "WhatsApp health probe").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}
impl SidebarVisibility {
    pub fn is_valid(&self) -> bool {
        SidebarKey::parse(&self.key).is_some()
            && self
                .reason
                .as_deref()
                .is_none_or(|r| label(r, SIDEBAR_HIDDEN_REASON_MAX))
            && (self.hidden || self.reason.is_none())
    }
}

/// Answer of `GET` and `POST /api/v2/conversations/{id}/archive`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConversationArchive {
    pub name: String,
    pub archived: bool,
    /// Whether the chat's WhatsApp link is on; absent without a link.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub whatsapp_link: Option<bool>,
}

/// Durable V1 lineage of an imported conversation: the V1 thread it came from
/// and, for a V1 worker sub-thread, the V1 parent thread. Write-once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConversationLineage {
    pub source_instance: String,
    pub source_thread_id: String,
    pub source_parent_thread_id: Option<String>,
}
impl ConversationLineage {
    pub fn is_valid(&self) -> bool {
        label(&self.source_instance, 200)
            && valid_v1_thread_id(&self.source_thread_id)
            && self
                .source_parent_thread_id
                .as_deref()
                .is_none_or(|p| valid_v1_thread_id(p) && p != self.source_thread_id)
    }
}

/// V1 public references (`packages/storage/src/public-references.js`):
/// a prefix and 22 base64url characters (16 random bytes).
fn public_ref(value: &str, prefix: &str) -> bool {
    value.strip_prefix(prefix).is_some_and(|token| {
        token.len() == 22
            && token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            // 16 bytes in 22 base64url characters leave 4 zero bits at the end.
            && token
                .bytes()
                .last()
                .is_some_and(|b| b"AQgw".contains(&b))
    })
}
/// `thr_<22 base64url>`: an old V1 thread deep link reference.
pub fn valid_v1_thread_ref(value: &str) -> bool {
    public_ref(value, "thr_")
}
/// `ins_<22 base64url>`: an old V1 instance deep link reference.
pub fn valid_v1_instance_ref(value: &str) -> bool {
    public_ref(value, "ins_")
}

/// `GET /api/v2/v1-links/{thr_ref}`: where an old V1 deep link opens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum V1LinkTarget {
    /// The thread moved to V2: open its conversation.
    Conversation { conversation_id: ConversationId },
}
impl V1LinkTarget {
    pub fn is_valid(&self) -> bool {
        let Self::Conversation { conversation_id } = self;
        !conversation_id.0.is_nil()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v1_public_refs_match_v1_generation() {
        // base64url of 16 bytes: 0x00.. and 0xff.. (last char carries 2 bits).
        assert!(valid_v1_thread_ref("thr_AAAAAAAAAAAAAAAAAAAAAA"));
        assert!(valid_v1_thread_ref("thr______________________w"));
        assert!(valid_v1_instance_ref("ins_Ab-_0123456789abcdefgQ"));
        for bad in [
            "thr_AAAAAAAAAAAAAAAAAAAAA",
            "thr_AAAAAAAAAAAAAAAAAAAAAB",
            "thr_AAAAAAAAAAAAAAAAAAAA/A",
            "ins_AAAAAAAAAAAAAAAAAAAAAA",
            "thr_AAAAAAAAAAAAAAAAAAAAAAA",
            "",
        ] {
            assert!(!valid_v1_thread_ref(bad), "{bad}");
        }
    }

    fn entry(id: u128) -> SidebarEntry {
        let id = ConversationId(uuid::Uuid::from_u128(id));
        SidebarEntry {
            key: format!("v2:{id}"),
            source: SidebarSource::V2,
            name: "Synthetic group".into(),
            conversation_id: Some(id),
            v1_thread_id: Some("thread-a".into()),
            parent_key: None,
            last_activity_ms: Some(10),
            preview: None,
            unread: 0,
            activity: SidebarActivity::default(),
            read_only: false,
            coordinator: true,
            read_marker: 3,
            whatsapp: None,
            hidden: false,
        }
    }

    #[test]
    fn hidden_is_omitted_when_false_and_counted_on_the_page() {
        let mut entry = entry(1);
        assert!(serde_json::to_value(&entry)
            .unwrap()
            .get("hidden")
            .is_none());
        entry.hidden = true;
        let json = serde_json::to_value(&entry).unwrap();
        assert_eq!(json["hidden"], true);
        let mut page = SidebarPage {
            schema_version: 1,
            observed_at_ms: 1,
            v1_status: SidebarV1Status::Ready,
            entries: vec![entry],
            truncated: false,
            hidden_count: 0,
            main_goals: Default::default(),
        };
        assert!(!page.is_valid(), "a listed hidden entry is counted");
        page.hidden_count = 1;
        assert!(page.is_valid());
        // Older pages without the field still parse.
        let old: SidebarPage = serde_json::from_str(
            r#"{"schema_version":1,"observed_at_ms":1,"v1_status":"ready","entries":[],"truncated":false}"#,
        )
        .unwrap();
        assert_eq!(old.hidden_count, 0);
    }

    #[test]
    fn visibility_requests_name_a_valid_key_and_a_bounded_reason() {
        let ok = SidebarVisibility {
            key: "v1:f2a722b4-probe".into(),
            hidden: true,
            reason: Some("WhatsApp health probe".into()),
        };
        assert!(ok.is_valid());
        for bad in [
            SidebarVisibility {
                key: "v3:x".into(),
                ..ok.clone()
            },
            SidebarVisibility {
                reason: Some("".into()),
                ..ok.clone()
            },
            SidebarVisibility {
                reason: Some("a\nb".into()),
                ..ok.clone()
            },
            SidebarVisibility {
                reason: Some("x".repeat(SIDEBAR_HIDDEN_REASON_MAX + 1)),
                ..ok.clone()
            },
            SidebarVisibility {
                hidden: false,
                ..ok.clone()
            },
        ] {
            assert!(!bad.is_valid(), "{bad:?}");
        }
        assert!(SidebarVisibility {
            hidden: false,
            reason: None,
            ..ok
        }
        .is_valid());
    }

    #[test]
    fn whatsapp_group_name_is_optional_bounded_display_text() {
        let mut entry = entry(1);
        let json = serde_json::to_value(&entry).unwrap();
        assert!(json.get("whatsapp").is_none(), "omitted when absent");
        let parsed: SidebarEntry = serde_json::from_value(json).unwrap();
        assert_eq!(parsed.whatsapp, None);
        entry.whatsapp = Some("Synthetic group".into());
        assert!(entry.is_valid());
        for bad in ["", "  ", "a\nb"] {
            entry.whatsapp = Some(bad.into());
            assert!(!entry.is_valid(), "{bad:?}");
        }
        entry.whatsapp = Some("x".repeat(SIDEBAR_NAME_MAX + 1));
        assert!(!entry.is_valid());
    }

    #[test]
    fn keys_are_canonical_and_bounded() {
        let id = uuid::Uuid::new_v4();
        assert_eq!(
            SidebarKey::parse(&format!("v2:{id}")),
            Some(SidebarKey::V2(ConversationId(id)))
        );
        assert!(SidebarKey::parse(&format!("v2:{}", id.simple())).is_none());
        assert!(SidebarKey::parse("v2:00000000-0000-0000-0000-000000000000").is_none());
        assert!(SidebarKey::parse("v1:worker-abc-1234").is_some());
        assert!(SidebarKey::parse("v1:../x").is_none());
        assert!(SidebarKey::parse("v1:").is_none());
        assert!(SidebarKey::parse("v3:abc").is_none());
        assert_eq!(
            SidebarKey::V1("t-1".into()).to_string(),
            "v1:t-1".to_string()
        );
    }

    #[test]
    fn entries_are_conversations_with_a_bounded_preview() {
        let entry = entry(1);
        assert!(entry.is_valid());
        let mut linked = entry.clone();
        linked.key = "v1:thread-a".into();
        assert!(!linked.is_valid());
        let mut other = entry.clone();
        other.conversation_id = Some(ConversationId(uuid::Uuid::from_u128(2)));
        assert!(!other.is_valid());
        let mut own_parent = entry.clone();
        own_parent.parent_key = Some(entry.key.clone());
        assert!(!own_parent.is_valid());
        let mut long = entry;
        long.preview = Some(SidebarPreview {
            author: SidebarAuthor::Assistant,
            text: "x".repeat(SIDEBAR_PREVIEW_MAX + 1),
        });
        assert!(!long.is_valid());
    }

    #[test]
    fn pages_refuse_duplicate_keys_and_lineage_needs_a_distinct_parent() {
        let page = SidebarPage {
            schema_version: 1,
            observed_at_ms: 1,
            v1_status: SidebarV1Status::Ready,
            entries: vec![entry(1), entry(1)],
            truncated: false,
            hidden_count: 0,
            main_goals: Default::default(),
        };
        assert!(!page.is_valid());
        let lineage = ConversationLineage {
            source_instance: "synthetic-v1".into(),
            source_thread_id: "child".into(),
            source_parent_thread_id: Some("child".into()),
        };
        assert!(!lineage.is_valid());
        assert!(ConversationLineage {
            source_parent_thread_id: Some("parent".into()),
            ..lineage
        }
        .is_valid());
    }
}
