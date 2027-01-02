//! Group operations Core asks the WhatsApp Web leaf to perform.
//!
//! Core writes a `group_command` frame on the authenticated local stream and
//! the leaf answers with one `group_result` frame carrying the same
//! `command_id`. Both carry the session epoch Core granted; the leaf refuses a
//! command for another epoch without calling the provider. `create_group` is
//! idempotent per `request_id`: the leaf journals each attempt durably and
//! answers a repeat from that journal, or from an exact lookup of a group this
//! account created after the attempt, before it would ever create again. A
//! result it cannot prove is `failed` with dispatch `unknown`, and the leaf
//! never creates a second group for that request. `set_group_subject` and
//! `set_group_picture` only set a value, so an unclear one may be repeated.
use super::{Decimal, DispatchState, FailureCode, VersionV1, WireId};
#[cfg(test)]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// WhatsApp's subject limit, and the provision name limit.
pub const MAX_GROUP_TITLE_CHARS: usize = 100;
pub const MAX_GROUP_PARTICIPANTS: usize = 16;
/// Members reported for one group (WhatsApp's own group size limit).
pub const MAX_GROUP_MEMBERS: usize = 1024;
/// Largest base64 picture, so that its command fits one control frame.
pub const MAX_GROUP_PICTURE_CHARS: usize = 200 * 1024;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[cfg_attr(test, derive(JsonSchema))]
pub enum GroupEnvelopeV1 {
    /// Core → leaf.
    GroupCommand {
        schema_version: VersionV1,
        account_id: WireId,
        session_epoch: Decimal,
        command_id: WireId,
        command: GroupCommand,
    },
    /// Leaf → Core, exactly one per received command.
    GroupResult {
        schema_version: VersionV1,
        account_id: WireId,
        session_epoch: Decimal,
        command_id: WireId,
        observed_at_ms: Decimal,
        result: GroupResult,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
#[cfg_attr(test, derive(JsonSchema))]
pub enum GroupCommand {
    /// Create a group with `participants` and promote `admins` (a subset).
    CreateGroup {
        request_id: WireId,
        title: String,
        participants: Vec<WireId>,
        admins: Vec<WireId>,
    },
    /// Read a group's current members.
    GroupMetadata { chat_id: WireId },
    /// Set a group's name.
    SetGroupSubject { chat_id: WireId, title: String },
    /// Set a group's picture from a base64 image.
    SetGroupPicture {
        chat_id: WireId,
        mime: GroupPictureMime,
        data: String,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(JsonSchema))]
pub enum GroupPictureMime {
    #[serde(rename = "image/svg+xml")]
    Svg,
    #[serde(rename = "image/png")]
    Png,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(JsonSchema))]
pub enum GroupSource {
    /// The provider created the group for this command.
    Provider,
    /// The leaf journal already held the group for this request.
    Journal,
    /// An earlier attempt's group was found by its exact title, creator and time.
    Lookup,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(test, derive(JsonSchema))]
pub struct GroupMember {
    pub participant_id: WireId,
    pub admin: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
#[cfg_attr(test, derive(JsonSchema))]
pub enum GroupResult {
    /// `create_group` succeeded: the group of this request and its members.
    Created {
        request_id: WireId,
        chat_id: WireId,
        source: GroupSource,
        members: Vec<GroupMember>,
    },
    /// `group_metadata` read the group. `creator_id` is absent when the
    /// provider does not report it.
    Metadata {
        chat_id: WireId,
        creator_id: Option<WireId>,
        members: Vec<GroupMember>,
    },
    /// The group has the name or picture of the command.
    Updated { chat_id: WireId },
    /// The command did not complete. A changed name or picture WhatsApp refused
    /// is `provider_rejected` and `not_attempted`; `unknown` means it may be set.
    /// For `create_group`, `unknown` means a group may exist; the
    /// leaf keeps the journal entry and Core must not treat it as absent.
    Failed {
        code: FailureCode,
        dispatch: DispatchState,
    },
}

/// A group title Core may send: 1 to 100 characters, no control characters
/// and no leading or trailing whitespace.
pub fn valid_group_title(title: &str) -> bool {
    let count = title.chars().count();
    (1..=MAX_GROUP_TITLE_CHARS).contains(&count)
        && title.trim() == title
        && !title.chars().any(char::is_control)
}

impl GroupCommand {
    /// Checks a command before it is written or executed.
    pub fn is_valid(&self) -> bool {
        match self {
            Self::CreateGroup {
                title,
                participants,
                admins,
                ..
            } => {
                let unique: BTreeSet<&str> = participants.iter().map(WireId::as_str).collect();
                let promoted: BTreeSet<&str> = admins.iter().map(WireId::as_str).collect();
                valid_group_title(title)
                    && (1..=MAX_GROUP_PARTICIPANTS).contains(&participants.len())
                    && unique.len() == participants.len()
                    && promoted.len() == admins.len()
                    && promoted.is_subset(&unique)
            }
            Self::GroupMetadata { .. } => true,
            Self::SetGroupSubject { chat_id, title } => {
                chat_id.as_str().ends_with("@g.us") && valid_group_title(title)
            }
            Self::SetGroupPicture { chat_id, data, .. } => {
                chat_id.as_str().ends_with("@g.us")
                    && (1..=MAX_GROUP_PICTURE_CHARS).contains(&data.len())
                    && data
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b))
            }
        }
    }
}

impl GroupResult {
    /// The result shape that answers `command`.
    pub fn answers(&self, command: &GroupCommand) -> bool {
        let members_valid = |members: &[GroupMember]| {
            members.len() <= MAX_GROUP_MEMBERS
                && members
                    .iter()
                    .map(|member| member.participant_id.as_str())
                    .collect::<BTreeSet<_>>()
                    .len()
                    == members.len()
        };
        match (self, command) {
            (Self::Failed { .. }, _) => true,
            (
                Self::Created {
                    request_id,
                    chat_id,
                    members,
                    ..
                },
                GroupCommand::CreateGroup {
                    request_id: asked, ..
                },
            ) => {
                request_id == asked && chat_id.as_str().ends_with("@g.us") && members_valid(members)
            }
            (
                Self::Metadata {
                    chat_id, members, ..
                },
                GroupCommand::GroupMetadata { chat_id: asked },
            ) => chat_id == asked && members_valid(members),
            (
                Self::Updated { chat_id },
                GroupCommand::SetGroupSubject { chat_id: asked, .. }
                | GroupCommand::SetGroupPicture { chat_id: asked, .. },
            ) => chat_id == asked,
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::path::Path;

    const FIXTURE: &str =
        include_str!("../../../../../checks/tests/contracts/whatsapp/v1/group-exchange.json");

    #[test]
    fn whatsapp_group_schema_matches_rust() {
        let schema = format!(
            "{}\n",
            serde_json::to_string_pretty(&schemars::schema_for!(GroupEnvelopeV1)).unwrap()
        );
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("schema/whatsapp-group-v1.json");
        if std::env::var_os("ORKESTR_GENERATE_WHATSAPP_SCHEMA").is_some() {
            std::fs::write(&path, &schema).unwrap();
        }
        assert_eq!(std::fs::read_to_string(path).unwrap(), schema);
    }

    fn envelopes() -> Vec<(Value, GroupEnvelopeV1)> {
        let fixture: Vec<Value> = serde_json::from_str(FIXTURE).unwrap();
        fixture
            .into_iter()
            .map(|wire| {
                let envelope: GroupEnvelopeV1 = serde_json::from_value(wire.clone()).unwrap();
                assert_eq!(serde_json::to_value(&envelope).unwrap(), wire);
                (wire, envelope)
            })
            .collect()
    }

    #[test]
    fn group_exchange_round_trips_and_pairs_commands_with_results() {
        let rows = envelopes();
        let mut commands = std::collections::HashMap::new();
        let mut answered = 0;
        for (wire, envelope) in &rows {
            let mut wrong_version = wire.clone();
            wrong_version["schema_version"] = json!(2);
            assert!(serde_json::from_value::<GroupEnvelopeV1>(wrong_version).is_err());
            match envelope {
                GroupEnvelopeV1::GroupCommand {
                    command_id,
                    command,
                    ..
                } => {
                    assert!(command.is_valid(), "{command:?}");
                    commands.insert(command_id.clone(), command.clone());
                }
                GroupEnvelopeV1::GroupResult {
                    command_id, result, ..
                } => {
                    assert!(result.answers(&commands[command_id]), "{result:?}");
                    answered += 1;
                }
            }
        }
        assert_eq!(answered, commands.len());
        // A retry of the same request under a new command answers from the
        // leaf journal with the same group.
        let created: Vec<_> = rows
            .iter()
            .filter_map(|(_, envelope)| match envelope {
                GroupEnvelopeV1::GroupResult {
                    result:
                        GroupResult::Created {
                            request_id,
                            chat_id,
                            source,
                            ..
                        },
                    ..
                } => Some((request_id, chat_id, *source)),
                _ => None,
            })
            .collect();
        assert_eq!(created.len(), 2);
        assert_eq!(
            (created[0].0, created[0].1),
            (created[1].0, created[1].1),
            "one group per request"
        );
        assert_eq!(
            (created[0].2, created[1].2),
            (GroupSource::Provider, GroupSource::Journal)
        );
    }

    #[test]
    fn commands_and_results_are_checked() {
        let id = |value: &str| WireId::try_from(value.to_owned()).unwrap();
        let create =
            |title: &str, participants: &[&str], admins: &[&str]| GroupCommand::CreateGroup {
                request_id: id("request-1"),
                title: title.into(),
                participants: participants.iter().map(|p| id(p)).collect(),
                admins: admins.iter().map(|p| id(p)).collect(),
            };
        assert!(create("Chat", &["1@c.us"], &["1@c.us"]).is_valid());
        assert!(create(&"x".repeat(100), &["1@c.us", "2@c.us"], &[]).is_valid());
        for bad in [
            create("", &["1@c.us"], &[]),
            create(" Chat", &["1@c.us"], &[]),
            create("Chat\n", &["1@c.us"], &[]),
            create(&"x".repeat(101), &["1@c.us"], &[]),
            create("Chat", &[], &[]),
            create("Chat", &["1@c.us", "1@c.us"], &[]),
            create("Chat", &["1@c.us"], &["2@c.us"]),
        ] {
            assert!(!bad.is_valid(), "{bad:?}");
        }
        let command = create("Chat", &["1@c.us"], &["1@c.us"]);
        let created = |request: &str, chat: &str| GroupResult::Created {
            request_id: id(request),
            chat_id: id(chat),
            source: GroupSource::Provider,
            members: vec![],
        };
        assert!(created("request-1", "1-2@g.us").answers(&command));
        assert!(!created("request-2", "1-2@g.us").answers(&command));
        assert!(!created("request-1", "1@c.us").answers(&command));
        let metadata = GroupResult::Metadata {
            chat_id: id("1-2@g.us"),
            creator_id: None,
            members: vec![],
        };
        assert!(!metadata.answers(&command));
        assert!(metadata.answers(&GroupCommand::GroupMetadata {
            chat_id: id("1-2@g.us")
        }));
        let failed = GroupResult::Failed {
            code: FailureCode::TransportTimeout,
            dispatch: DispatchState::Unknown,
        };
        assert!(failed.answers(&command));
    }

    #[test]
    fn name_and_picture_commands_are_checked() {
        let id = |value: &str| WireId::try_from(value.to_owned()).unwrap();
        let subject = |chat: &str, title: &str| GroupCommand::SetGroupSubject {
            chat_id: id(chat),
            title: title.into(),
        };
        let picture = |chat: &str, data: String| GroupCommand::SetGroupPicture {
            chat_id: id(chat),
            mime: GroupPictureMime::Png,
            data,
        };
        let commands = [
            subject("1-2@g.us", "Chat"),
            picture("1-2@g.us", "A".repeat(MAX_GROUP_PICTURE_CHARS)),
        ];
        for command in &commands {
            assert!(command.is_valid());
            assert!(GroupResult::Updated {
                chat_id: id("1-2@g.us")
            }
            .answers(command));
            assert!(!GroupResult::Updated {
                chat_id: id("1-3@g.us")
            }
            .answers(command));
        }
        // The largest picture still fits one control frame.
        assert!(
            serde_json::to_vec(&commands[1]).unwrap().len() + 4096
                < super::super::ingress::MAX_CONTROL_BYTES
        );
        for bad in [
            subject("1@c.us", "Chat"),
            subject("1-2@g.us", " Chat"),
            picture("1@c.us", "QQ==".into()),
            picture("1-2@g.us", String::new()),
            picture("1-2@g.us", "not base64!".into()),
            picture("1-2@g.us", "A".repeat(MAX_GROUP_PICTURE_CHARS + 1)),
        ] {
            assert!(!bad.is_valid());
        }
    }

    #[test]
    fn unknown_fields_and_kinds_are_refused() {
        let (wire, _) = &envelopes()[0];
        let mut extra = wire.clone();
        extra["command"]["unexpected"] = json!(true);
        assert!(serde_json::from_value::<GroupEnvelopeV1>(extra).is_err());
        let mut kind = wire.clone();
        kind["kind"] = json!("send");
        assert!(serde_json::from_value::<GroupEnvelopeV1>(kind).is_err());
        let mut picture = wire.clone();
        picture["command"] = json!({"type": "set_group_picture", "chat_id": "1-2@g.us",
            "mime": "image/gif", "data": "QQ=="});
        assert!(serde_json::from_value::<GroupEnvelopeV1>(picture).is_err());
    }
}
