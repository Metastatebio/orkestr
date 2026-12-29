//! Which chats see the text of a connected app's message and its answer.
//!
//! The text can be private, so it goes only to a group whose members are the
//! owner and the account Core sends with, by a member list read from WhatsApp
//! right before. A list that cannot be read counts as one with other people.
//! For such a group the owner can still ask for the full text: the file
//! [`FULL_TEXT`] in Core's home lists those chats, one conversation ID per
//! line, with anything behind it (the chat's name). It is read each time, so
//! a change needs no restart.
use super::EgressShared;
use crate::whatsapp::egress::observer::view::{ViewError, ViewResult};
use crate::whatsapp::leaf_link::LinkError;
use orkestr_v2_contracts::whatsapp_transport::group::{GroupCommand, GroupMember, GroupResult};
use orkestr_v2_contracts::whatsapp_transport::WireId;
use orkestr_v2_contracts::ConversationId;
use orkestr_v2_store_sqlite::{whatsapp_egress::SendScope, Store};
use rustix::fs::OFlags;
use std::io::{Error, ErrorKind, Read, Result};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::Duration;

pub(super) const FULL_TEXT: &str = "whatsapp-connected-app-full-text";
const MAX_LIST: u64 = 64 * 1024;
/// How long one read of the member list may hold up the producer.
const MEMBERS_DEADLINE: Duration = Duration::from_secs(10);

/// The live audience of one binding's chat.
pub struct AppAudience<'a> {
    shared: &'a EgressShared,
    scope: &'a SendScope,
}

impl<'a> AppAudience<'a> {
    pub(super) fn new(shared: &'a EgressShared, scope: &'a SendScope) -> Self {
        Self { shared, scope }
    }

    /// Whether the chat may see the text now. An error only while no WhatsApp
    /// session is there, when nothing could be sent either: asked again later.
    pub(crate) async fn sees_text(
        &self,
        store: &Store,
        conversation: &ConversationId,
    ) -> ViewResult<bool> {
        match listed(&self.shared.home, conversation) {
            Ok(true) => return Ok(true),
            Ok(false) => {}
            Err(error) => eprintln!(
                "ALERT whatsapp_egress_connected_app_list_unreadable reason={:?}",
                error.kind()
            ),
        }
        let owners = store
            .whatsapp_owner_accounts(&self.scope.binding_id)
            .await
            .map_err(|_| ViewError::status(503, "store_unavailable"))?;
        let no_session = || ViewError::unavailable("whatsapp_session");
        let links = self.shared.links.get().ok_or_else(no_session)?;
        let Ok(chat_id) = WireId::try_from(self.scope.chat_id.clone()) else {
            return Ok(false);
        };
        let command = GroupCommand::GroupMetadata { chat_id };
        match links
            .group(&self.scope.account_id, command, MEMBERS_DEADLINE)
            .await
        {
            Ok(GroupResult::Metadata { members, .. }) => Ok(alone(&members, &owners)),
            Err(LinkError::NoSession) => Err(no_session()),
            _ => Ok(false),
        }
    }
}

/// Whether every member is the owner's. A complete list has at least the
/// owner and the sending account.
fn alone(members: &[GroupMember], owners: &[String]) -> bool {
    members.len() >= 2
        && members
            .iter()
            .all(|member| owners.iter().any(|id| id == member.participant_id.as_str()))
}

/// Whether the owner's list names `conversation`. A damaged list names none.
fn listed(home: &Path, conversation: &ConversationId) -> Result<bool> {
    // Without NONBLOCK, opening a FIFO would wait for a writer.
    let flags = OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits() as i32)
        .open(home.join(FULL_TEXT))
    {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        file => file?,
    };
    let damaged = || Error::from(ErrorKind::InvalidData);
    if !file.metadata()?.is_file() {
        return Err(damaged());
    }
    let mut raw = Vec::new();
    file.take(MAX_LIST + 1).read_to_end(&mut raw)?;
    if raw.len() as u64 > MAX_LIST {
        return Err(damaged());
    }
    let text = String::from_utf8(raw).map_err(|_| damaged())?;
    let mut found = false;
    for line in text.lines().filter(|line| !line.starts_with('#')) {
        if let Some(id) = line.split_whitespace().next() {
            found |= uuid::Uuid::parse_str(id).map_err(|_| damaged())? == conversation.0;
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(id: &str) -> GroupMember {
        GroupMember {
            participant_id: WireId::try_from(id.to_owned()).unwrap(),
            admin: false,
        }
    }

    #[test]
    fn only_a_complete_list_of_the_owners_accounts_is_private() {
        let owners = ["owner@c.us".to_owned(), "sender@c.us".to_owned()];
        let (owner, sender) = (member("owner@c.us"), member("sender@c.us"));
        assert!(alone(&[owner.clone(), sender.clone()], &owners));
        assert!(!alone(&[], &owners));
        assert!(!alone(std::slice::from_ref(&sender), &owners));
        assert!(!alone(&[owner.clone(), sender.clone()], &owners[..1]));
        assert!(!alone(&[owner, sender, member("guest@c.us")], &owners));
    }

    #[test]
    fn the_owners_list_names_chats_by_their_conversation() {
        let home = std::env::temp_dir().join(format!("app-list-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&home).unwrap();
        let path = home.join(FULL_TEXT);
        let (chat, other) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let named = |id: uuid::Uuid| listed(&home, &ConversationId(id));
        assert!(!named(chat).unwrap());
        std::fs::write(&path, format!("# full text\n\n{chat} Synthetic chat\n")).unwrap();
        assert!(named(chat).unwrap());
        assert!(!named(other).unwrap());
        // One bad line, or anything but a file, and no chat is named.
        std::fs::write(&path, format!("{chat}\nSynthetic chat\n")).unwrap();
        assert!(named(chat).is_err());
        std::fs::remove_file(&path).unwrap();
        std::fs::write(home.join("elsewhere"), chat.to_string()).unwrap();
        std::os::unix::fs::symlink(home.join("elsewhere"), &path).unwrap();
        assert!(named(chat).is_err());
        std::fs::remove_dir_all(&home).unwrap();
    }
}
