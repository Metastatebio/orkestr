//! An explicit owner decision changes provider continuity, never execution.
use super::continuity_fence::{has_unsafe_bindings, ContinuityChange};
use super::*;
use orkestr_v2_contracts::{ConversationProvider, ProviderHandoffReceipt, ProviderHandoffRequest};

async fn ordinary_queued(
    tx: &mut SqliteConnection,
    owner: &OwnerId,
    conversation: &ConversationId,
) -> Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM reasoning_inbox WHERE conversation_id=?2 AND state='queued')
             OR EXISTS(SELECT 1 FROM execution_window_queue WHERE owner_id=?1 AND conversation_id=?2 AND state='queued')",
    )
    .bind(owner.to_string())
    .bind(conversation.to_string())
    .fetch_one(tx)
    .await
    .map_err(db)
}

async fn unresolved_children(
    tx: &mut SqliteConnection,
    owner: &OwnerId,
    conversation: &ConversationId,
) -> Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM worker_provider_delegations d WHERE d.owner_id=? AND d.conversation_id=?
            AND ((d.admitted_run_id IS NULL AND d.state='delegated')
                OR (d.admitted_run_id IS NOT NULL AND NOT EXISTS(
                    SELECT 1 FROM production_terminal_evidence t WHERE t.run_id=d.admitted_run_id))))",
    )
    .bind(owner.to_string())
    .bind(conversation.to_string())
    .fetch_one(tx)
    .await
    .map_err(db)
}

/// Read evidence for the ordinary handoff gates in the caller's scoped snapshot.
pub(crate) async fn provider_handoff_status(
    tx: &mut SqliteConnection,
    owner: &OwnerId,
    conversation: &ConversationId,
    now: i64,
) -> Result<serde_json::Value> {
    let window: Option<(String, i64, String, i64, bool)> = sqlx::query_as(
        "SELECT w.id,w.generation,w.state,w.expires_at_ms,
                EXISTS(SELECT 1 FROM conversation_provider_handoffs h WHERE h.window_id=w.id
                    AND h.owner_id=w.owner_id AND h.conversation_id=w.conversation_id)
         FROM execution_windows w WHERE w.owner_id=? AND w.conversation_id=?
         ORDER BY w.generation DESC LIMIT 1",
    )
    .bind(owner.to_string())
    .bind(conversation.to_string())
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    let fast_settings: Option<String> = sqlx::query_scalar(
        "SELECT json_object('model',model,'reasoning_effort',reasoning_effort,
            'revision',revision,'updated_at_ms',updated_at_ms) FROM conversation_fast_settings
         WHERE owner_id=? AND conversation_id=?",
    )
    .bind(owner.to_string())
    .bind(conversation.to_string())
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    let fast_settings = fast_settings
        .map(|raw| serde_json::from_str::<serde_json::Value>(&raw))
        .transpose()
        .map_err(db)?;
    let queued = ordinary_queued(tx, owner, conversation).await?;
    let children = unresolved_children(tx, owner, conversation).await?;
    let unsafe_bindings =
        has_unsafe_bindings(tx, owner, conversation, ContinuityChange::ProviderHandoff).await?;
    let mut retired = false;
    if let Some((id, _, state, _, _)) = &window {
        if state == "closed" {
            let physical = super::handoff_cut::custody_in(tx, owner, conversation, id).await;
            match physical {
                Ok(physical) => {
                    retired = match retired_context::all_prior_retired(
                        tx,
                        owner,
                        conversation,
                        physical.get("namespace"),
                        physical.get("supervisor_key"),
                        None,
                    )
                    .await
                    {
                        Ok(()) => true,
                        Err(RuntimeStoreError::Fenced) => false,
                        Err(error) => return Err(error),
                    };
                }
                Err(RuntimeStoreError::Fenced) => {}
                Err(error) => return Err(error),
            }
        }
    }
    let prior = window.as_ref().is_some_and(|(_, _, _, _, prior)| *prior);
    Ok(serde_json::json!({
        "conversation_id":conversation,
        "window":window.map(|(id, generation, state, expiry, _)| serde_json::json!({
            "window_id":id,"generation":generation,"state":state,"expires_at_ms":expiry,"expired":expiry<=now
        })),
        "prior_handoff":prior, "queued_input":queued, "unresolved_children":children,
        "unsafe_bindings":unsafe_bindings,"prior_contexts_retired":retired,
        "fast_settings":fast_settings,
        "continuity_ready":retired && !(queued || children || unsafe_bindings || prior)
    }))
}

async fn authenticated_owner(
    store: &Store,
    tx: &mut SqliteConnection,
    browser: &str,
) -> Result<OwnerId> {
    // The HTTP browser boundary issues this namespaced session. A machine
    // session of the same owner is still not an owner browser decision.
    if !browser.starts_with("browser:") {
        return Err(RuntimeStoreError::Unauthorized);
    }
    browser_owner(store, tx, browser).await
}

async fn existing(
    tx: &mut SqliteConnection,
    owner: &OwnerId,
    conversation: &ConversationId,
    request: &ProviderHandoffRequest,
) -> Result<Option<ProviderHandoffReceipt>> {
    let row = sqlx::query("SELECT semantic_digest,receipt_json FROM conversation_provider_handoffs WHERE owner_id=? AND conversation_id=? AND request_key=?")
        .bind(owner.to_string()).bind(conversation.to_string()).bind(&request.request_key)
        .fetch_optional(&mut *tx).await.map_err(db)?;
    match row {
        None => Ok(None),
        Some(row) => {
            if row.get::<String, _>("semantic_digest")
                != crate::digest(&serde_json::to_string(request).map_err(db)?)
            {
                return Err(RuntimeStoreError::Conflict);
            }
            Ok(Some(
                serde_json::from_str(row.get("receipt_json")).map_err(db)?,
            ))
        }
    }
}

impl Store {
    /// Read-only idempotency probe, authenticated before any receipt is exposed.
    pub async fn provider_handoff_existing_authenticated(
        &self,
        browser: &str,
        conversation: &ConversationId,
        request: &ProviderHandoffRequest,
    ) -> Result<Option<ProviderHandoffReceipt>> {
        if !request.is_valid() {
            return Err(RuntimeStoreError::InvalidInput);
        }
        let mut tx = self.pool.begin().await.map_err(db)?;
        let owner = authenticated_owner(self, &mut tx, browser).await?;
        crate::runtime::scope(&mut tx, &owner, conversation).await?;
        let receipt = existing(&mut tx, &owner, conversation, request).await?;
        tx.commit().await.map_err(db)?;
        Ok(receipt)
    }

    pub async fn provider_handoff_receipt_authenticated(
        &self,
        browser: &str,
        conversation: &ConversationId,
        request_key: &str,
    ) -> Result<Option<ProviderHandoffReceipt>> {
        if request_key.is_empty() || request_key.len() > 128 {
            return Err(RuntimeStoreError::InvalidInput);
        }
        let mut tx = self.pool.begin().await.map_err(db)?;
        let owner = authenticated_owner(self, &mut tx, browser).await?;
        crate::runtime::scope(&mut tx, &owner, conversation).await?;
        let raw: Option<String> = sqlx::query_scalar("SELECT receipt_json FROM conversation_provider_handoffs WHERE owner_id=? AND conversation_id=? AND request_key=?")
            .bind(owner.to_string()).bind(conversation.to_string()).bind(request_key)
            .fetch_optional(&mut *tx).await.map_err(db)?;
        let receipt = raw
            .map(|s| serde_json::from_str(&s).map_err(db))
            .transpose()?;
        tx.commit().await.map_err(db)?;
        Ok(receipt)
    }

    /// Caller holds the controller admission fence and proved manager release.
    /// Every durable condition is repeated under this transaction's write lock.
    pub async fn handoff_provider_authenticated(
        &self,
        browser: &str,
        conversation: &ConversationId,
        request: &ProviderHandoffRequest,
    ) -> Result<ProviderHandoffReceipt> {
        self.handoff_provider_with_owner_policy(browser, conversation, request, true)
            .await
    }

    /// The controller evaluates whether a standing policy can exclude the
    /// requested provider. Core applies that guard to the actual source under
    /// the writer lock. InvalidInput also denotes a refused same-provider cut.
    pub async fn handoff_provider_with_owner_policy(
        &self,
        browser: &str,
        conversation: &ConversationId,
        request: &ProviderHandoffRequest,
        allow_same_provider: bool,
    ) -> Result<ProviderHandoffReceipt> {
        self.handoff_provider_with_policy(browser, conversation, request, None, allow_same_provider)
            .await
            .map(|(receipt, _)| receipt)
    }

    /// The standing operator switch (ORK-837). Returns the receipt and the
    /// queued successors fenced to the previous provider generation that this
    /// transaction withdrew and retired, in queue order (empty on replay).
    pub async fn handoff_provider_for_operator_policy(
        &self,
        browser: &str,
        conversation: &ConversationId,
        request: &ProviderHandoffRequest,
        proof: &super::operator_policy::OperatorProviderPolicy,
    ) -> Result<(ProviderHandoffReceipt, Vec<EventId>)> {
        self.handoff_provider_with_policy(browser, conversation, request, Some(proof), false)
            .await
    }

    async fn handoff_provider_with_policy(
        &self,
        browser: &str,
        conversation: &ConversationId,
        request: &ProviderHandoffRequest,
        policy: Option<&super::operator_policy::OperatorProviderPolicy>,
        allow_same_provider: bool,
    ) -> Result<(ProviderHandoffReceipt, Vec<EventId>)> {
        if !request.is_valid() || policy.is_some_and(|proof| !proof.valid(true)) {
            return Err(RuntimeStoreError::InvalidInput);
        }
        let mut tx = self.begin_writer().await?;
        let owner = if policy.is_some() {
            browser_owner(self, &mut tx, browser).await?
        } else {
            authenticated_owner(self, &mut tx, browser).await?
        };
        crate::runtime::scope(&mut tx, &owner, conversation).await?;
        if let Some(receipt) = existing(&mut tx, &owner, conversation, request).await? {
            if let Some(proof) = policy {
                let expected = (
                    proof.source_message_id.to_string(),
                    proof.policy_sha256.clone(),
                    proof.source_commit.clone(),
                    serde_json::to_string(&proof.rule_ids).map_err(db)?,
                );
                let found:Option<(String,String,String,String)>=sqlx::query_as("SELECT source_message_id,policy_sha256,source_commit,rule_ids_json FROM operator_provider_handoffs WHERE handoff_id=?")
                    .bind(receipt.handoff_id.to_string()).fetch_optional(&mut *tx).await.map_err(db)?;
                if found != Some(expected) {
                    return Err(RuntimeStoreError::Conflict);
                }
            }
            tx.commit().await.map_err(db)?;
            return Ok((receipt, Vec::new()));
        }
        let window = sqlx::query("SELECT id,generation,state FROM execution_windows WHERE owner_id=? AND conversation_id=? ORDER BY generation DESC LIMIT 1")
            .bind(owner.to_string()).bind(conversation.to_string())
            .fetch_optional(&mut *tx).await.map_err(db)?.ok_or(RuntimeStoreError::NotFound)?;
        let before = crate::conversation_resources::settings::current(&mut tx, conversation)
            .await
            .map_err(|_| RuntimeStoreError::Unavailable)?;
        if window.get::<String, _>("id") != request.window_id.to_string()
            || window.get::<i64, _>("generation") != request.generation as i64
            || window.get::<&str, _>("state") != "closed"
            || before.revision != request.expected_settings_revision
        {
            return Err(RuntimeStoreError::Fenced);
        }
        let physical =
            super::handoff_cut::custody_in(&mut tx, &owner, conversation, window.get("id")).await?;
        let from_provider = if before.revision == 0 {
            ConversationProvider::parse(physical.get("provider_kind"))
                .ok_or(RuntimeStoreError::Fenced)?
        } else {
            before.provider
        };
        if from_provider == request.target_provider && !allow_same_provider {
            return Err(if policy.is_some() {
                RuntimeStoreError::Fenced
            } else {
                RuntimeStoreError::InvalidInput
            });
        }
        let queued = if let Some(proof) = policy {
            super::operator_policy::pending_input(&mut tx, &owner, conversation, proof).await?;
            // ORK-837: only work ahead of or in flight with the source. Its
            // successors queued because it matched; they drain after this.
            super::policy_successors::blocking(
                &mut tx,
                &owner,
                conversation,
                &proof.source_message_id,
            )
            .await?
                != 0
        } else {
            ordinary_queued(&mut tx, &owner, conversation).await?
        };
        let unsafe_bindings = has_unsafe_bindings(
            &mut tx,
            &owner,
            conversation,
            ContinuityChange::ProviderHandoff,
        )
        .await?;
        let children = unresolved_children(&mut tx, &owner, conversation).await?;
        let prior: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM conversation_provider_handoffs WHERE window_id=?",
        )
        .bind(request.window_id.to_string())
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        if unsafe_bindings || queued || children || (prior != 0 && policy.is_none()) {
            return Err(RuntimeStoreError::Fenced);
        }
        retired_context::all_prior_retired(
            &mut tx,
            &owner,
            conversation,
            physical.get("namespace"),
            physical.get("supervisor_key"),
            None,
        )
        .await?;
        let clock = now(&mut tx).await?;
        let (window_id, generation) = if prior == 0 {
            (request.window_id, request.generation)
        } else {
            super::handoff_cut::unused_cut_in(
                &mut tx,
                &owner,
                conversation,
                request,
                &before,
                clock,
            )
            .await?
        };
        let receipt = ProviderHandoffReceipt {
            handoff_id: Uuid::new_v4(),
            conversation_id: conversation.clone(),
            window_id,
            generation,
            from_provider,
            to_provider: request.target_provider,
            settings_revision: before
                .revision
                .checked_add(1)
                .ok_or(RuntimeStoreError::Unavailable)?,
            provider_generation: before
                .provider_generation
                .checked_add(1)
                .ok_or(RuntimeStoreError::Unavailable)?,
            history_sha256: crate::digest(&request.history_summary),
            created_at_ms: clock,
        };
        sqlx::query("UPDATE session_bindings SET state='retired' WHERE owner_id=? AND conversation_id=? AND role IN ('fast','deep') AND state!='retired'")
            .bind(owner.to_string()).bind(conversation.to_string()).execute(&mut *tx).await.map_err(db)?;
        sqlx::query("INSERT INTO conversation_settings(conversation_id,owner_id,revision,provider,model,reasoning_effort,honor_no_reply,reply_prefix,reply_footer,provider_generation,updated_at_ms,review_before_accepting) VALUES(?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(conversation_id) DO UPDATE SET revision=excluded.revision,provider=excluded.provider,model=excluded.model,reasoning_effort=excluded.reasoning_effort,provider_generation=excluded.provider_generation,updated_at_ms=excluded.updated_at_ms")
            .bind(conversation.to_string()).bind(owner.to_string()).bind(receipt.settings_revision)
            .bind(request.target_provider.as_str()).bind(&request.model).bind(&request.reasoning_effort)
            .bind(i64::from(before.honor_no_reply)).bind(&before.reply_prefix).bind(&before.reply_footer)
            .bind(receipt.provider_generation).bind(receipt.created_at_ms).bind(i64::from(before.review_before_accepting))
            .execute(&mut *tx).await.map_err(db)?;
        sqlx::query("INSERT INTO conversation_provider_handoffs(id,owner_id,conversation_id,request_key,semantic_digest,window_id,window_generation,from_provider,to_provider,settings_revision,provider_generation,history_summary,history_sha256,created_at_ms,receipt_json) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)")
            .bind(receipt.handoff_id.to_string()).bind(owner.to_string()).bind(conversation.to_string())
            .bind(&request.request_key).bind(crate::digest(&serde_json::to_string(request).map_err(db)?))
            .bind(window_id.to_string()).bind(generation as i64).bind(receipt.from_provider.as_str())
            .bind(request.target_provider.as_str()).bind(receipt.settings_revision).bind(receipt.provider_generation)
            .bind(&request.history_summary).bind(&receipt.history_sha256).bind(receipt.created_at_ms)
            .bind(serde_json::to_string(&receipt).map_err(db)?).execute(&mut *tx).await.map_err(db)?;
        let superseded = if let Some(proof) = policy {
            super::operator_policy::record(&mut tx, &owner, conversation, proof).await?;
            sqlx::query("INSERT INTO operator_provider_handoffs(handoff_id,source_message_id,policy_sha256,source_commit,rule_ids_json) VALUES(?,?,?,?,?)")
                .bind(receipt.handoff_id.to_string()).bind(proof.source_message_id.to_string()).bind(&proof.policy_sha256).bind(&proof.source_commit)
                .bind(serde_json::to_string(&proof.rule_ids).map_err(db)?).execute(&mut *tx).await.map_err(db)?;
            // After the settings write: their fences now fail for good.
            super::policy_successors::withdraw_superseded(
                &mut tx,
                &owner,
                conversation,
                &proof.source_message_id,
                receipt.provider_generation,
            )
            .await?
        } else {
            Vec::new()
        };
        self.commit_inbox(tx, conversation).await.map_err(db)?;
        Ok((receipt, superseded))
    }
}
