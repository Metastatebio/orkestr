//! Scoped capability view for one chat, shared by the web app and `/caps`.
use super::*;
use crate::{
    conversation_resources::owned,
    production_runtime::{agent_grant_turn, unavailable_conversation},
    service_credentials::adapter_service,
    vault::{browser_owner, VaultError},
};
use orkestr_v2_contracts::capability::view::*;

const TURN_REFUSALS: (&str, &str) = ("capability_chat_unavailable", "capability_no_running_turn");

impl Store {
    /// Render a chat reply for a browser or WhatsApp adapter session. Only
    /// this reply accepts an adapter session among the capability read routes.
    pub async fn chat_caps_for_session(
        &self,
        credential: &str,
        owner: &OwnerId,
        conversation: &ConversationId,
    ) -> Result<CapsReply> {
        let mut tx = self.pool.begin().await.map_err(unavailable)?;
        match browser_owner(&mut tx, credential).await {
            Ok(browser) if browser == *owner => {}
            Err(VaultError::Unauthorized) => {
                adapter_service(&mut tx, credential, owner).await?;
            }
            Ok(_) => return Err(ResourceError::Unauthorized),
            Err(_) => return Err(ResourceError::Unavailable),
        }
        owned(&mut tx, owner, conversation).await?;
        if unavailable_conversation(&mut tx, owner, &conversation.to_string()).await? {
            return Err(ResourceError::NotFound);
        }
        Ok(Self::read_chat_view(tx, owner, conversation, 0, false)
            .await?
            .caps_reply())
    }

    /// The `/caps` reply for a command the binding's verified owner sent at
    /// WhatsApp ingress (`message`), without an adapter session.
    pub async fn whatsapp_command_caps(
        &self,
        owner: &OwnerId,
        conversation: &ConversationId,
        message: uuid::Uuid,
    ) -> Result<CapsReply> {
        let mut tx = self.pool.begin().await.map_err(unavailable)?;
        if !crate::whatsapp_ingress::command::owner_command(&mut tx, owner, conversation, message)
            .await
            .map_err(unavailable)?
        {
            return Err(ResourceError::Unauthorized);
        }
        owned(&mut tx, owner, conversation).await?;
        if unavailable_conversation(&mut tx, owner, &conversation.to_string()).await? {
            return Err(ResourceError::NotFound);
        }
        Ok(Self::read_chat_view(tx, owner, conversation, 0, false)
            .await?
            .caps_reply())
    }

    /// Entries with an effective grant for exactly this chat. An ungranted or
    /// unowned chat gets an empty page or a refusal, never a restricted row.
    /// Unlike the agent status list this keeps inactive and failing entries so
    /// the viewer can see why one stopped and follow its alert case.
    pub async fn chat_capability_view(
        &self,
        viewer: RegistryViewer<'_>,
        conversation: &ConversationId,
        after: i64,
    ) -> Result<CapabilityViewPage> {
        if after < 0 {
            return Err(ResourceError::Invalid);
        }
        let browser = matches!(viewer, RegistryViewer::OwnerBrowser(_));
        let chat = conversation.to_string();
        let (tx, owner) = match viewer {
            RegistryViewer::OwnerBrowser(credential) => {
                let (mut tx, owner) = self.registry_owner(credential, false).await?;
                owned(&mut tx, &owner, conversation).await?;
                if unavailable_conversation(&mut tx, &owner, &chat).await? {
                    return Err(ResourceError::NotFound);
                }
                (tx, owner)
            }
            RegistryViewer::RunningAgent(grant) => {
                let mut tx = self.pool.begin().await.map_err(unavailable)?;
                let (owner, _, _) =
                    agent_grant_turn(&mut tx, grant, conversation, TURN_REFUSALS).await?;
                (tx, owner)
            }
        };
        Self::read_chat_view(tx, &owner, conversation, after, browser).await
    }

    async fn read_chat_view(
        mut tx: Transaction<'_, Sqlite>,
        owner: &OwnerId,
        conversation: &ConversationId,
        after: i64,
        browser: bool,
    ) -> Result<CapabilityViewPage> {
        let chat = conversation.to_string();
        let now = now_ms();
        let mut rows: Vec<VersionRow> = sqlx::query_as(
            "SELECT v.* FROM capability_chat_grants g JOIN capability_versions v ON v.seq=g.capability_seq
             WHERE g.conversation_id=? AND g.enabled=1 AND v.owner_id=? AND v.current_install=1
               AND v.lifecycle<>'retired' AND v.seq>? ORDER BY v.seq LIMIT ?",
        )
        .bind(&chat)
        .bind(owner.to_string())
        .bind(after)
        .bind(REGISTRY_PAGE_SIZE as i64 + 1)
        .fetch_all(&mut *tx)
        .await
        .map_err(unavailable)?;
        let next_after = page_cursor(&mut rows);
        let mut capabilities = Vec::with_capacity(rows.len());
        for row in &rows {
            let status = row.status(row.manifest()?.v1(), now)?;
            let other_chats = if browser {
                let count: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM capability_chat_grants WHERE capability_seq=? AND enabled=1 AND conversation_id<>?",
                )
                .bind(row.seq)
                .bind(&chat)
                .fetch_one(&mut *tx)
                .await
                .map_err(unavailable)?;
                Some(u32::try_from(count).unwrap_or(u32::MAX))
            } else {
                None
            };
            let alert = if status.health.needs_attention() {
                let case: Option<(Option<String>, String)> = sqlx::query_as(
                    "SELECT case_id, id FROM operator_alerts WHERE owner_id=? AND source=? AND name=?
                     AND state='firing'",
                )
                .bind(owner.to_string())
                .bind(ALERT_SOURCE)
                .bind(status.id.as_str())
                .fetch_optional(&mut *tx)
                .await
                .map_err(unavailable)?;
                // Only the case reference leaves Core, never the alert text.
                case.map(|(case_id, id)| {
                    let case_id = case_id.unwrap_or(id);
                    CapabilityAlertCase {
                        label: format!("alert case {case_id}"),
                        case_id,
                    }
                })
            } else {
                None
            };
            capabilities.push(CapabilityView::new(
                status,
                CapabilityGrantView::new(other_chats),
                alert,
                now,
            ));
        }
        tx.commit().await.map_err(unavailable)?;
        Ok(CapabilityViewPage {
            capabilities,
            next_after,
        })
    }
}
