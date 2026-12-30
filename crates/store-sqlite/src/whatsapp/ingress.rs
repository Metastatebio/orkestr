//! Durable WhatsApp source authority and reservation.
use crate::{db, ConversationId, OwnerId, Store};
use orkestr_v2_application::{Result, StoreError};
use serde::Serialize;

mod chat_signals;
pub(crate) mod copies;
mod grants;
mod reservation;
#[cfg(test)]
pub(crate) mod tests;

pub use chat_signals::ChatSignal;
pub use command::{
    capture as capture_command, capture_body as capture_command_body, CapturedCommand, CommandKind,
    CommandReply, IngressCommand, LANES_CAPABILITY,
};
pub use completion::Completion;
pub use copies::CopyTried;
pub use grants::{AccountGrant, AliasGrant, BindingGrant, BindingState};
pub use media::media_limits;
pub use refused::IngressRefusal;
pub use reservation::{Observation, Reservation};

mod apply;
pub(crate) use apply::{author_prefix, QUOTED_BY_WHATSAPP};
pub(crate) mod command;
pub(crate) use command::host_call_kind;
mod completion;
pub(crate) mod media;
pub(crate) use media::without_notes;
mod refused;

pub(crate) const INGRESS_REQUEST_PREFIX: &str = "whatsapp-ingress:";

/// Request key of a retry or continuation admitted by the WhatsApp observer.
pub const READMIT_REQUEST_PREFIX: &str = "whatsapp:readmit:";

const ZERO: &str = "0000000000000000000";
const COUNTER_MAX: u64 = 9_999_999_999_999_999_999;

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatKind {
    Group,
    Direct,
}

impl ChatKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Group => "group",
            Self::Direct => "direct",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    Message,
    Edit,
    Delete,
}

impl EventKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Message => "message",
            Self::Edit => "edit",
            Self::Delete => "delete",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthorRole {
    Owner,
    Member,
}

impl AuthorRole {
    fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Member => "member",
        }
    }
}

/// The peer identifier is supplied by Core authentication.
pub struct Session<'a> {
    pub peer_id: &'a str,
    pub account_id: &'a str,
    pub epoch: u64,
}

pub struct BindingScope<'a> {
    pub binding_id: &'a str,
    pub chat_id: &'a str,
    pub chat_kind: ChatKind,
}

fn wire_id(value: &str) -> bool {
    (1..=256).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_graphic())
}

fn encode(value: u64) -> Result<String> {
    if value > COUNTER_MAX {
        return Err(StoreError::Invalid);
    }
    Ok(format!("{value:019}"))
}

fn counter(value: &str) -> Result<u64> {
    value.parse().map_err(|_| StoreError::Unavailable)
}

fn next(value: &str) -> Result<String> {
    encode(counter(value)? + 1)
}

async fn verify_session(tx: &mut sqlx::SqliteConnection, session: &Session<'_>) -> Result<String> {
    let epoch = encode(session.epoch)?;
    if epoch == ZERO {
        return Err(StoreError::NotFound);
    }
    let valid: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM whatsapp_transport_accounts
         WHERE account_id=? AND peer_id=? AND session_epoch=? AND enabled=1 AND session_active=1)",
    )
    .bind(session.account_id)
    .bind(session.peer_id)
    .bind(&epoch)
    .fetch_one(tx)
    .await
    .map_err(db)?;
    if !valid {
        return Err(StoreError::NotFound);
    }
    Ok(epoch)
}
