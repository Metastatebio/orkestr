use super::*;
use crate::{
    capability_registry::dispatch::{
        capability_grant, grant_digest, DispatchBroker, DispatchScope, DispatchStart,
        WatcherBinding, WatcherDispatch,
    },
    production_runtime::unavailable_conversation,
};

impl Store {
    pub async fn claim_dispatch_watcher(
        &self,
        broker: &DispatchBroker,
        grant: &str,
        binding: &WatcherBinding,
    ) -> Result<Option<WatcherDispatch>> {
        self.check_capability_lock_operations()?;
        if broker.owner != binding.owner {
            return Err(ResourceError::Unauthorized);
        }
        let mut read = self.pool.begin().await.map_err(unavailable)?;
        let seq = self
            .dispatch_watcher_version(&mut read, binding, grant)
            .await?;
        if !watchers::dispatch_due(&mut read, seq, now_ms()).await? {
            return Ok(None);
        }
        read.commit().await.map_err(unavailable)?;

        let mut tx = self.registry_write().await?;
        let seq = self
            .dispatch_watcher_version(&mut tx, binding, grant)
            .await?;
        let claim = watchers::claim(
            self,
            &mut tx,
            &broker.owner.to_string(),
            now_ms(),
            false,
            &self.live_runners_json()?,
            Some(seq),
        )
        .await?
        .pop();
        self.commit_registry_write(tx).await?;
        Ok(claim.map(|claim| WatcherDispatch {
            scope: DispatchScope {
                owner: binding.owner.clone(),
                conversation: binding.conversation.clone(),
                run: claim.id.attempt_id,
                fence: claim.attempt,
                watcher: Some(claim.id.generation),
            },
            deadline_at_ms: claim.deadline_at_ms,
        }))
    }

    async fn dispatch_watcher_version(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
        binding: &WatcherBinding,
        grant: &str,
    ) -> Result<i64> {
        let row = version(tx, &binding.owner, &binding.id, &binding.version).await?;
        let manifest = row.manifest()?;
        let status = row.status(manifest.v1(), now_ms())?;
        if !matches!(manifest.v1().kind, CapabilityKind::Watcher { .. })
            || !lifecycle::healthy(status.health)
            || self
                .live_runner(&row, manifest.v1())?
                .is_none_or(|runner| runner.target != binding.target)
            || unavailable_conversation(tx, &binding.owner, &binding.conversation.to_string())
                .await?
        {
            return Err(ResourceError::NotFound);
        }
        watcher_grant(tx, &binding.owner, &binding.conversation, grant).await?;
        capability_grant(tx, row.seq, &binding.conversation).await?;
        Ok(row.seq)
    }

    pub(in crate::capability_registry) async fn watcher_dispatch_fence(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
        broker: &DispatchBroker,
        grant: &str,
        call: &DispatchStart,
        capability_seq: i64,
        activation: Uuid,
    ) -> Result<(i64, i64)> {
        let scope = &call.scope;
        if scope.owner != broker.owner
            || activation.is_nil()
            || scope.run.is_nil()
            || scope.fence <= 0
            || unavailable_conversation(tx, &scope.owner, &scope.conversation.to_string()).await?
        {
            return Err(ResourceError::Unauthorized);
        }
        let generation = watcher_grant(tx, &scope.owner, &scope.conversation, grant).await?;
        let id = live_attempt(capability_seq, activation, scope.run);
        if call.watcher_target.is_none()
            || self.qualified_target(tx, id).await? != call.watcher_target
        {
            return Err(ResourceError::Unauthorized);
        }
        let deadline = sqlx::query_scalar(
            "SELECT deadline_at_ms FROM capability_watch_timers WHERE capability_seq=? AND generation=?
               AND run_id=? AND attempt=? AND shadow=0 AND deadline_at_ms>?",
        ).bind(capability_seq).bind(activation.to_string()).bind(scope.run.to_string())
          .bind(scope.fence).bind(now_ms()).fetch_optional(&mut **tx).await.map_err(unavailable)?
          .ok_or(ResourceError::Unauthorized)?;
        Ok((generation, deadline))
    }

    pub(in crate::capability_registry) async fn finish_dispatched_watcher(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
        capability_seq: i64,
        activation: Uuid,
        run: Uuid,
        result: InvocationOutcome,
        now: i64,
    ) -> Result<()> {
        let id = live_attempt(capability_seq, activation, run);
        if let Some(timer) = watchers::claimed(tx, id).await? {
            let row: VersionRow = sqlx::query_as("SELECT * FROM capability_versions WHERE seq=?")
                .bind(capability_seq)
                .fetch_one(&mut **tx)
                .await
                .map_err(unavailable)?;
            let manifest = row.manifest()?;
            match result {
                InvocationOutcome::Succeeded => {
                    watchers::succeed(tx, &timer, manifest.v1(), now).await?
                }
                outcome => {
                    let failure = if outcome == InvocationOutcome::TimedOut {
                        FailureCode::DeadlineExceeded
                    } else {
                        FailureCode::WorkerFailed
                    };
                    watchers::fail(self, tx, &timer, manifest.v1(), now, failure).await?;
                }
            }
        }
        Ok(())
    }
}

fn live_attempt(capability_seq: i64, generation: Uuid, attempt_id: Uuid) -> ClaimId {
    ClaimId {
        capability_seq,
        generation,
        attempt_id,
        kind: ClaimKind::Watcher,
        shadow: false,
    }
}

async fn watcher_grant(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &OwnerId,
    conversation: &ConversationId,
    grant: &str,
) -> Result<i64> {
    sqlx::query_scalar(
        "SELECT generation FROM agent_timer_grants WHERE owner_id=? AND conversation_id=? AND grant_hash=?",
    ).bind(owner.to_string()).bind(conversation.to_string()).bind(grant_digest(grant))
     .fetch_optional(&mut **tx).await.map_err(unavailable)?.ok_or(ResourceError::Unauthorized)
}
