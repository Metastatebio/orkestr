use super::*;
use crate::whatsapp::egress::{
    identity::{uuid5, POST, WEB},
    observer::{inrun::waiting_line_of, work},
    work_notices,
};
use orkestr_v2_contracts::CONVERSATION_POST_PAGE_MAX;
use orkestr_v2_store_sqlite::{
    ledger::WEEKLY_OVERVIEW_KEY,
    whatsapp_egress::{parse_effect, SendMetadata, HOST_RESULT_ANSWER, STATUS_LINES},
    PostListing,
};

impl ReplyTransport<'_> {
    /// Check a send whose reason to go out can lapse while it is queued.
    pub(super) async fn admit_send(&self, id: &str) -> Result<()> {
        let metadata = self
            .producer_store
            .whatsapp_send_metadata(self.credential, self.producer, &self.peer, id)
            .await?;
        let Some((kind, identity)) = parse_effect(&metadata.effect).filter(|(kind, _)| {
            matches!(
                *kind,
                "work_notice" | "post_work_status" | "post_weekly_overview" | HOST_RESULT_ANSWER
            ) || STATUS_LINES.contains(kind)
        }) else {
            return Ok(());
        };
        let admitted =
            if let Ok(export) = Uuid::parse_str(identity.split('#').next().unwrap_or(identity)) {
                if kind == HOST_RESULT_ANSWER {
                    self.check_host_result(&metadata, export, id).await?
                } else if kind == "post_weekly_overview" {
                    self.check_weekly_overview(&metadata, export).await?
                } else if STATUS_LINES.contains(&kind) {
                    self.check_status_line(&metadata, export, kind).await?
                } else {
                    self.check_work_evidence(&metadata, export, kind).await?
                }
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

    /// The post key ends with the time until which the overview is news. One
    /// that waited longer for WhatsApp stays in the app.
    async fn check_weekly_overview(&self, meta: &SendMetadata, export: Uuid) -> Result<bool> {
        let now = crate::deploy_drain::now_ms();
        let posts = self
            .store
            .conversation_posts(
                self.credential,
                &meta.owner,
                &meta.conversation,
                PostListing::Keyed(WEEKLY_OVERVIEW_KEY),
                3,
            )
            .await
            .map_err(|_| RuntimeStoreError::Unavailable)?;
        Ok(posts.iter().any(|post| {
            let until = post.request_key.rsplit(':').next().map(str::parse::<i64>);
            uuid5(POST, &format!("reply:{}", post.id)) == export
                && until.is_some_and(|until| until.is_ok_and(|until| until > now))
        }))
    }

    /// Whether the line is still true: it says that a task works, or that
    /// none does although something is unfinished. A waiting line also needs
    /// its own message still in the queue.
    async fn check_status_line(
        &self,
        meta: &SendMetadata,
        export: Uuid,
        kind: &str,
    ) -> Result<bool> {
        let state = self
            .store
            .whatsapp_status_state(&meta.owner.to_string(), &meta.conversation.to_string())
            .await?;
        Ok(match kind {
            "activity_missing" => state.unfinished && !state.alive,
            "heartbeat_waiting" => {
                state.alive
                    && state
                        .waiting
                        .iter()
                        .any(|input| waiting_line_of(export, input))
            }
            _ => state.alive,
        })
    }

    /// The conversation's one chat and the recorded start of these answers,
    /// by the read that adopted the result. The result's age does not count:
    /// a task may take longer than any fixed wait. A message whose first part
    /// already left is finished.
    async fn check_host_result(&self, meta: &SendMetadata, export: Uuid, id: &str) -> Result<bool> {
        if self.store.whatsapp_export_started(id).await? {
            return Ok(true);
        }
        let results = self
            .store
            .whatsapp_host_results(
                &meta.owner.to_string(),
                &meta.conversation.to_string(),
                &meta.scope.binding_id,
                self.answers_since,
            )
            .await?;
        Ok(results
            .iter()
            .any(|result| uuid5(WEB, &format!("answer-reply:{}", result.message_id)) == export))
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
}
