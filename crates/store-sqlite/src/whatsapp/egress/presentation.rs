//! The owner's correction of one chat's stored presentation policy.
use super::policy::{policy_in, update_policy_in};
use super::*;
use orkestr_v2_contracts::{ConversationId, OwnerId};

/// The presentation values an owner may correct, with the policy's revision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatPresentation {
    pub revision: i64,
    /// The chat is verified to hold only the owner. Work notices need it, and
    /// the debug footer shows the owner's provider quota to everybody else.
    pub owner_only: bool,
    pub footer_suppressed: bool,
    pub reply_prefix: Option<String>,
    pub work_notices: bool,
}

/// The three corrected values; every other policy value stays as stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PresentationEdit {
    pub footer_suppressed: bool,
    pub reply_prefix: Option<String>,
    pub work_notices: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresentationRefusal {
    Unauthorized,
    /// The owner has no such conversation with an enabled WhatsApp chat and
    /// a stored policy.
    NotFound,
    /// The conversation has more than one enabled WhatsApp chat.
    Ambiguous,
    /// Core does not send for the account.
    NotCore,
    /// The policy is not at the expected revision.
    RevisionChanged,
    /// A message is queued or on its way. A policy write refuses queued sends
    /// and stops the retry of a running one, so the message would be lost.
    SendOpen,
    Invalid,
    Unavailable,
}

impl From<RuntimeStoreError> for PresentationRefusal {
    fn from(error: RuntimeStoreError) -> Self {
        match error {
            RuntimeStoreError::Unauthorized => Self::Unauthorized,
            RuntimeStoreError::Fenced => Self::NotCore,
            RuntimeStoreError::Conflict => Self::RevisionChanged,
            RuntimeStoreError::InvalidInput => Self::Invalid,
            _ => Self::Unavailable,
        }
    }
}

type Outcome<T> = std::result::Result<T, PresentationRefusal>;

async fn stored_in(
    tx: &mut SqliteConnection,
    owner: &OwnerId,
    conversation: &ConversationId,
) -> Outcome<(SendScope, EgressPolicy)> {
    let rows = sqlx::query(
        "SELECT b.* FROM whatsapp_egress_bindings b
         JOIN whatsapp_ingress_bindings i USING(binding_id)
         WHERE b.owner_id=? AND b.conversation_id=? AND b.enabled=1 AND i.state='enabled'
         LIMIT 2",
    )
    .bind(owner.to_string())
    .bind(conversation.to_string())
    .fetch_all(&mut *tx)
    .await
    .map_err(db)?;
    let binding = match rows.as_slice() {
        [] => return Err(PresentationRefusal::NotFound),
        [binding] => binding,
        _ => return Err(PresentationRefusal::Ambiguous),
    };
    let policy = policy_in(tx, binding).await?;
    if policy.revision == 0 {
        // No policy was enrolled, so there is no switch point to keep.
        return Err(PresentationRefusal::NotFound);
    }
    Ok((scope(binding), policy))
}

fn shown(policy: EgressPolicy) -> ChatPresentation {
    ChatPresentation {
        revision: policy.revision,
        owner_only: policy.settings.owner_only(),
        footer_suppressed: policy.settings.presentation.footer_suppressed,
        reply_prefix: policy.settings.presentation.reply_prefix,
        work_notices: policy.settings.work_notices,
    }
}

impl Store {
    pub async fn whatsapp_presentation(
        &self,
        owner: &OwnerId,
        conversation: &ConversationId,
    ) -> Outcome<ChatPresentation> {
        let mut connection = self.pool.acquire().await.map_err(db)?;
        let (_, policy) = stored_in(&mut connection, owner, conversation).await?;
        Ok(shown(policy))
    }

    /// Whether the chat's messages carry the status footer. `None` when the
    /// conversation has no single WhatsApp chat with a stored policy.
    pub async fn whatsapp_status_footer(
        &self,
        owner: &OwnerId,
        conversation: &ConversationId,
    ) -> Outcome<Option<bool>> {
        let mut connection = self.pool.acquire().await.map_err(db)?;
        match stored_in(&mut connection, owner, conversation).await {
            Ok((_, policy)) => {
                let shown = policy.settings.presentation;
                Ok(Some(shown.append_debug_footer && !shown.footer_suppressed))
            }
            Err(PresentationRefusal::NotFound | PresentationRefusal::Ambiguous) => Ok(None),
            Err(refusal) => Err(refusal),
        }
    }

    /// Correct the presentation of the owner's WhatsApp chat of
    /// `conversation`, in one writer transaction. The producer reloads the
    /// policy at the new revision.
    pub async fn correct_whatsapp_presentation(
        &self,
        browser: &str,
        conversation: &ConversationId,
        expected_revision: i64,
        edit: &PresentationEdit,
    ) -> Outcome<ChatPresentation> {
        if self.authority.is_some() {
            return Err(PresentationRefusal::Unauthorized);
        }
        let mut tx = self.begin_writer().await?;
        let owner = crate::vault::browser_owner(&mut tx, browser)
            .await
            .map_err(|_| PresentationRefusal::Unauthorized)?;
        let (route, mut policy) = stored_in(&mut tx, &owner, conversation).await?;
        if policy.revision != expected_revision {
            return Err(PresentationRefusal::RevisionChanged);
        }
        let open: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM whatsapp_sends
             WHERE binding_id=? AND state IN ('queued','in_flight','retry_wait'))",
        )
        .bind(&route.binding_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        if open {
            return Err(PresentationRefusal::SendOpen);
        }
        let settings = &mut policy.settings;
        settings.presentation.footer_suppressed = edit.footer_suppressed;
        settings
            .presentation
            .reply_prefix
            .clone_from(&edit.reply_prefix);
        settings.work_notices = edit.work_notices;
        // The audience is unchanged, so no membership check is needed.
        match update_policy_in(&mut tx, &route, expected_revision, settings, None).await? {
            PolicyUpdate::Applied(revision) => policy.revision = revision,
            PolicyUpdate::MembershipDiscrepancy => return Err(PresentationRefusal::NotCore),
        }
        tx.commit().await.map_err(db)?;
        Ok(shown(policy))
    }
}
