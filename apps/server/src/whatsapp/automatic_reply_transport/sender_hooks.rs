use super::*;
use crate::whatsapp::egress::{
    identity::{uuid5, POST},
    observer::work,
    producer,
    reply_files::{not_sent_output, relay_skip, FileEvidence},
    work_notices,
};
use orkestr_v2_contracts::{whatsapp_transport::SendAction, CONVERSATION_POST_PAGE_MAX};
use orkestr_v2_store_sqlite::{
    whatsapp_egress::{parse_effect, SendMetadata},
    PostListing,
};

impl ReplyTransport<'_> {
    pub(super) async fn admit_work_send(&self, id: &str) -> Result<()> {
        let metadata = self
            .producer_store
            .whatsapp_send_metadata(self.credential, self.producer, &self.peer, id)
            .await?;
        let Some((kind @ ("work_notice" | "post_work_status"), identity)) =
            parse_effect(&metadata.effect)
        else {
            return Ok(());
        };
        let admitted =
            if let Ok(export) = Uuid::parse_str(identity.split('#').next().unwrap_or(identity)) {
                self.check_work_evidence(&metadata, export, kind).await?
            } else {
                false
            };
        if admitted {
            return Ok(());
        }
        self.producer_store
            .refuse_whatsapp_work_send(self.credential, self.producer, &self.peer, id)
            .await?;
        Err(RuntimeStoreError::Fenced)
    }

    async fn check_work_evidence(
        &self,
        meta: &SendMetadata,
        export: Uuid,
        kind: &str,
    ) -> Result<bool> {
        let policy = self.store.whatsapp_egress_policy(&meta.scope).await?;
        let gate = meta.scope.chat_kind == "group" && policy.settings.admits_work_notice();
        if !gate {
            return Ok(false);
        }
        let Ok(activity) = self
            .store
            .ledger_whatsapp_activity(self.credential, &meta.owner, &meta.conversation)
            .await
        else {
            return Ok(false);
        };
        let now_ms = crate::deploy_drain::now_ms();
        let activity = serde_json::json!({"conversation_id": meta.conversation, "rows": activity});
        let rows = work_notices::validate(
            &activity,
            &meta.conversation.to_string(),
            now_ms as f64 / 1000.0,
        )
        .ok()
        .flatten();
        if rows.is_none() {
            return Ok(false);
        }
        if kind == "work_notice" {
            return Ok(match self.work_notices.as_ref() {
                Some(notices) => work::admit(notices, now_ms, export, rows.as_deref(), gate).await,
                None => false,
            });
        }
        let Ok(posts) = self
            .store
            .conversation_posts(
                self.credential,
                &meta.owner,
                &meta.conversation,
                PostListing::After(
                    now_ms.saturating_sub((work_notices::INTERVAL_S * 1000.0) as i64),
                ),
                CONVERSATION_POST_PAGE_MAX,
            )
            .await
        else {
            return Ok(false);
        };
        Ok(posts.into_iter().any(|post| {
            post.author.as_str() == "coordinator"
                && uuid5(POST, &format!("reply:{}", post.id)) == export
                && work::admit_background_post(
                    now_ms,
                    &post.request_key,
                    work_notices::background_deadline_ms(&post.request_key),
                    rows.is_some(),
                    gate,
                )
        }))
    }

    pub(super) async fn queue_file_failure(
        &self,
        scope: &SendScope,
        send: &str,
        attempt: &str,
    ) -> Result<()> {
        let Some(action) = self
            .store
            .whatsapp_unsent_file_action(&self.peer, scope, send, attempt)
            .await?
        else {
            return Ok(());
        };
        let action: SendAction =
            serde_json::from_str(&action).map_err(|_| RuntimeStoreError::Conflict)?;
        let SendAction::Message {
            attachment: Some(file),
            ..
        } = action
        else {
            return Err(RuntimeStoreError::Conflict);
        };
        if let Some(reason) = relay_skip(FileEvidence::Refused) {
            let output = not_sent_output(send, Some(&file.filename), reason);
            producer::enqueue(
                self.producer_store,
                self.credential,
                self.producer,
                scope,
                &output,
            )
            .await?;
        }
        Ok(())
    }
}
