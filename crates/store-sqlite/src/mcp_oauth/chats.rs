//! The owner's chats as his own chats read each other: the assistants' list
//! and history, without a grant and without the results of host tools.
use super::{
    bridge_tools::{history_on, summaries_on, History, HistoryPage, ThreadSummary},
    listed_conversations_on,
};
use crate::{
    conversation_resources::{unavailable, ResourceError},
    Store,
};
use orkestr_v2_contracts::OwnerId;
use serde::Serialize;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Chat {
    pub conversation_id: String,
    #[serde(flatten)]
    pub summary: ThreadSummary,
}

impl Store {
    /// Every listed chat of the owner.
    pub async fn chats(
        &self,
        credential: &str,
        owner: &OwnerId,
    ) -> Result<Vec<Chat>, ResourceError> {
        let mut tx = self.sidebar_scope(credential, owner, false).await?;
        let owner = owner.to_string();
        let listed = listed_conversations_on(&mut tx, &owner)
            .await
            .map_err(unavailable)?;
        let ids: Vec<_> = listed.iter().map(|c| c.conversation_id.clone()).collect();
        let summaries = summaries_on(&mut tx, &owner, listed)
            .await
            .map_err(unavailable)?;
        Ok(ids
            .into_iter()
            .zip(summaries)
            .map(|(conversation_id, summary)| Chat {
                conversation_id,
                summary,
            })
            .collect())
    }

    /// One page of a listed chat, named by its conversation id or thread id:
    /// the newest messages, or those after or before a message.
    pub async fn chat_history(
        &self,
        credential: &str,
        owner: &OwnerId,
        chat: &str,
        page: HistoryPage<'_>,
        limit: u32,
    ) -> Result<History, ResourceError> {
        if !(1..=100).contains(&limit) {
            return Err(ResourceError::Invalid);
        }
        let mut tx = self.sidebar_scope(credential, owner, false).await?;
        let owner = owner.to_string();
        let target = listed_conversations_on(&mut tx, &owner)
            .await
            .map_err(unavailable)?
            .into_iter()
            .find(|c| c.conversation_id == chat || c.thread_id == chat)
            .ok_or(ResourceError::NotFound)?;
        history_on(&mut tx, &owner, &target, page, limit, true)
            .await
            .map_err(|error| match error {
                "bridge_history_reset_required" => ResourceError::Conflict("chat_message_unknown"),
                other => unavailable(other),
            })
    }
}
