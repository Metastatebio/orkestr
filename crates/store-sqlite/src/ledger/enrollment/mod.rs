//! Owner-managed Task Center participation.
//! Retires: W4-09 (enrollment from the older runtime)
use super::*;
use orkestr_v2_contracts::task_center::*;

mod policy;
mod take_in;
#[cfg(test)]
mod tests;

#[cfg(test)]
pub(super) use policy::enrollment_time;
pub(crate) use policy::PARTICIPATING;
pub(super) use policy::{change, footer_enabled};
pub(super) use take_in::outside;

impl Store {
    /// Whether the chat's WhatsApp messages carry the line with goals, tasks
    /// and questions.
    pub async fn ledger_task_line(
        &self,
        owner: &OwnerId,
        conversation: &ConversationId,
    ) -> Result<bool> {
        let mut read = self.pool.acquire().await.map_err(unavailable)?;
        footer_enabled(&mut read, &owner.to_string(), &conversation.to_string()).await
    }
}
